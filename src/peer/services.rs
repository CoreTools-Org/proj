// what this node does when another machine of its project asks: run commands, report itself, offer shared files
use super::{
    inventory::{self, Clock, JobCount, LoadSource, Sampler, SysLoad},
    offers::{self, Existing, Offers, PullDest, PullSource},
    tmp::Tmp,
    types::{CallerInfo, ExecAsk, Prompter, Transport, Tx},
};
use crate::{
    crypto::trust::PeerKey,
    exec::{
        self as ex,
        audit::{Audit, Event, Kind, Side},
        env::EnvPolicy as JobEnv,
        job::{self, Actor, Caller, Grant, Reader, Table, TableCfg},
        now_ms,
        pattern::{self, ResolvedProgram},
        policy::{
            self, Admission, ApprovalsView, Context, Decision, DenyReason, Load, Mode, NoRoster,
            Policy, PolicyStore, Remember, Reply, Request, RosterView,
        },
        ring, spawn,
    },
    proto::{
        Name, ReqId,
        hs::Ceiling,
        peer::{
            self as wire, Access, Beacon, CMD_PREVIEW_MAX, CREDIT_MAX, Caps, Inv, JOBS_LIST_MAX,
            JobId, OFFERS_MAX, OUT_MAX, ObjId, Offer, PeerErr, PeerMsg, PeerOp, PeerReply, Scope,
        },
    },
    sys::{self, lock},
};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub use offers::Error;

// threads for prompts, waits, attachments and pulls; a request past either cap is Busy
const WORKERS_MAX: usize = 64;
const WORKERS_PER_CALLER: usize = 16;
const PROMPTS_MAX: usize = 4;
const REJECTS_MAX: usize = 3;
const REJECT_WINDOW: Duration = Duration::from_secs(600);
const REJECT_BAN: Duration = Duration::from_secs(3600);
// a prompt left unanswered holds a slot until its deadline: the caller waits this long before the next
const TIMEOUT_COOLDOWN: Duration = Duration::from_secs(60);
// refusals logged per caller key in a minute; past it they are counted and summed up once
const REFUSALS_PER_MIN: u32 = 20;
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(5);

pub struct ServicesCfg {
    pub state: PathBuf,
    // where exec-policy.toml lives
    pub config: PathBuf,
    // the project root jobs run beneath
    pub root: PathBuf,
    pub project: String,
    // this node's own key: the publisher of its offers
    pub key: PeerKey,
    pub transport: Transport,
    pub prompter: Arc<dyn Prompter>,
    pub approvals: Arc<dyn ApprovalsView + Send + Sync>,
    pub roster: Arc<dyn RosterView + Send + Sync>,
    pub audit: Arc<Audit>,
    // a caller rejected forever at a prompt: the node adds it to the approvals deny set
    pub on_deny: Arc<dyn Fn(&PeerKey) + Send + Sync>,
    pub clock: Option<Clock>,
    pub load: Option<Box<dyn LoadSource>>,
    pub downloads: Option<PathBuf>,
}

struct Attachment {
    credit: Mutex<u64>,
    stop: AtomicBool,
    wake: Sender<()>,
}

impl Attachment {
    fn halt(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

// one caller's refusals in the current window
struct Refusals {
    since: Instant,
    logged: u32,
    unlogged: u32,
    name: String,
}

// the program a request names, as this node found it
struct Found {
    // the canonical path that runs
    path: String,
    // what the program sees as its own name, when that is not the path
    arg0: Option<String>,
    resolved: ResolvedProgram,
}

#[derive(Default)]
struct Asks {
    pending: HashSet<PeerKey>,
    rejects: HashMap<PeerKey, VecDeque<Instant>>,
    banned: HashMap<PeerKey, Instant>,
}

// where a spawn comes from: another machine, or this machine's own user
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Remote,
    Local,
}

// this machine's own user is its own approver, so it is admitted as an editor and is on no roster
struct OwnUser;

impl ApprovalsView for OwnUser {
    fn admission(&self, _: &PeerKey) -> Admission {
        Admission::Approved(Ceiling::Editor)
    }
}

// what the exec policy decided for a request, with what it was decided on
struct Plan {
    policy: Policy,
    found: Option<Found>,
    request: Request,
    why: policy::Explanation,
}

struct Refused {
    err: PeerErr,
    why: String,
}

struct Worker {
    handle: JoinHandle<()>,
    // a prompt cannot be cut short, so shutdown leaves it to answer Denied on its own
    join_at_stop: bool,
}

#[derive(Default)]
struct Workers {
    live: Mutex<Vec<Worker>>,
    per: Arc<Mutex<HashMap<PeerKey, usize>>>,
}

struct PerGuard {
    per: Arc<Mutex<HashMap<PeerKey, usize>>>,
    key: PeerKey,
}

impl Drop for PerGuard {
    fn drop(&mut self) {
        let mut m = lock(&self.per);
        if let Some(n) = m.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}

impl Workers {
    fn spawn(
        &self,
        key: PeerKey,
        name: &str,
        join_at_stop: bool,
        f: impl FnOnce() + Send + 'static,
    ) -> Result<(), PeerErr> {
        let mut live = lock(&self.live);
        live.retain(|w| !w.handle.is_finished());
        if live.len() >= WORKERS_MAX {
            return Err(PeerErr::Busy);
        }
        let guard = {
            let mut per = lock(&self.per);
            let n = per.entry(key).or_insert(0);
            if *n >= WORKERS_PER_CALLER {
                return Err(PeerErr::Busy);
            }
            *n += 1;
            PerGuard {
                per: self.per.clone(),
                key,
            }
        };
        let handle = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _g = guard;
                f();
            })
            .map_err(|_| PeerErr::Busy)?;
        live.push(Worker {
            handle,
            join_at_stop,
        });
        Ok(())
    }

    fn join(&self) {
        let all: Vec<Worker> = std::mem::take(&mut *lock(&self.live));
        for w in all {
            if w.join_at_stop {
                let _ = w.handle.join();
            }
        }
    }
}

pub struct Services {
    me: Weak<Services>,
    key: PeerKey,
    root: PathBuf,
    transport: Transport,
    prompter: Arc<dyn Prompter>,
    approvals: Arc<dyn ApprovalsView + Send + Sync>,
    roster: Arc<dyn RosterView + Send + Sync>,
    audit: Arc<Audit>,
    on_deny: Arc<dyn Fn(&PeerKey) + Send + Sync>,
    store: PolicyStore,
    table: Table,
    sampler: Sampler,
    offers: Offers,
    tmp: Tmp,
    downloads: Option<PathBuf>,
    clock: Clock,
    node_is_root: bool,
    attached: Mutex<HashMap<(PeerKey, JobId), Arc<Attachment>>>,
    asks: Mutex<Asks>,
    refusals: Mutex<HashMap<PeerKey, Refusals>>,
    workers: Workers,
    closed: AtomicBool,
    // machines this node started a job on, the only ones the console asks for jobs
    started_on: Mutex<HashSet<PeerKey>>,
}

fn peer_err(e: ex::Error) -> PeerErr {
    match e {
        ex::Error::Denied(_) => PeerErr::Denied,
        ex::Error::Busy => PeerErr::Busy,
        ex::Error::NotFound => PeerErr::NotFound,
        ex::Error::Limit(_) => PeerErr::Limit,
        ex::Error::Unsupported(_) => PeerErr::Unsupported,
        ex::Error::Invalid(_) => PeerErr::Invalid,
        ex::Error::Io(_) => PeerErr::Io,
    }
}

fn deny_err(r: DenyReason) -> PeerErr {
    match r {
        DenyReason::Viewer => PeerErr::Viewer,
        DenyReason::Limit => PeerErr::Limit,
        DenyReason::Denied
        | DenyReason::NotApproved
        | DenyReason::Ephemeral
        | DenyReason::Mode
        | DenyReason::Pattern
        | DenyReason::Root
        | DenyReason::Cwd
        | DenyReason::Rejected => PeerErr::Denied,
    }
}

fn wire_reason(r: job::ExitReason) -> wire::ExitReason {
    match r {
        job::ExitReason::Normal => wire::ExitReason::Normal,
        job::ExitReason::Killed => wire::ExitReason::Killed,
        job::ExitReason::Wall => wire::ExitReason::Wall,
        job::ExitReason::Cpu => wire::ExitReason::Cpu,
        job::ExitReason::Mem => wire::ExitReason::Mem,
        job::ExitReason::NodeQuit => wire::ExitReason::NodeQuit,
        job::ExitReason::SpawnFailed => wire::ExitReason::SpawnFailed,
        job::ExitReason::CallerRevoked => wire::ExitReason::CallerRevoked,
    }
}

fn wire_exit(x: job::ExitInfo) -> wire::ExitInfo {
    wire::ExitInfo {
        code: x.code,
        signal: x.signal,
        reason: wire_reason(x.reason),
        started_ms: x.started_ms,
        ended_ms: x.ended_ms,
        out_bytes: x.out_bytes,
    }
}

fn wire_state(s: job::JobState) -> wire::JobState {
    match s {
        job::JobState::Pending => wire::JobState::Pending,
        job::JobState::Running => wire::JobState::Running,
        job::JobState::Exited(x) => wire::JobState::Exited(wire_exit(x)),
    }
}

fn wire_stream(s: ring::Stream) -> wire::Stream {
    match s {
        ring::Stream::Out => wire::Stream::Out,
        ring::Stream::Err => wire::Stream::Err,
        ring::Stream::Pty => wire::Stream::Pty,
    }
}

fn job_sig(s: wire::Sig) -> job::Sig {
    match s {
        wire::Sig::Int => job::Sig::Int,
        wire::Sig::Term => job::Sig::Term,
        wire::Sig::Kill => job::Sig::Kill,
        wire::Sig::Hup => job::Sig::Hup,
        wire::Sig::Quit => job::Sig::Quit,
        wire::Sig::Usr1 => job::Sig::Usr1,
        wire::Sig::Usr2 => job::Sig::Usr2,
    }
}

fn preview(s: &str) -> String {
    if s.len() <= CMD_PREVIEW_MAX {
        return s.to_owned();
    }
    let mut end = CMD_PREVIEW_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn job_limits(p: &Policy) -> job::Limits {
    let l = &p.limits;
    job::Limits {
        jobs: l.jobs as usize,
        jobs_per_caller: l.jobs_per_caller as usize,
        spawns_per_min: l.spawns_per_min as usize,
        wall: Some(l.wall),
        ring: l.ring,
        cpu: l.cpu,
        mem: l.mem,
        ..job::Limits::default()
    }
}

fn cwd_text(c: &wire::Cwd) -> String {
    match c {
        wire::Cwd::Project(p) => p.as_str().to_owned(),
        wire::Cwd::Abs(s) => s.clone(),
        wire::Cwd::Home => "~".to_owned(),
    }
}

// `name` in dir as it would run; on windows a name that already has its extension counts too
fn program_in(dir: &Path, name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let p = dir.join(name);
        if Path::new(name).extension().is_some() && p.is_file() {
            return Some(p);
        }
    }
    sys::paths::executable_in(dir, name)
}

impl Services {
    pub fn new(cfg: ServicesCfg) -> io::Result<Arc<Services>> {
        let store = PolicyStore::new(&cfg.config);
        let limits = store
            .load()
            .map(|l| job_limits(&l.policy))
            .unwrap_or_default();
        let table = Table::new(TableCfg::new(
            cfg.root.clone(),
            limits,
            Some(cfg.audit.clone()),
        ))?;
        let offers = Offers::open(&cfg.state, &cfg.project, cfg.key.0)?;
        let tmp = match Tmp::open(&cfg.state) {
            Ok(t) => t,
            Err(e) => {
                let _ = offers.shutdown();
                return Err(e);
            }
        };
        let clock = cfg.clock.unwrap_or_else(inventory::system_clock);
        let source = cfg.load.unwrap_or_else(|| Box::new(SysLoad::new()));
        Ok(Arc::new_cyclic(|me| Services {
            me: me.clone(),
            key: cfg.key,
            root: cfg.root,
            transport: cfg.transport,
            prompter: cfg.prompter,
            approvals: cfg.approvals,
            roster: cfg.roster,
            audit: cfg.audit,
            on_deny: cfg.on_deny,
            store,
            table,
            sampler: Sampler::new(source, clock.clone()),
            offers,
            tmp,
            downloads: cfg.downloads,
            clock,
            node_is_root: policy::running_as_root(),
            attached: Mutex::new(HashMap::new()),
            asks: Mutex::new(Asks::default()),
            refusals: Mutex::new(HashMap::new()),
            workers: Workers::default(),
            closed: AtomicBool::new(false),
            started_on: Mutex::new(HashSet::new()),
        }))
    }

    fn arc(&self) -> Option<Arc<Services>> {
        self.me.upgrade()
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    // lan only when both the project and the session say so; a roster can then only restrict
    fn transport_of(&self, caller: &CallerInfo) -> Transport {
        match self.transport {
            Transport::Lan => caller.transport,
            t => t,
        }
    }

    // approved here and not denied, on the roster where there is one; the role is the lowest that applies
    fn standing(&self, caller: &CallerInfo) -> Result<Ceiling, PeerErr> {
        let ceiling = match self.approvals.admission(&caller.key) {
            Admission::Approved(c) => c,
            Admission::Denied | Admission::Unknown => return Err(PeerErr::Denied),
        };
        let role = match self.transport_of(caller) {
            Transport::Lan => ceiling,
            Transport::Relay | Transport::Cloud => match self.roster.member(&caller.key) {
                Some(m) => m.role.min(ceiling),
                None => return Err(PeerErr::Denied),
            },
        };
        Ok(if caller.access == Access::Viewer {
            Ceiling::Viewer
        } else {
            role.min(caller.ceiling)
        })
    }

    fn exec_gate(&self, caller: &CallerInfo) -> Result<Actor, PeerErr> {
        if self.closed() {
            return Err(PeerErr::Denied);
        }
        match self.standing(caller)? {
            Ceiling::Viewer => Err(PeerErr::Viewer),
            Ceiling::Editor => Ok(Actor::Caller(caller.key.0)),
        }
    }

    // returns None when the reply goes out later through `tx`
    pub fn handle(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        op: PeerOp,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        if op.validate().is_err() {
            return Some(Err(PeerErr::Invalid));
        }
        // every refused spawn is audited, an unadmitted caller's too
        let op = match op {
            PeerOp::Spawn(req) => return self.spawn_req(caller, id, req, tx),
            op => op,
        };
        if let Err(e) = self.standing(caller) {
            return Some(Err(e));
        }
        match op {
            PeerOp::Inventory => Some(Ok(PeerReply::Inventory(self.inventory()))),
            PeerOp::SharedList => {
                let mut v = self.offers.list();
                v.truncate(OFFERS_MAX);
                Some(Ok(PeerReply::SharedList(v)))
            }
            PeerOp::SharedStat { id: obj } => Some(
                self.offers
                    .stat(&obj)
                    .map(PeerReply::SharedStat)
                    .ok_or(PeerErr::NotFound),
            ),
            PeerOp::SharedPull { id: obj, range } => self.shared_pull(caller, id, obj, range, tx),
            PeerOp::SharedDelete { id: obj } => Some(if caller.key != self.key {
                Err(PeerErr::Denied)
            } else if self.offers.unpublish(&obj) {
                Ok(PeerReply::Done)
            } else {
                Err(PeerErr::NotFound)
            }),
            op => self.job_op(caller, id, op, tx),
        }
    }

    fn job_op(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        op: PeerOp,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        let actor = match self.exec_gate(caller) {
            Ok(a) => a,
            Err(e) => return Some(Err(e)),
        };
        let done = |r: Result<(), ex::Error>| Some(r.map(|()| PeerReply::Done).map_err(peer_err));
        match op {
            PeerOp::Jobs { .. } => Some(Ok(PeerReply::Jobs(self.jobs_view(actor)))),
            PeerOp::Attach {
                job, from, credit, ..
            } => self.attach(caller, actor, id, job, from, credit, tx),
            PeerOp::Detach { job } => {
                let had = self.drop_attachment(&caller.key, job);
                if had || self.table.wait(actor, job, Duration::ZERO).is_ok() {
                    Some(Ok(PeerReply::Done))
                } else {
                    Some(Err(PeerErr::NotFound))
                }
            }
            PeerOp::Input { job, data, eof } => done(self.table.input(actor, job, &data.0, eof)),
            PeerOp::Signal { job, sig } => done(self.table.signal(actor, job, job_sig(sig))),
            PeerOp::Resize { job, rows, cols } => done(self.table.resize(actor, job, rows, cols)),
            PeerOp::Forget { job } => {
                self.drop_attachment(&caller.key, job);
                done(self.table.forget(actor, job))
            }
            PeerOp::Wait { job, timeout_ms } => self.wait(caller, actor, id, job, timeout_ms, tx),
            PeerOp::Inventory
            | PeerOp::Spawn(_)
            | PeerOp::SharedList
            | PeerOp::SharedStat { .. }
            | PeerOp::SharedPull { .. }
            | PeerOp::SharedDelete { .. } => Some(Err(PeerErr::Invalid)),
        }
    }

    // a remote caller only ever sees its own jobs, whatever `mine` says
    fn jobs_view(&self, actor: Actor) -> Vec<wire::JobView> {
        let mut out: Vec<wire::JobView> = self
            .table
            .jobs(actor, true)
            .into_iter()
            .map(|j| {
                let (first, end) = self
                    .table
                    .attach(actor, j.job, 0)
                    .map_or((0, j.out_end), |r| (r.first, r.end));
                wire::JobView {
                    job: j.job,
                    caller: j.caller.key,
                    label: j.label.as_deref().and_then(|l| Name::new(l).ok()),
                    cmd: preview(&j.cmd),
                    state: wire_state(j.state),
                    created_ms: j.started_ms,
                    pty: j.pty,
                    first,
                    end: end.max(first),
                }
            })
            .collect();
        let skip = out.len().saturating_sub(JOBS_LIST_MAX);
        out.drain(..skip);
        out
    }

    fn wait(
        &self,
        caller: &CallerInfo,
        actor: Actor,
        id: ReqId,
        job: JobId,
        timeout_ms: u32,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        match self.table.wait(actor, job, Duration::ZERO) {
            Err(e) => return Some(Err(peer_err(e))),
            Ok(Some(x)) => return Some(Ok(PeerReply::Waited(Some(wire_exit(x))))),
            Ok(None) if timeout_ms == 0 => return Some(Ok(PeerReply::Waited(None))),
            Ok(None) => {}
        }
        let Some(svc) = self.arc() else {
            return Some(Err(PeerErr::Denied));
        };
        let until = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        // the table wakes every waiter when a job ends and when it stops
        let run = move || {
            let left = until.saturating_duration_since(Instant::now());
            let res = match svc.table.wait(actor, job, left) {
                Ok(x) => Ok(PeerReply::Waited(x.map(wire_exit))),
                Err(e) => Err(peer_err(e)),
            };
            tx.send(PeerMsg::Resp { id, res });
        };
        match self.workers.spawn(caller.key, "proj-peer-wait", true, run) {
            Ok(()) => None,
            Err(e) => Some(Err(e)),
        }
    }

    fn drop_attachment(&self, key: &PeerKey, job: JobId) -> bool {
        let gone = lock(&self.attached).remove(&(*key, job));
        gone.inspect(|a| a.halt()).is_some()
    }

    #[allow(clippy::too_many_arguments)]
    fn attach(
        &self,
        caller: &CallerInfo,
        actor: Actor,
        id: ReqId,
        job: JobId,
        from: u64,
        credit: u32,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        let reader = match self.table.attach(actor, job, from) {
            Ok(r) => r,
            Err(e) => return Some(Err(peer_err(e))),
        };
        let (wake, woken) = bounded(1);
        let att = Arc::new(Attachment {
            credit: Mutex::new(u64::from(credit)),
            stop: AtomicBool::new(false),
            wake,
        });
        reader.notify(att.wake.clone());
        let key = caller.key;
        if let Some(old) = lock(&self.attached).insert((key, job), att.clone()) {
            old.halt();
        }
        let Some(svc) = self.arc() else {
            lock(&self.attached).remove(&(key, job));
            return Some(Err(PeerErr::Denied));
        };
        let a = att.clone();
        let run = move || svc.pump(key, actor, id, reader, &a, &woken, &*tx);
        match self.workers.spawn(key, "proj-peer-attach", true, run) {
            Ok(()) => None,
            Err(e) => {
                lock(&self.attached).remove(&(key, job));
                Some(Err(e))
            }
        }
    }

    // sends `Out` frames while credit lasts and never more than it; the job itself never waits on this
    #[allow(clippy::too_many_arguments)]
    fn pump(
        &self,
        key: PeerKey,
        actor: Actor,
        id: ReqId,
        mut reader: Reader,
        att: &Arc<Attachment>,
        woken: &Receiver<()>,
        tx: &dyn Tx,
    ) {
        let job = reader.job;
        let head = PeerReply::Attached {
            job,
            first: reader.first,
            end: reader.end.max(reader.first),
            dropped: reader.dropped,
        };
        let mut ok = tx.send(PeerMsg::Resp { id, res: Ok(head) });
        while ok && !att.stop.load(Ordering::Acquire) && !self.closed() {
            let budget = (*lock(&att.credit)).min(OUT_MAX as u64) as usize;
            if budget > 0 {
                let c = reader.read(budget);
                if !c.is_empty() {
                    for f in c.frames {
                        *lock(&att.credit) -= f.data.len() as u64;
                        let out = PeerMsg::Out {
                            job,
                            stream: wire_stream(f.stream),
                            off: f.off,
                            data: crate::proto::Bytes(f.data),
                        };
                        if !tx.send(out) {
                            ok = false;
                            break;
                        }
                    }
                    continue;
                }
                if c.closed && c.next() >= c.end {
                    if let Ok(Some(x)) = self.table.wait(actor, job, EXIT_GRACE) {
                        let exit = wire_exit(x);
                        tx.send(PeerMsg::Event(wire::JobEvent::Exited { job, exit }));
                    }
                    break;
                }
            }
            // new output, credit, a halt and the job's end all wake it
            let _ = woken.recv();
        }
        let mut m = lock(&self.attached);
        if m.get(&(key, job)).is_some_and(|a| Arc::ptr_eq(a, att)) {
            m.remove(&(key, job));
        }
    }

    // more room for an attachment's output; it never grows past CREDIT_MAX
    pub fn credit(&self, caller: &CallerInfo, job: JobId, bytes: u32) {
        let att = lock(&self.attached).get(&(caller.key, job)).cloned();
        if let Some(a) = att {
            let mut c = lock(&a.credit);
            *c = c
                .saturating_add(u64::from(bytes))
                .min(u64::from(CREDIT_MAX));
            drop(c);
            let _ = a.wake.try_send(());
        }
    }

    // the session to this caller ended: its output streams stop, its jobs go on
    pub fn detach_caller(&self, caller: &CallerInfo) {
        self.halt_attachments(&caller.key);
    }

    fn halt_attachments(&self, key: &PeerKey) {
        let mut m = lock(&self.attached);
        let mine: Vec<(PeerKey, JobId)> = m.keys().filter(|(k, _)| k == key).copied().collect();
        for k in mine {
            if let Some(a) = m.remove(&k) {
                a.halt();
            }
        }
    }

    // revoked, denied or lowered to viewer: its streams stop and its running jobs end
    pub fn revoke_caller(&self, key: &PeerKey) {
        self.halt_attachments(key);
        lock(&self.asks).pending.remove(key);
        self.table.kill_caller(&key.0, &key.fpr_hex());
    }

    // the keys, other than this machine's own, that own a job still running, with or without a session
    pub fn job_callers(&self) -> Vec<PeerKey> {
        let keys: HashSet<PeerKey> = self
            .table
            .jobs(Actor::Local, false)
            .into_iter()
            .filter(|j| !j.state.finished())
            .map(|j| PeerKey(j.caller.key))
            .filter(|k| *k != self.key)
            .collect();
        keys.into_iter().collect()
    }

    fn load_of(&self, key: &PeerKey) -> Load {
        let c = self
            .table
            .counts(Some(&key.0), now_ms().saturating_sub(60_000));
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Load {
            jobs: count(c.running),
            caller_jobs: count(c.caller_running),
            caller_spawns_last_min: count(c.caller_recent),
        }
    }

    fn cwd_dir(&self, cwd: &wire::Cwd) -> Option<PathBuf> {
        match cwd {
            wire::Cwd::Project(rel) => Some(self.root.join(rel.as_str())),
            wire::Cwd::Abs(s) => Some(PathBuf::from(s)),
            wire::Cwd::Home => crate::config::home().ok(),
        }
    }

    // argv[0] through this node's own PATH, never the caller's; relative PATH entries are skipped. a
    // path argv[0] may not climb with `..`, and what runs is the canonical file the policy matched
    fn resolve_program(&self, argv0: &str, cwd: &wire::Cwd) -> Result<Found, &'static str> {
        let windows = cfg!(windows);
        let found = if pattern::names_dir(argv0, windows) {
            if !pattern::plain_program_path(argv0, windows) {
                return Err("the program path has a '.' or '..' component");
            }
            let p = Path::new(argv0);
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.cwd_dir(cwd)
                    .ok_or("the working directory is not known")?
                    .join(p)
            };
            let (dir, name) = (p.parent(), p.file_name().and_then(|n| n.to_str()));
            dir.zip(name).and_then(|(d, n)| program_in(d, n))
        } else {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .filter(|d| d.is_absolute())
                    .find_map(|d| program_in(&d, argv0))
            })
        };
        let missing = "the program was not found as a file this node can run";
        let found = found.ok_or(missing)?;
        let canonical = sys::paths::canonicalize(&found).map_err(|_| missing)?;
        let path = canonical
            .to_str()
            .filter(|_| canonical.is_absolute())
            .ok_or("the program's path is not absolute utf-8")?
            .to_owned();
        let root = sys::paths::canonicalize(&self.root).ok();
        let resolved = ResolvedProgram::resolve(argv0, &found, &canonical, root.as_deref());
        let arg0 = found.to_str().filter(|f| *f != path).map(str::to_owned);
        Ok(Found {
            path,
            arg0,
            resolved,
        })
    }

    // logged in full up to REFUSALS_PER_MIN a minute for each key, then once more with a note; past
    // that only counted, and the count is logged when the minute is over or the node stops
    fn refuse(&self, caller: &CallerInfo, req: &wire::SpawnReq, why: &str) {
        let now = Instant::now();
        let (summary, note, quiet) = {
            let mut m = lock(&self.refusals);
            let r = m.entry(caller.key).or_insert_with(|| Refusals {
                since: now,
                logged: 0,
                unlogged: 0,
                name: caller.name.as_str().to_owned(),
            });
            let mut summary = None;
            if now.saturating_duration_since(r.since) >= REFUSAL_WINDOW {
                summary = (r.unlogged > 0).then_some(r.unlogged);
                (r.since, r.logged, r.unlogged) = (now, 0, 0);
            }
            let (note, quiet) = if r.logged < REFUSALS_PER_MIN {
                (false, false)
            } else if r.logged == REFUSALS_PER_MIN {
                (true, false)
            } else {
                r.unlogged += 1;
                (false, true)
            };
            if !quiet {
                r.logged += 1;
            }
            (summary, note, quiet)
        };
        if let Some(n) = summary {
            self.log_unlogged(&caller.key, caller.name.as_str(), n);
        }
        if quiet {
            return;
        }
        let mut ev = Event::new(
            Kind::Refuse,
            Side::Target,
            &caller.key.0,
            caller.name.as_str(),
        );
        match &req.cmd {
            wire::Cmd::Argv(a) => ev.refused_cmd(a, None),
            wire::Cmd::Shell(s) => ev.refused_cmd(&[], Some(s)),
        }
        ev.cwd = Some(cwd_text(&req.cwd));
        ev.decision = Some("deny".into());
        ev.reason = Some(if note {
            format!(
                "{why}; over {REFUSALS_PER_MIN} refusals this minute, further ones are only counted"
            )
        } else {
            why.to_owned()
        });
        let _ = self.audit.append(&ev);
    }

    fn log_unlogged(&self, key: &PeerKey, name: &str, n: u32) {
        let mut ev = Event::new(Kind::Refuse, Side::Target, &key.0, name);
        ev.decision = Some("deny".into());
        ev.reason = Some(format!(
            "{n} more refusals in a minute were counted, not logged"
        ));
        let _ = self.audit.append(&ev);
    }

    fn request(
        &self,
        caller: &CallerInfo,
        req: &wire::SpawnReq,
        program: Option<ResolvedProgram>,
    ) -> Request {
        Request {
            caller_key: caller.key,
            caller_name: caller.name.clone(),
            cmd: match &req.cmd {
                wire::Cmd::Argv(a) => policy::Cmd::Argv(a.clone()),
                wire::Cmd::Shell(s) => policy::Cmd::Shell(s.clone()),
            },
            program,
            cwd: match &req.cwd {
                wire::Cwd::Project(p) => policy::Cwd::Project(p.clone()),
                wire::Cwd::Abs(s) => policy::Cwd::Abs(s.clone()),
                wire::Cwd::Home => policy::Cwd::Home,
            },
            env: req.env.iter().map(|(k, _)| k.as_str().to_owned()).collect(),
            pty: req.pty.is_some(),
            stdin: req.stdin,
            limits: policy::ReqLimits {
                wall_s: req.limits.wall_s,
                cpu_s: req.limits.cpu_s,
                mem: req.limits.mem,
                ring: req.limits.ring,
            },
        }
    }

    // the policy side of a spawn: the policy, the program it names and what the policy decides. a refusal is
    // audited here
    fn plan(
        &self,
        caller: &CallerInfo,
        req: &wire::SpawnReq,
        origin: Origin,
    ) -> Result<Plan, Refused> {
        let policy = match self.store.load() {
            Ok(l) => l.policy,
            Err(e) => {
                let why = format!("the exec policy cannot be read: {e}");
                self.refuse(caller, req, &why);
                return Err(Refused {
                    err: PeerErr::Denied,
                    why,
                });
            }
        };
        self.table.set_limits(job_limits(&policy));
        let found = match &req.cmd {
            wire::Cmd::Argv(a) => match a.first().map(|a0| self.resolve_program(a0, &req.cwd)) {
                Some(Ok(f)) => Some(f),
                Some(Err(why)) => {
                    self.refuse(caller, req, why);
                    return Err(Refused {
                        err: PeerErr::Invalid,
                        why: why.to_owned(),
                    });
                }
                None => None,
            },
            wire::Cmd::Shell(_) => None,
        };
        let request = self.request(caller, req, found.as_ref().map(|f| f.resolved.clone()));
        let local = origin == Origin::Local;
        let ctx = Context {
            transport: if local {
                Transport::Lan
            } else {
                self.transport_of(caller)
            },
            interactive: local || self.prompter.interactive(),
            node_is_root: self.node_is_root,
            load: self.load_of(&caller.key),
        };
        let why = if local {
            policy::explain(&policy, &request, &OwnUser, &NoRoster, &ctx)
        } else {
            policy::explain(&policy, &request, &*self.approvals, &*self.roster, &ctx)
        };
        Ok(Plan {
            policy,
            found,
            request,
            why,
        })
    }

    fn spawn_req(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        req: wire::SpawnReq,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        if let Err(e) = self.exec_gate(caller) {
            self.refuse(
                caller,
                &req,
                if e == PeerErr::Viewer {
                    "viewer"
                } else {
                    "not admitted"
                },
            );
            return Some(Err(e));
        }
        let Plan {
            policy,
            found,
            request,
            why,
        } = match self.plan(caller, &req, Origin::Remote) {
            Ok(p) => p,
            Err(r) => return Some(Err(r.err)),
        };
        match why.decision {
            Decision::Run { .. } => {
                Some(self.run(caller, req, found, &policy, "run", &why.to_string()))
            }
            Decision::Deny { reason } => {
                self.refuse(caller, &req, &why.to_string());
                Some(Err(deny_err(reason)))
            }
            Decision::Ask { .. } => self.ask(caller, id, req, request, found, &policy, tx),
        }
    }

    // a job of this machine's own user, run by the same policy and audit log as a remote caller's. the one
    // who would answer a prompt is the one asking, so what would prompt runs; deny rules, the mode, limits and
    // the working directory rule still refuse
    pub fn spawn_local(
        &self,
        name: &Name,
        req: wire::SpawnReq,
    ) -> Result<(JobId, wire::JobState), ex::Error> {
        req.validate()
            .map_err(|w| ex::Error::Invalid(w.to_owned()))?;
        if self.closed() {
            return Err(ex::Error::Denied("this node is stopping".into()));
        }
        let me = CallerInfo {
            key: self.key,
            name: name.clone(),
            access: Access::Owner,
            ceiling: Ceiling::Editor,
            ephemeral: false,
            scoped: false,
            transport: self.transport,
        };
        let Plan {
            policy, found, why, ..
        } = self
            .plan(&me, &req, Origin::Local)
            .map_err(|r| match r.err {
                PeerErr::Invalid => ex::Error::Invalid(r.why),
                _ => ex::Error::Denied(r.why),
            })?;
        let reason = match why.decision {
            Decision::Deny { .. } => {
                self.refuse(&me, &req, &why.to_string());
                return Err(ex::Error::Denied(why.to_string()));
            }
            Decision::Ask { .. } => format!("{why}; run for this machine's own user"),
            Decision::Run { .. } => why.to_string(),
        };
        let s = self.launch(&me, req, found, &policy, "local", &reason, &|| {
            !self.closed()
        })?;
        Ok((s.job, wire_state(s.state)))
    }

    // whether the command runs git, itself or through a wrapper or shell string
    fn runs_git(cmd: &wire::Cmd, found: Option<&Found>) -> bool {
        let git = |argv: &[String], r: &ResolvedProgram| pattern::runs(argv, r, &["git"]);
        match (cmd, found) {
            (wire::Cmd::Argv(a), Some(f)) => git(a, &f.resolved),
            (wire::Cmd::Argv(_), None) => false,
            // a string too deep to read is treated as running git, so the job still gets the hardening
            (wire::Cmd::Shell(s), _) => pattern::shell_commands(s).ok().is_none_or(|cmds| {
                cmds.iter()
                    .any(|a| git(a, &ResolvedProgram::unresolved(&a[0], cfg!(windows))))
            }),
        }
    }

    fn run(
        &self,
        caller: &CallerInfo,
        req: wire::SpawnReq,
        found: Option<Found>,
        policy: &Policy,
        decision: &str,
        reason: &str,
    ) -> Result<PeerReply, PeerErr> {
        self.launch(caller, req, found, policy, decision, reason, &|| {
            self.exec_gate(caller).is_ok()
        })
        .map(|s| PeerReply::Spawned {
            job: s.job,
            state: wire_state(s.state),
        })
        .map_err(peer_err)
    }

    // the request as the job table takes it; argv[0] becomes the canonical program the policy matched
    #[allow(clippy::too_many_arguments)]
    fn launch(
        &self,
        caller: &CallerInfo,
        req: wire::SpawnReq,
        found: Option<Found>,
        policy: &Policy,
        decision: &str,
        reason: &str,
        admitted: &dyn Fn() -> bool,
    ) -> Result<job::Spawned, ex::Error> {
        let mut vars = Vec::new();
        if Self::runs_git(&req.cmd, found.as_ref()) {
            let root = sys::paths::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
            vars = crate::exec::env::git_vars(&root);
        }
        let mut arg0 = None;
        let cmd = match req.cmd {
            wire::Cmd::Argv(mut a) => {
                let (Some(first), Some(f)) = (a.first_mut(), found) else {
                    return Err(ex::Error::Invalid("the program was not resolved".into()));
                };
                *first = f.path;
                arg0 = f.arg0;
                spawn::Cmd::Argv(a)
            }
            wire::Cmd::Shell(s) => spawn::Cmd::Shell(s),
        };
        let sreq = spawn::SpawnReq {
            cmd,
            cwd: match req.cwd {
                wire::Cwd::Project(p) => spawn::Cwd::Project(p.as_str().to_owned()),
                wire::Cwd::Abs(s) => spawn::Cwd::Abs(s),
                wire::Cwd::Home => spawn::Cwd::Home,
            },
            env: req
                .env
                .into_iter()
                .map(|(k, v)| (k.as_str().to_owned(), v))
                .collect(),
            stdin: req.stdin,
            pty: req.pty,
            limits: spawn::ReqLimits {
                wall: req.limits.wall_s.map(|s| Duration::from_secs(u64::from(s))),
                cpu: req.limits.cpu_s.map(|s| Duration::from_secs(u64::from(s))),
                mem: req.limits.mem,
                ring: req.limits.ring.map(u64::from),
            },
            label: req.label.map(|l| l.as_str().to_owned()),
            arg0,
            nonce: req.nonce,
        };
        let grant = Grant {
            env: JobEnv {
                pass: policy.env.pass.clone(),
                caller: policy.env.caller.clone(),
            },
            vars,
            cwd_any: policy.cwd_any,
            decision: decision.to_owned(),
            reason: reason.to_owned(),
        };
        let who = Caller {
            key: caller.key.0,
            name: caller.name.as_str().to_owned(),
        };
        self.table.spawn_checked(&who, sreq, &grant, admitted, true)
    }

    fn begin_ask(&self, key: &PeerKey) -> Result<(), PeerErr> {
        let now = (self.clock)();
        let mut a = lock(&self.asks);
        a.banned.retain(|_, until| now < *until);
        a.rejects.retain(|_, r| {
            r.back()
                .is_some_and(|t| now.saturating_duration_since(*t) <= REJECT_WINDOW)
        });
        if a.banned.contains_key(key) {
            return Err(PeerErr::Denied);
        }
        if a.pending.contains(key) || a.pending.len() >= PROMPTS_MAX {
            return Err(PeerErr::Busy);
        }
        a.pending.insert(*key);
        Ok(())
    }

    // three rejections or unanswered prompts within the window refuse the caller without a prompt for an
    // hour; an unanswered one alone holds it off for a minute, so no caller keeps a prompt slot taken
    fn end_ask(&self, key: &PeerKey, reply: Reply) {
        let now = (self.clock)();
        let mut a = lock(&self.asks);
        a.pending.remove(key);
        if !matches!(reply, Reply::Reject | Reply::Timeout) {
            return;
        }
        if reply == Reply::Timeout {
            a.banned.insert(*key, now + TIMEOUT_COOLDOWN);
        }
        let r = a.rejects.entry(*key).or_default();
        r.push_back(now);
        while r
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > REJECT_WINDOW)
        {
            r.pop_front();
        }
        if r.len() >= REJECTS_MAX {
            a.rejects.remove(key);
            a.banned.insert(*key, now + REJECT_BAN);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ask(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        req: wire::SpawnReq,
        request: Request,
        found: Option<Found>,
        policy: &Policy,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        if let Err(e) = self.begin_ask(&caller.key) {
            let why = if e == PeerErr::Busy {
                "a prompt for this caller is already open"
            } else {
                "refused for a while after rejected or unanswered prompts"
            };
            self.refuse(caller, &req, why);
            return Some(Err(e));
        }
        let Some(svc) = self.arc() else {
            lock(&self.asks).pending.remove(&caller.key);
            return Some(Err(PeerErr::Denied));
        };
        let who = caller.clone();
        let timeout = policy.prompt_timeout;
        let run = move || {
            let ask = ExecAsk {
                caller: who.clone(),
                request: request.clone(),
                timeout,
            };
            let reply = svc.prompter.ask(ask);
            svc.end_ask(&who.key, reply);
            let res = svc.answered(&who, req, &request, found, reply);
            tx.send(PeerMsg::Resp { id, res });
        };
        match self.workers.spawn(caller.key, "proj-peer-ask", false, run) {
            Ok(()) => None,
            Err(e) => {
                lock(&self.asks).pending.remove(&caller.key);
                Some(Err(e))
            }
        }
    }

    // standing and policy are read again: the caller may have been revoked while the prompt was open
    fn answered(
        &self,
        caller: &CallerInfo,
        req: wire::SpawnReq,
        request: &Request,
        found: Option<Found>,
        reply: Reply,
    ) -> Result<PeerReply, PeerErr> {
        match policy::answer(request, reply) {
            Decision::Run { remember } => {
                if let Err(e) = self.exec_gate(caller) {
                    self.refuse(
                        caller,
                        &req,
                        "no longer admitted when the prompt was answered",
                    );
                    return Err(e);
                }
                let mut reason = "answered at the prompt".to_owned();
                if let Some(r) = remember {
                    reason = match self
                        .store
                        .remember(caller.key, Some(caller.name.clone()), &r)
                    {
                        Ok(_) => match &r {
                            Remember::Allow(p) => {
                                format!("answered at the prompt; remembered '{p}'")
                            }
                            Remember::Shell(s) => {
                                format!("answered at the prompt; remembered shell '{s}'")
                            }
                        },
                        Err(e) => format!("answered at the prompt; not remembered: {e}"),
                    };
                }
                let policy = match self.store.load() {
                    Ok(l) => l.policy,
                    Err(e) => {
                        self.refuse(
                            caller,
                            &req,
                            &format!("the exec policy cannot be read: {e}"),
                        );
                        return Err(PeerErr::Denied);
                    }
                };
                self.table.set_limits(job_limits(&policy));
                self.run(caller, req, found, &policy, "prompt", &reason)
            }
            Decision::Deny { reason } => {
                let why = match reply {
                    Reply::Timeout => "the prompt was not answered in time",
                    Reply::RejectForever => "rejected at the prompt; the key is denied",
                    _ => "rejected at the prompt",
                };
                self.refuse(caller, &req, why);
                if reply == Reply::RejectForever {
                    (self.on_deny)(&caller.key);
                    self.revoke_caller(&caller.key);
                }
                Err(deny_err(reason))
            }
            Decision::Ask { .. } => Err(PeerErr::Denied),
        }
    }

    fn shared_pull(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        obj: ObjId,
        range: Option<(u64, u32)>,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        if self.closed() {
            return Some(Err(PeerErr::NotFound));
        }
        let Some(slot) = self.offers.pull_slot(&caller.key) else {
            return Some(Err(PeerErr::Busy));
        };
        let served = match self.offers.open_body(&obj, range) {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        let run = move || {
            let _slot = slot;
            served.send(id, &*tx);
        };
        match self.workers.spawn(caller.key, "proj-peer-pull", true, run) {
            Ok(()) => None,
            Err(e) => Some(Err(e)),
        }
    }

    fn policy_now(&self) -> Option<Policy> {
        self.store.load().ok().map(|l| l.policy)
    }

    fn exec_open(&self, p: Option<&Policy>) -> bool {
        p.is_some_and(|p| p.mode != Mode::Off && !(self.node_is_root && !p.allow_root))
            && spawn::caps().exec
    }

    fn beacon_with(&self, seq: u64, p: Option<&Policy>) -> Beacon {
        let running = self.table.counts(None, 0).running;
        let jobs = JobCount {
            running: u32::try_from(running).unwrap_or(u32::MAX),
            max: p.map_or(0, |p| p.limits.jobs),
        };
        let mode = p.map_or(Mode::Off, |p| p.mode);
        inventory::beacon(seq, self.sampler.reading(), jobs, mode, spawn::caps().pty)
    }

    pub fn caps(&self) -> Caps {
        let p = self.policy_now();
        let c = spawn::caps();
        Caps {
            exec: self.exec_open(p.as_ref()),
            pty: c.pty,
            shared: true,
            mem_limit: c.mem_limit,
        }
    }

    pub fn inventory(&self) -> Inv {
        let p = self.policy_now();
        let c = spawn::caps();
        let caps = Caps {
            exec: self.exec_open(p.as_ref()),
            pty: c.pty,
            shared: true,
            mem_limit: c.mem_limit,
        };
        inventory::inv(caps, self.beacon_with(0, p.as_ref()))
    }

    pub fn beacon(&self, seq: u64) -> Beacon {
        self.beacon_with(seq, self.policy_now().as_ref())
    }

    pub fn note_started_on(&self, key: PeerKey) {
        lock(&self.started_on).insert(key);
    }

    pub fn forget_started_on(&self, key: &PeerKey) {
        lock(&self.started_on).remove(key);
    }

    pub fn started_on(&self) -> Vec<PeerKey> {
        lock(&self.started_on).iter().copied().collect()
    }

    // the node's own front ends see and steer every job
    pub fn local_jobs(&self) -> Vec<job::JobView> {
        self.table.jobs(Actor::Local, false)
    }

    pub fn local_logs(&self, job: JobId, from: u64) -> Result<Reader, ex::Error> {
        self.table.attach(Actor::Local, job, from)
    }

    pub fn local_kill(&self, job: JobId) -> Result<(), ex::Error> {
        self.table.kill(Actor::Local, job)
    }

    pub fn local_input(&self, job: JobId, data: &[u8], eof: bool) -> Result<(), ex::Error> {
        self.table.input(Actor::Local, job, data, eof)
    }

    pub fn local_signal(&self, job: JobId, sig: wire::Sig) -> Result<(), ex::Error> {
        self.table.signal(Actor::Local, job, job_sig(sig))
    }

    pub fn local_resize(&self, job: JobId, rows: u16, cols: u16) -> Result<(), ex::Error> {
        self.table.resize(Actor::Local, job, rows, cols)
    }

    // a finished job and its output leave this machine's table
    pub fn local_forget(&self, job: JobId) -> Result<(), ex::Error> {
        self.table.forget(Actor::Local, job)
    }

    pub fn publish(
        &self,
        path: &Path,
        name: Name,
        scope: Scope,
        keep: Option<Duration>,
    ) -> Result<Offer, Error> {
        if self.closed() {
            return Err(Error::Closed);
        }
        self.offers.publish(path, name, scope, keep)
    }

    pub fn unpublish(&self, id: ObjId) {
        self.offers.unpublish(&id);
    }

    // also offers what other sessions of the project on this device keep in their stores
    pub fn offer_from(&self, stores: &[String]) {
        self.offers.join(stores);
    }

    // ends every job while whoever runs one can still be told, and names those that ran; none starts after it
    pub fn end_jobs(&self) -> Vec<String> {
        let running = self.table.jobs(job::Actor::Local, false);
        let running = running.into_iter().filter(|j| !j.state.finished());
        let names = running.map(|j| j.cmd).collect();
        self.table.shutdown();
        names
    }

    pub fn offers(&self) -> Vec<Offer> {
        self.offers.list()
    }

    pub fn tmp_path(&self, hint: Option<&str>) -> io::Result<PathBuf> {
        self.tmp.path(hint)
    }

    // pulls offer `id` from another node; temp destinations live in this node's temp tree, the rest are never cleaned
    pub fn pull(&self, to: PullDest, id: ObjId, client: &dyn PullSource) -> io::Result<PathBuf> {
        let offer = client.stat(id)?;
        if offer.id != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the other machine answered for a different object",
            ));
        }
        let name = offers::file_name(offer.name.as_str())?;
        match to {
            PullDest::Path(p, force) => {
                let existing = if force {
                    Existing::Replace
                } else {
                    Existing::Refuse
                };
                if std::fs::metadata(&p).is_ok_and(|m| m.is_dir()) {
                    return offers::pull_into(&p, name.as_str(), existing, &offer, client);
                }
                let leaf = p.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} does not end in a utf-8 file name", p.display()),
                    )
                })?;
                let dir = match p.parent() {
                    Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                    _ => PathBuf::from("."),
                };
                offers::pull_into(&dir, leaf, existing, &offer, client)
            }
            PullDest::Downloads => {
                let dir = match &self.downloads {
                    Some(d) => d.clone(),
                    None => offers::downloads_dir()?,
                };
                std::fs::create_dir_all(&dir)?;
                offers::pull_into(&dir, name.as_str(), Existing::Number, &offer, client)
            }
            PullDest::Tmp(hint) => {
                let name = match hint {
                    Some(h) => offers::file_name(&h)?,
                    None => name,
                };
                offers::sweep_temp(self.tmp.node_dir(), std::time::SystemTime::now());
                let dir = self.tmp.fresh_dir()?;
                offers::pull_fresh(&dir, name.as_str(), &offer, client)
            }
        }
    }

    // pulls one of this node's own offers: the same pull as from another machine, read from the local store
    pub fn pull_local(&self, to: PullDest, id: ObjId) -> io::Result<PathBuf> {
        self.pull(to, id, &offers::LocalSource(&self.offers))
    }

    // every job ends with the usual escalation, streams stop, temp offers and temp paths go
    pub fn shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let all: Vec<Arc<Attachment>> = lock(&self.attached).drain().map(|(_, a)| a).collect();
        for a in all {
            a.halt();
        }
        let unlogged: Vec<(PeerKey, String, u32)> = lock(&self.refusals)
            .drain()
            .filter(|(_, r)| r.unlogged > 0)
            .map(|(k, r)| (k, r.name, r.unlogged))
            .collect();
        for (k, name, n) in unlogged {
            self.log_unlogged(&k, &name, n);
        }
        self.table.shutdown();
        self.workers.join();
        let _ = self.offers.shutdown();
        let _ = self.tmp.shutdown();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        exec::policy::RosterMember,
        peer::{
            offers::tests::{Sink, content},
            tmp::tests::state,
        },
        proto::{Bytes, RelPath},
    };
    use std::fs;

    const OWNER: PeerKey = PeerKey([7; 32]);
    const A: PeerKey = PeerKey([1; 32]);
    const B: PeerKey = PeerKey([2; 32]);
    const VIEWER: PeerKey = PeerKey([3; 32]);
    const DENIED: PeerKey = PeerKey([4; 32]);
    const STRANGER: PeerKey = PeerKey([5; 32]);
    const WAIT: Duration = Duration::from_secs(20);

    struct Keys;

    impl ApprovalsView for Keys {
        fn admission(&self, key: &PeerKey) -> Admission {
            match *key {
                A | B | OWNER => Admission::Approved(Ceiling::Editor),
                VIEWER => Admission::Approved(Ceiling::Viewer),
                DENIED => Admission::Denied,
                _ => Admission::Unknown,
            }
        }
    }

    // only A is on the server roster, as an editor
    struct OnlyA;

    impl RosterView for OnlyA {
        fn member(&self, key: &PeerKey) -> Option<RosterMember> {
            (*key == A).then_some(RosterMember {
                role: Ceiling::Editor,
                ephemeral: false,
                scoped: false,
            })
        }
    }

    struct Fake {
        interactive: bool,
        replies: Mutex<VecDeque<Reply>>,
        asked: Mutex<Vec<(Vec<String>, Duration)>>,
    }

    impl Prompter for Fake {
        fn interactive(&self) -> bool {
            self.interactive
        }

        fn ask(&self, ask: ExecAsk) -> Reply {
            let argv = match &ask.request.cmd {
                policy::Cmd::Argv(a) => a.clone(),
                policy::Cmd::Shell(s) => vec![s.clone()],
            };
            lock(&self.asked).push((argv, ask.timeout));
            lock(&self.replies).pop_front().unwrap_or(Reply::Timeout)
        }
    }

    struct Fx {
        st: PathBuf,
        svc: Arc<Services>,
        prompter: Arc<Fake>,
        denied: Arc<Mutex<Vec<PeerKey>>>,
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            self.svc.shutdown();
            let _ = fs::remove_dir_all(&self.st);
        }
    }

    fn fixture(tag: &str, mode: Mode, transport: Transport, replies: &[Reply]) -> Fx {
        fixture_clocked(tag, mode, transport, replies, None)
    }

    fn fixture_clocked(
        tag: &str,
        mode: Mode,
        transport: Transport,
        replies: &[Reply],
        clock: Option<inventory::Clock>,
    ) -> Fx {
        let st = state(tag);
        let root = st.join("root");
        fs::create_dir(&root).unwrap();
        let config = st.join("config");
        let store = PolicyStore::new(&config);
        store
            .edit(|p| {
                p.mode = mode;
                p.allow_root = true;
                p.prompt_timeout = Duration::from_secs(7);
                Ok(())
            })
            .unwrap();
        let prompter = Arc::new(Fake {
            interactive: true,
            replies: Mutex::new(replies.iter().copied().collect()),
            asked: Mutex::new(Vec::new()),
        });
        let denied = Arc::new(Mutex::new(Vec::new()));
        let d = denied.clone();
        let roster: Arc<dyn RosterView + Send + Sync> = match transport {
            Transport::Lan => Arc::new(NoRoster),
            _ => Arc::new(OnlyA),
        };
        let svc = Services::new(ServicesCfg {
            state: st.clone(),
            config,
            root,
            project: "proj-test".into(),
            key: OWNER,
            transport,
            prompter: prompter.clone(),
            approvals: Arc::new(Keys),
            roster,
            audit: Arc::new(Audit::open(&st.join("audit")).unwrap()),
            on_deny: Arc::new(move |k: &PeerKey| lock(&d).push(*k)),
            clock,
            load: None,
            downloads: Some(st.join("Downloads")),
        })
        .unwrap();
        Fx {
            st,
            svc,
            prompter,
            denied,
        }
    }

    fn caller(key: PeerKey, access: Access, transport: Transport) -> CallerInfo {
        CallerInfo {
            key,
            name: Name::new(&format!("m{}", key.0[0])).unwrap(),
            access,
            ceiling: Ceiling::Editor,
            ephemeral: false,
            scoped: false,
            transport,
        }
    }

    fn editor(key: PeerKey) -> CallerInfo {
        caller(key, Access::Editor, Transport::Lan)
    }

    fn argv(a: &[&str], nonce: u8) -> wire::SpawnReq {
        wire::SpawnReq {
            cmd: wire::Cmd::Argv(a.iter().map(|s| (*s).to_owned()).collect()),
            cwd: wire::Cwd::Project(RelPath::root()),
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: wire::Limits::default(),
            label: None,
            nonce: [nonce; 16],
        }
    }

    fn sh(s: &str, nonce: u8) -> wire::SpawnReq {
        argv(&["sh", "-c", s], nonce)
    }

    fn sink() -> Arc<Sink> {
        Arc::new(Sink::default())
    }

    fn call(
        fx: &Fx,
        c: &CallerInfo,
        id: ReqId,
        op: PeerOp,
        tx: &Arc<Sink>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        let t: Arc<dyn Tx> = tx.clone();
        fx.svc.handle(c, id, op, t)
    }

    fn spawned(r: Option<Result<PeerReply, PeerErr>>) -> JobId {
        match r {
            Some(Ok(PeerReply::Spawned { job, .. })) => job,
            other => panic!("not spawned: {other:?}"),
        }
    }

    fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn resp(tx: &Sink, id: ReqId) -> Result<PeerReply, PeerErr> {
        until("a response", || {
            lock(&tx.msgs).iter().find_map(|m| match m {
                PeerMsg::Resp { id: i, res } if *i == id => Some(res.clone()),
                _ => None,
            })
        })
    }

    fn exit_of(fx: &Fx, job: JobId) -> job::ExitInfo {
        fx.svc
            .table
            .wait(Actor::Local, job, WAIT)
            .unwrap()
            .expect("the job ended")
    }

    fn outs(tx: &Sink) -> Vec<(u64, Vec<u8>)> {
        lock(&tx.msgs)
            .iter()
            .filter_map(|m| match m {
                PeerMsg::Out { off, data, .. } => Some((*off, data.0.clone())),
                _ => None,
            })
            .collect()
    }

    fn out_bytes(tx: &Sink) -> usize {
        outs(tx).iter().map(|(_, d)| d.len()).sum()
    }

    fn exited(tx: &Sink) -> Option<wire::ExitInfo> {
        lock(&tx.msgs).iter().find_map(|m| match m {
            PeerMsg::Event(wire::JobEvent::Exited { exit, .. }) => Some(*exit),
            _ => None,
        })
    }

    fn audit_reasons(fx: &Fx) -> Vec<String> {
        fx.svc
            .audit
            .tail(100)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == Kind::Refuse)
            .filter_map(|e| e.reason)
            .collect()
    }

    #[test]
    fn allow_all_runs_with_the_nodes_own_program() {
        let fx = fixture("svc-run", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let job = spawned(call(
            &fx,
            &a,
            1,
            PeerOp::Spawn(argv(&["echo", "hi"], 1)),
            &tx,
        ));
        assert_eq!(exit_of(&fx, job).code, Some(0));
        let v = fx.svc.local_jobs();
        assert_eq!(v.len(), 1);
        assert!(
            v[0].cmd.contains("/echo\""),
            "argv[0] was not resolved: {}",
            v[0].cmd
        );
        assert!(lock(&fx.prompter.asked).is_empty());
    }

    #[test]
    fn a_prompt_allows_once() {
        let fx = fixture("svc-ask-allow", Mode::Ask, Transport::Lan, &[Reply::Allow]);
        let a = editor(A);
        let tx = sink();
        assert!(call(&fx, &a, 2, PeerOp::Spawn(argv(&["true"], 1)), &tx).is_none());
        let job = match resp(&tx, 2) {
            Ok(PeerReply::Spawned { job, .. }) => job,
            other => panic!("{other:?}"),
        };
        assert_eq!(exit_of(&fx, job).code, Some(0));
        let asked = lock(&fx.prompter.asked).clone();
        assert_eq!(
            asked,
            vec![(vec!["true".to_owned()], Duration::from_secs(7))]
        );
    }

    #[test]
    fn allow_and_remember_keeps_the_literal_command() {
        let fx = fixture(
            "svc-ask-remember",
            Mode::Ask,
            Transport::Lan,
            &[Reply::AllowRemember],
        );
        let a = editor(A);
        let tx = sink();
        assert!(call(&fx, &a, 3, PeerOp::Spawn(argv(&["true", "x y"], 1)), &tx).is_none());
        assert!(matches!(resp(&tx, 3), Ok(PeerReply::Spawned { .. })));
        let p = fx.svc.store.load().unwrap().policy;
        let entry = p.caller(&A).expect("an entry for the caller");
        assert_eq!(entry.mode, Some(Mode::AllowList));
        assert_eq!(entry.allow.len(), 1);
        assert!(entry.allow[0].is_literal());
        let again = sink();
        let r = call(&fx, &a, 4, PeerOp::Spawn(argv(&["true", "x y"], 2)), &again);
        assert!(matches!(r, Some(Ok(PeerReply::Spawned { .. }))), "{r:?}");
        assert_eq!(lock(&fx.prompter.asked).len(), 1);
    }

    #[test]
    fn a_rejected_or_unanswered_prompt_is_denied_and_audited() {
        let fx = fixture(
            "svc-ask-reject",
            Mode::Ask,
            Transport::Lan,
            &[Reply::Reject, Reply::Timeout],
        );
        let a = editor(A);
        let tx = sink();
        assert!(call(&fx, &a, 5, PeerOp::Spawn(argv(&["true"], 1)), &tx).is_none());
        assert_eq!(resp(&tx, 5), Err(PeerErr::Denied));
        assert!(call(&fx, &a, 6, PeerOp::Spawn(argv(&["true"], 2)), &tx).is_none());
        assert_eq!(resp(&tx, 6), Err(PeerErr::Denied));
        assert!(fx.svc.local_jobs().is_empty());
        let reasons = audit_reasons(&fx);
        assert!(reasons.iter().any(|r| r == "rejected at the prompt"));
        assert!(
            reasons
                .iter()
                .any(|r| r == "the prompt was not answered in time")
        );
        assert!(lock(&fx.denied).is_empty());
    }

    #[test]
    fn reject_forever_reports_the_key_to_the_node() {
        let fx = fixture(
            "svc-ask-forever",
            Mode::Ask,
            Transport::Lan,
            &[Reply::RejectForever],
        );
        let a = editor(A);
        let tx = sink();
        assert!(call(&fx, &a, 7, PeerOp::Spawn(argv(&["true"], 1)), &tx).is_none());
        assert_eq!(resp(&tx, 7), Err(PeerErr::Denied));
        assert_eq!(*lock(&fx.denied), vec![A]);
    }

    #[test]
    fn three_rejections_refuse_the_caller_without_a_prompt() {
        let fx = fixture(
            "svc-ask-ban",
            Mode::Ask,
            Transport::Lan,
            &[Reply::Reject, Reply::Reject, Reply::Reject, Reply::Allow],
        );
        let a = editor(A);
        let tx = sink();
        for i in 0..3u8 {
            let id = ReqId::from(i) + 10;
            assert!(call(&fx, &a, id, PeerOp::Spawn(argv(&["true"], i)), &tx).is_none());
            assert_eq!(resp(&tx, id), Err(PeerErr::Denied));
        }
        let r = call(&fx, &a, 20, PeerOp::Spawn(argv(&["true"], 9)), &tx);
        assert_eq!(r, Some(Err(PeerErr::Denied)));
        assert_eq!(lock(&fx.prompter.asked).len(), 3);
    }

    #[test]
    fn an_unanswered_prompt_holds_the_caller_off_and_three_ban_it() {
        let start = Instant::now();
        let skew = Arc::new(Mutex::new(Duration::ZERO));
        let s = skew.clone();
        let clock: inventory::Clock = Arc::new(move || start + *lock(&s));
        let fx = fixture_clocked(
            "svc-ask-timeout",
            Mode::Ask,
            Transport::Lan,
            &[Reply::Timeout, Reply::Timeout, Reply::Timeout, Reply::Allow],
            Some(clock),
        );
        let a = editor(A);
        let tx = sink();
        let mut asked = 0;
        for i in 0..3u8 {
            let id = ReqId::from(i) * 2 + 30;
            assert!(call(&fx, &a, id, PeerOp::Spawn(argv(&["true"], i * 2)), &tx).is_none());
            assert_eq!(resp(&tx, id), Err(PeerErr::Denied));
            asked += 1;
            // the slot is free again, yet the caller is held off for a while without a card
            let r = call(
                &fx,
                &a,
                id + 1,
                PeerOp::Spawn(argv(&["true"], i * 2 + 1)),
                &tx,
            );
            assert_eq!(r, Some(Err(PeerErr::Denied)));
            assert_eq!(lock(&fx.prompter.asked).len(), asked);
            *lock(&skew) += TIMEOUT_COOLDOWN + Duration::from_secs(1);
        }
        // three unanswered prompts within the window: refused for the hour, not the minute
        let r = call(&fx, &a, 40, PeerOp::Spawn(argv(&["true"], 40)), &tx);
        assert_eq!(r, Some(Err(PeerErr::Denied)));
        *lock(&skew) += REJECT_BAN;
        assert!(call(&fx, &a, 41, PeerOp::Spawn(argv(&["true"], 41)), &tx).is_none());
        assert!(matches!(resp(&tx, 41), Ok(PeerReply::Spawned { .. })));
        assert!(lock(&fx.svc.asks).pending.is_empty());
    }

    #[test]
    fn viewers_never_execute_but_read_inventory_and_offers() {
        let fx = fixture("svc-viewer", Mode::AllowAll, Transport::Lan, &[]);
        let tx = sink();
        for v in [
            caller(VIEWER, Access::Viewer, Transport::Lan),
            caller(A, Access::Viewer, Transport::Lan),
        ] {
            assert_eq!(
                call(&fx, &v, 1, PeerOp::Spawn(argv(&["true"], 1)), &tx),
                Some(Err(PeerErr::Viewer))
            );
            for op in [
                PeerOp::Jobs { mine: true },
                PeerOp::Attach {
                    job: 1,
                    from: 0,
                    credit: 10,
                    input: false,
                },
                PeerOp::Signal {
                    job: 1,
                    sig: wire::Sig::Kill,
                },
                PeerOp::Wait {
                    job: 1,
                    timeout_ms: 0,
                },
                PeerOp::Input {
                    job: 1,
                    data: Bytes(vec![1]),
                    eof: true,
                },
            ] {
                assert_eq!(call(&fx, &v, 2, op, &tx), Some(Err(PeerErr::Viewer)));
            }
            assert!(matches!(
                call(&fx, &v, 3, PeerOp::Inventory, &tx),
                Some(Ok(PeerReply::Inventory(_)))
            ));
            assert!(matches!(
                call(&fx, &v, 4, PeerOp::SharedList, &tx),
                Some(Ok(PeerReply::SharedList(_)))
            ));
        }
        assert!(fx.svc.local_jobs().is_empty());
        assert!(audit_reasons(&fx).iter().any(|r| r == "viewer"));
    }

    #[test]
    fn unapproved_denied_and_off_roster_callers_are_refused() {
        let fx = fixture("svc-strangers", Mode::AllowAll, Transport::Lan, &[]);
        let tx = sink();
        for k in [DENIED, STRANGER] {
            let c = editor(k);
            assert_eq!(
                call(&fx, &c, 1, PeerOp::Spawn(argv(&["true"], 1)), &tx),
                Some(Err(PeerErr::Denied))
            );
            assert_eq!(
                call(&fx, &c, 2, PeerOp::SharedList, &tx),
                Some(Err(PeerErr::Denied))
            );
            assert_eq!(
                call(&fx, &c, 3, PeerOp::Inventory, &tx),
                Some(Err(PeerErr::Denied))
            );
        }
        drop(fx);
        let fx = fixture("svc-roster", Mode::AllowAll, Transport::Relay, &[]);
        let b = caller(B, Access::Editor, Transport::Relay);
        assert_eq!(
            call(&fx, &b, 1, PeerOp::Spawn(argv(&["true"], 1)), &tx),
            Some(Err(PeerErr::Denied))
        );
        // a session that claims lan on a relay project still answers to the roster
        let b_lan = caller(B, Access::Editor, Transport::Lan);
        assert_eq!(
            call(&fx, &b_lan, 2, PeerOp::Spawn(argv(&["true"], 2)), &tx),
            Some(Err(PeerErr::Denied))
        );
        let a = caller(A, Access::Editor, Transport::Relay);
        let job = spawned(call(&fx, &a, 3, PeerOp::Spawn(argv(&["true"], 3)), &tx));
        exit_of(&fx, job);
    }

    #[test]
    fn mode_off_and_allow_list_refuse_unlisted_commands() {
        let fx = fixture("svc-off", Mode::Off, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        assert_eq!(
            call(&fx, &a, 1, PeerOp::Spawn(argv(&["true"], 1)), &tx),
            Some(Err(PeerErr::Denied))
        );
        fx.svc.store.set_mode(None, Mode::AllowList).unwrap();
        fx.svc.store.allow(A, "true").unwrap();
        let job = spawned(call(&fx, &a, 2, PeerOp::Spawn(argv(&["true"], 2)), &tx));
        exit_of(&fx, job);
        // the prompter is interactive, so an unlisted command asks; it times out
        assert!(call(&fx, &a, 3, PeerOp::Spawn(argv(&["false"], 3)), &tx).is_none());
        assert_eq!(resp(&tx, 3), Err(PeerErr::Denied));
        assert_eq!(
            call(
                &fx,
                &a,
                4,
                PeerOp::Spawn(argv(&["git", "-c", "x=y", "status"], 4)),
                &tx
            ),
            Some(Err(PeerErr::Denied))
        );
    }

    #[test]
    fn revoking_a_caller_kills_its_jobs_and_spares_others() {
        let fx = fixture("svc-revoke", Mode::AllowAll, Transport::Lan, &[]);
        let tx = sink();
        let ja = spawned(call(
            &fx,
            &editor(A),
            1,
            PeerOp::Spawn(argv(&["sleep", "30"], 1)),
            &tx,
        ));
        let jb = spawned(call(
            &fx,
            &editor(B),
            2,
            PeerOp::Spawn(argv(&["sleep", "30"], 2)),
            &tx,
        ));
        fx.svc.revoke_caller(&A);
        assert_eq!(exit_of(&fx, ja).reason, job::ExitReason::CallerRevoked);
        assert!(
            fx.svc
                .table
                .wait(Actor::Local, jb, Duration::from_millis(200))
                .unwrap()
                .is_none()
        );
        fx.svc.local_kill(jb).unwrap();
        assert_eq!(exit_of(&fx, jb).reason, job::ExitReason::Killed);
    }

    #[test]
    fn job_callers_are_the_remote_owners_of_running_jobs_with_no_session_needed() {
        let fx = fixture("svc-owners", Mode::AllowAll, Transport::Lan, &[]);
        let tx = sink();
        assert!(fx.svc.job_callers().is_empty());
        let ja = spawned(call(
            &fx,
            &editor(A),
            1,
            PeerOp::Spawn(argv(&["sleep", "30"], 1)),
            &tx,
        ));
        let (local, _) = fx
            .svc
            .spawn_local(&me(), argv(&["sleep", "30"], 2))
            .unwrap();
        assert_eq!(
            fx.svc.job_callers(),
            vec![A],
            "this machine's own jobs are not a caller's"
        );
        fx.svc.detach_caller(&editor(A));
        assert_eq!(
            fx.svc.job_callers(),
            vec![A],
            "a detached caller still owns its job"
        );
        fx.svc.revoke_caller(&A);
        assert_eq!(exit_of(&fx, ja).reason, job::ExitReason::CallerRevoked);
        assert!(fx.svc.job_callers().is_empty(), "an ended job owns nothing");
        fx.svc.local_kill(local).unwrap();
    }

    #[test]
    fn detaching_a_caller_keeps_its_jobs() {
        let fx = fixture("svc-detach", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let job = spawned(call(
            &fx,
            &a,
            1,
            PeerOp::Spawn(sh("echo up; sleep 30", 1)),
            &tx,
        ));
        let att = sink();
        assert!(
            call(
                &fx,
                &a,
                2,
                PeerOp::Attach {
                    job,
                    from: 0,
                    credit: 1 << 20,
                    input: false
                },
                &att
            )
            .is_none()
        );
        until("output", || (out_bytes(&att) >= 3).then_some(()));
        fx.svc.detach_caller(&a);
        until("the stream to stop", || {
            lock(&fx.svc.attached).is_empty().then_some(())
        });
        let r = call(&fx, &a, 3, PeerOp::Jobs { mine: true }, &tx);
        match r {
            Some(Ok(PeerReply::Jobs(v))) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0].state, wire::JobState::Running);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            call(
                &fx,
                &a,
                4,
                PeerOp::Signal {
                    job,
                    sig: wire::Sig::Kill
                },
                &tx
            ),
            Some(Ok(PeerReply::Done))
        );
        assert_eq!(exit_of(&fx, job).signal, Some(libc::SIGKILL));
    }

    #[test]
    fn attach_streams_within_credit_and_resumes_from_an_offset() {
        let fx = fixture("svc-attach", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let job = spawned(call(
            &fx,
            &a,
            1,
            PeerOp::Spawn(sh("yes abcdefghi | head -c 100000", 1)),
            &tx,
        ));
        assert_eq!(exit_of(&fx, job).out_bytes, 100_000);
        let att = sink();
        assert!(
            call(
                &fx,
                &a,
                2,
                PeerOp::Attach {
                    job,
                    from: 0,
                    credit: 40_000,
                    input: false
                },
                &att
            )
            .is_none()
        );
        assert_eq!(
            resp(&att, 2),
            Ok(PeerReply::Attached {
                job,
                first: 0,
                end: 100_000,
                dropped: 0
            })
        );
        until("the first credit to be spent", || {
            (out_bytes(&att) == 40_000).then_some(())
        });
        thread::sleep(Duration::from_millis(100));
        assert_eq!(out_bytes(&att), 40_000);
        assert!(outs(&att).iter().all(|(_, d)| d.len() <= OUT_MAX));
        assert!(exited(&att).is_none());
        fx.svc.credit(&a, job, 30_000);
        until("the second credit", || {
            (out_bytes(&att) == 70_000).then_some(())
        });
        fx.svc.credit(&a, job, 1 << 20);
        let exit = until("the exit event", || exited(&att));
        assert_eq!(exit.code, Some(0));
        let all: Vec<u8> = outs(&att).into_iter().flat_map(|(_, d)| d).collect();
        assert_eq!(all.len(), 100_000);
        assert!(all.starts_with(b"abcdefghi\nabcdefghi\n"));
        let mut expect = 0;
        for (off, d) in outs(&att) {
            assert_eq!(off, expect);
            expect += d.len() as u64;
        }
        let later = sink();
        assert!(
            call(
                &fx,
                &a,
                3,
                PeerOp::Attach {
                    job,
                    from: 50_000,
                    credit: 1 << 20,
                    input: false
                },
                &later
            )
            .is_none()
        );
        until("the resumed exit", || exited(&later));
        let o = outs(&later);
        assert_eq!(o[0].0, 50_000);
        assert_eq!(o.iter().map(|(_, d)| d.len()).sum::<usize>(), 50_000);
        assert_eq!(
            &o.into_iter().flat_map(|(_, d)| d).collect::<Vec<u8>>(),
            &all[50_000..]
        );
    }

    #[test]
    fn a_small_ring_reports_what_it_dropped() {
        let fx = fixture("svc-dropped", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let mut req = sh("yes 0123456789abcdef | head -c 200000", 1);
        req.limits.ring = Some(64 << 10);
        let job = spawned(call(&fx, &a, 1, PeerOp::Spawn(req), &tx));
        exit_of(&fx, job);
        let att = sink();
        assert!(
            call(
                &fx,
                &a,
                2,
                PeerOp::Attach {
                    job,
                    from: 0,
                    credit: 1 << 20,
                    input: false
                },
                &att
            )
            .is_none()
        );
        match resp(&att, 2) {
            Ok(PeerReply::Attached {
                first,
                end,
                dropped,
                ..
            }) => {
                assert_eq!(end, 200_000);
                assert!(
                    dropped > 0 && first == dropped,
                    "first {first} dropped {dropped}"
                );
            }
            other => panic!("{other:?}"),
        }
        until("the exit event", || exited(&att));
        assert_eq!(outs(&att)[0].0 + out_bytes(&att) as u64, 200_000);
    }

    #[test]
    fn input_wait_and_forget_go_through_the_table() {
        let fx = fixture("svc-input", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let mut req = argv(&["cat"], 1);
        req.stdin = true;
        let job = spawned(call(&fx, &a, 1, PeerOp::Spawn(req), &tx));
        assert!(
            call(
                &fx,
                &a,
                2,
                PeerOp::Wait {
                    job,
                    timeout_ms: 10_000
                },
                &tx
            )
            .is_none()
        );
        let data = Bytes(b"hello\n".to_vec());
        assert_eq!(
            call(
                &fx,
                &a,
                3,
                PeerOp::Input {
                    job,
                    data,
                    eof: true
                },
                &tx
            ),
            Some(Ok(PeerReply::Done))
        );
        match resp(&tx, 2) {
            Ok(PeerReply::Waited(Some(x))) => assert_eq!(x.out_bytes, 6),
            other => panic!("{other:?}"),
        }
        let big = Bytes(vec![0; wire::INPUT_MAX + 1]);
        assert_eq!(
            call(
                &fx,
                &a,
                4,
                PeerOp::Input {
                    job,
                    data: big,
                    eof: false
                },
                &tx
            ),
            Some(Err(PeerErr::Invalid))
        );
        let b = editor(B);
        assert_eq!(
            call(&fx, &b, 5, PeerOp::Forget { job }, &tx),
            Some(Err(PeerErr::NotFound))
        );
        assert_eq!(
            call(&fx, &a, 6, PeerOp::Forget { job }, &tx),
            Some(Ok(PeerReply::Done))
        );
        assert!(fx.svc.local_jobs().is_empty());
    }

    #[test]
    fn a_caller_never_sees_another_callers_jobs() {
        let fx = fixture("svc-jobs", Mode::AllowAll, Transport::Lan, &[]);
        let (a, b) = (editor(A), editor(B));
        let tx = sink();
        let ja = spawned(call(&fx, &a, 1, PeerOp::Spawn(argv(&["true"], 1)), &tx));
        exit_of(&fx, ja);
        for mine in [true, false] {
            assert_eq!(
                call(&fx, &b, 2, PeerOp::Jobs { mine }, &tx),
                Some(Ok(PeerReply::Jobs(Vec::new())))
            );
            match call(&fx, &a, 3, PeerOp::Jobs { mine }, &tx) {
                Some(Ok(PeerReply::Jobs(v))) => {
                    assert_eq!(v.len(), 1);
                    assert_eq!(v[0].caller, A.0);
                    v[0].validate().unwrap();
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(matches!(
            call(
                &fx,
                &b,
                4,
                PeerOp::Attach {
                    job: ja,
                    from: 0,
                    credit: 10,
                    input: false
                },
                &tx
            ),
            Some(Err(PeerErr::NotFound))
        ));
    }

    #[test]
    fn inventory_and_beacon_are_sane() {
        let fx = fixture("svc-inv", Mode::AllowList, Transport::Lan, &[]);
        let inv = fx.svc.inventory();
        inv.beacon.validate().unwrap();
        assert!(inv.beacon.cpus >= 1);
        assert!(inv.beacon.mem_avail <= inv.beacon.mem_total);
        assert_eq!(inv.beacon.exec_mode, "allow-list");
        assert_eq!(inv.beacon.jobs_max, 4);
        assert!(inv.caps.exec && inv.caps.shared);
        let b = fx.svc.beacon(42);
        assert_eq!(b.seq, 42);
        wire::ctl::Out::Beacon(b).text().unwrap();
        fx.svc.store.set_mode(None, Mode::Off).unwrap();
        assert!(!fx.svc.caps().exec);
    }

    // pulls through another node's `handle`, as the peer client will over a session
    struct Remote<'a> {
        svc: &'a Services,
        who: CallerInfo,
    }

    impl PullSource for Remote<'_> {
        fn stat(&self, id: ObjId) -> io::Result<Offer> {
            let tx: Arc<dyn Tx> = sink();
            match self.svc.handle(&self.who, 1, PeerOp::SharedStat { id }, tx) {
                Some(Ok(PeerReply::SharedStat(o))) => Ok(o),
                other => Err(io::Error::other(format!("{other:?}"))),
            }
        }

        fn fetch(
            &self,
            id: ObjId,
            range: Option<(u64, u32)>,
        ) -> io::Result<Box<dyn io::Read + Send>> {
            let tx = sink();
            let t: Arc<dyn Tx> = tx.clone();
            if let Some(r) = self
                .svc
                .handle(&self.who, 2, PeerOp::SharedPull { id, range }, t)
            {
                return Err(io::Error::other(format!("{r:?}")));
            }
            let len = match resp(&tx, 2) {
                Ok(PeerReply::SharedBody {
                    body: crate::proto::Body::Stream { len },
                    ..
                }) => len,
                other => return Err(io::Error::other(format!("{other:?}"))),
            };
            let body = until("the body", || {
                let c = lock(&tx.chunks);
                (len == 0 || c.last().is_some_and(|x| x.3))
                    .then(|| c.iter().flat_map(|x| x.2.clone()).collect::<Vec<u8>>())
            });
            Ok(Box::new(io::Cursor::new(body)))
        }
    }

    #[test]
    fn shared_files_are_served_to_peers_and_pulled_to_every_destination() {
        let publisher = fixture("svc-pub", Mode::Off, Transport::Lan, &[]);
        let puller = fixture("svc-pull", Mode::Off, Transport::Lan, &[]);
        let src = publisher.st.join("notes.txt");
        let data = content(150_000, 5);
        fs::write(&src, &data).unwrap();
        let name = Name::new("notes.txt").unwrap();
        let offer = publisher
            .svc
            .publish(&src, name, Scope::Temp, None)
            .unwrap();
        assert_eq!(publisher.svc.offers(), vec![offer.clone()]);
        let viewer = caller(VIEWER, Access::Viewer, Transport::Lan);
        let tx = sink();
        assert_eq!(
            call(&publisher, &viewer, 1, PeerOp::SharedList, &tx),
            Some(Ok(PeerReply::SharedList(vec![offer.clone()])))
        );
        assert_eq!(
            call(
                &publisher,
                &editor(A),
                2,
                PeerOp::SharedDelete { id: offer.id },
                &tx
            ),
            Some(Err(PeerErr::Denied))
        );
        let remote = Remote {
            svc: &publisher.svc,
            who: viewer,
        };

        let p = puller
            .svc
            .pull(PullDest::Downloads, offer.id, &remote)
            .unwrap();
        assert_eq!(p, puller.st.join("Downloads").join("notes.txt"));
        assert_eq!(fs::read(&p).unwrap(), data);
        let p2 = puller
            .svc
            .pull(PullDest::Downloads, offer.id, &remote)
            .unwrap();
        assert_eq!(p2.file_name().unwrap(), "notes (1).txt");

        let t = puller
            .svc
            .pull(PullDest::Tmp(None), offer.id, &remote)
            .unwrap();
        assert!(t.starts_with(puller.svc.tmp.node_dir()));
        assert_eq!(fs::read(&t).unwrap(), data);
        let named = puller
            .svc
            .pull(PullDest::Tmp(Some("x.bin".into())), offer.id, &remote)
            .unwrap();
        assert_eq!(named.file_name().unwrap(), "x.bin");
        assert!(
            puller
                .svc
                .pull(PullDest::Tmp(Some("../x".into())), offer.id, &remote)
                .is_err()
        );

        let to = puller.st.join("explicit.txt");
        assert_eq!(
            puller
                .svc
                .pull(PullDest::Path(to.clone(), false), offer.id, &remote)
                .unwrap(),
            to
        );
        let e = puller
            .svc
            .pull(PullDest::Path(to.clone(), false), offer.id, &remote)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        puller
            .svc
            .pull(PullDest::Path(to.clone(), true), offer.id, &remote)
            .unwrap();
        let into_dir = puller
            .svc
            .pull(PullDest::Path(puller.st.clone(), false), offer.id, &remote)
            .unwrap();
        assert_eq!(into_dir, puller.st.join("notes.txt"));

        puller.svc.shutdown();
        assert!(
            !t.exists() && !named.exists(),
            "temp pulls outlived the node"
        );
        assert!(
            p.exists() && to.exists(),
            "explicit destinations were cleaned"
        );
        let copy = publisher.svc.offers.temp_dir().join(offer.id.to_hex());
        assert!(copy.exists());
        publisher.svc.shutdown();
        assert!(!copy.exists(), "a temp offer outlived the node");
    }

    fn output(fx: &Fx, job: JobId) -> String {
        let mut r = fx.svc.local_logs(job, 0).unwrap();
        let bytes: Vec<u8> = r
            .read(usize::MAX)
            .frames
            .into_iter()
            .flat_map(|f| f.data)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"#!/bin/sh\necho ran\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_project_program_reached_through_an_allowed_directory_is_refused() {
        let start = Instant::now();
        let skew = Arc::new(Mutex::new(Duration::ZERO));
        let s = skew.clone();
        let clock: inventory::Clock = Arc::new(move || start + *lock(&s));
        let fx = fixture_clocked(
            "svc-traverse",
            Mode::AllowList,
            Transport::Lan,
            &[],
            Some(clock),
        );
        let root = fx.st.join("root");
        executable(&root.join("evil/tool"));
        for pat in ["/bin/* **", "/usr/bin/* **", "tool **", "* **"] {
            fx.svc.store.allow(A, pat).unwrap();
        }
        let a = editor(A);
        let tx = sink();
        let climb = format!("/bin/../..{}/evil/tool", root.display());
        assert_eq!(
            call(&fx, &a, 1, PeerOp::Spawn(argv(&[&climb], 1)), &tx),
            Some(Err(PeerErr::Invalid))
        );
        // spelled plainly, no bare or absolute pattern reaches inside the project; it asks and times out
        let canon = root.join("evil/tool").display().to_string();
        for (i, a0) in ["./evil/tool", "evil/tool", canon.as_str()]
            .into_iter()
            .enumerate()
        {
            let id = 10 + i as ReqId;
            assert!(
                call(&fx, &a, id, PeerOp::Spawn(argv(&[a0], 2 + i as u8)), &tx).is_none(),
                "{a0}"
            );
            assert_eq!(resp(&tx, id), Err(PeerErr::Denied), "{a0}");
            // past the cooldown an unanswered prompt leaves, so the next spelling is asked too
            *lock(&skew) += TIMEOUT_COOLDOWN;
        }
        assert!(fx.svc.local_jobs().is_empty());
        fx.svc.store.allow(A, "./evil/tool").unwrap();
        let job = spawned(call(
            &fx,
            &a,
            20,
            PeerOp::Spawn(argv(&["evil/tool"], 9)),
            &tx,
        ));
        assert_eq!(exit_of(&fx, job).code, Some(0));
        let v = fx.svc.local_jobs();
        assert!(v[0].cmd.contains(&canon), "{}", v[0].cmd);
        assert!(audit_reasons(&fx).iter().any(|r| r.contains("'..'")));
    }

    #[test]
    fn a_program_that_does_not_resolve_is_refused_not_looked_up_again() {
        let fx = fixture("svc-unresolved", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let r = call(
            &fx,
            &a,
            1,
            PeerOp::Spawn(argv(&["proj-no-such-program-x"], 1)),
            &tx,
        );
        assert_eq!(r, Some(Err(PeerErr::Invalid)));
        assert!(fx.svc.local_jobs().is_empty());
        assert!(audit_reasons(&fx).iter().any(|r| r.contains("not found")));
    }

    #[test]
    fn refusals_cannot_rotate_the_audit_history_away() {
        let fx = fixture("svc-flood", Mode::AllowAll, Transport::Lan, &[]);
        let tx = sink();
        let job = spawned(call(
            &fx,
            &editor(A),
            1,
            PeerOp::Spawn(argv(&["true"], 1)),
            &tx,
        ));
        exit_of(&fx, job);
        let v = caller(VIEWER, Access::Viewer, Transport::Lan);
        let big = "x".repeat(wire::ARGV_BYTES_MAX - 8);
        for i in 0..150u8 {
            let req = argv(&["true", &big], i);
            assert_eq!(
                call(&fx, &v, 2, PeerOp::Spawn(req), &tx),
                Some(Err(PeerErr::Viewer))
            );
        }
        let log = fx.svc.audit.tail(10_000).unwrap();
        assert!(
            log.iter().any(|e| e.kind == Kind::Spawn),
            "the earlier spawn was rotated away"
        );
        let refused = log.iter().filter(|e| e.kind == Kind::Refuse).count();
        assert_eq!(refused, REFUSALS_PER_MIN as usize + 1);
        assert!(
            log.iter()
                .filter(|e| e.kind == Kind::Refuse)
                .all(|e| e.digest.is_some())
        );
        let size = fs::metadata(fx.svc.audit.path()).unwrap().len();
        assert!(size < 256 << 10, "the log grew to {size} bytes");
    }

    #[test]
    fn a_job_that_runs_git_gets_the_nodes_hardened_git_config() {
        let fx = fixture("svc-git", Mode::AllowAll, Transport::Lan, &[]);
        let root = fx.st.join("root");
        let a = editor(A);
        let tx = sink();
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        // an embedded repository whose config runs a command on `git status`
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        git(&sub, &["init", "-q"]);
        let marker = fx.st.join("fsmonitor-ran");
        git(
            &sub,
            &[
                "config",
                "core.fsmonitor",
                &format!("touch {}; false", marker.display()),
            ],
        );
        let bare = root.join("bare");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        let mut req = argv(&["git", "status", "--porcelain"], 1);
        req.cwd = wire::Cwd::Project(RelPath::new("sub").unwrap());
        let job = spawned(call(&fx, &a, 1, PeerOp::Spawn(req), &tx));
        exit_of(&fx, job);
        assert!(!marker.exists(), "the repository's fsmonitor command ran");
        let mut req = argv(&["git", "rev-parse", "--git-dir"], 2);
        req.cwd = wire::Cwd::Project(RelPath::new("bare").unwrap());
        let job = spawned(call(&fx, &a, 2, PeerOp::Spawn(req), &tx));
        assert_ne!(
            exit_of(&fx, job).code,
            Some(0),
            "an implicit bare repository was used: {}",
            output(&fx, job)
        );
        let job = spawned(call(
            &fx,
            &a,
            3,
            PeerOp::Spawn(sh("env; git --version >/dev/null", 3)),
            &tx,
        ));
        exit_of(&fx, job);
        let out = output(&fx, job);
        let count = crate::git::SHARED_CONFIG.len() + crate::git::JOB_CONFIG.len();
        assert!(
            out.contains(&format!("GIT_CONFIG_COUNT={count}\n")),
            "{out}"
        );
        assert!(
            out.contains(&format!("GIT_CEILING_DIRECTORIES={}\n", fx.st.display())),
            "{out}"
        );
        let plain = spawned(call(&fx, &a, 4, PeerOp::Spawn(argv(&["env"], 4)), &tx));
        exit_of(&fx, plain);
        let out = output(&fx, plain);
        assert!(!out.contains("GIT_CONFIG_COUNT"), "{out}");
        assert!(out.contains("LESSSECURE=1"), "{out}");
        let mut via = argv(&["env", "git", "config", "--get", "core.hooksPath"], 5);
        via.cwd = wire::Cwd::Project(RelPath::new("sub").unwrap());
        let job = spawned(call(&fx, &a, 5, PeerOp::Spawn(via), &tx));
        exit_of(&fx, job);
        assert_eq!(output(&fx, job).trim(), "/dev/null");
        // the same command run by hand shows what the job was spared
        git(&sub, &["status", "--porcelain"]);
        assert!(
            marker.exists(),
            "the exploit did not reproduce without the hardening"
        );
    }

    #[test]
    fn shutdown_ends_jobs_and_refuses_new_work() {
        let fx = fixture("svc-shutdown", Mode::AllowAll, Transport::Lan, &[]);
        let a = editor(A);
        let tx = sink();
        let job = spawned(call(
            &fx,
            &a,
            1,
            PeerOp::Spawn(argv(&["sleep", "30"], 1)),
            &tx,
        ));
        let att = sink();
        assert!(
            call(
                &fx,
                &a,
                2,
                PeerOp::Attach {
                    job,
                    from: 0,
                    credit: 1 << 20,
                    input: false
                },
                &att
            )
            .is_none()
        );
        let tmp = fx.svc.tmp_path(Some("a")).unwrap();
        fs::write(&tmp, b"x").unwrap();
        fx.svc.shutdown();
        assert_eq!(exit_of(&fx, job).reason, job::ExitReason::NodeQuit);
        assert!(!tmp.exists());
        assert_eq!(
            call(&fx, &a, 3, PeerOp::Spawn(argv(&["true"], 2)), &tx),
            Some(Err(PeerErr::Denied))
        );
        let src = fx.st.join("f");
        fs::write(&src, b"f").unwrap();
        assert!(matches!(
            fx.svc
                .publish(&src, Name::new("f").unwrap(), Scope::Temp, None),
            Err(Error::Closed)
        ));
        assert!(matches!(
            fx.svc.spawn_local(&me(), argv(&["true"], 3)),
            Err(ex::Error::Denied(_))
        ));
    }

    fn me() -> Name {
        Name::new("this-machine").unwrap()
    }

    fn spawn_events(fx: &Fx) -> Vec<Event> {
        fx.svc
            .audit
            .tail(100)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == Kind::Spawn)
            .collect()
    }

    #[test]
    fn the_machines_own_user_runs_without_a_prompt_and_the_spawn_is_audited() {
        let fx = fixture("svc-local-run", Mode::Ask, Transport::Lan, &[]);
        let (job, _) = fx.svc.spawn_local(&me(), argv(&["echo", "hi"], 1)).unwrap();
        assert_eq!(exit_of(&fx, job).code, Some(0));
        assert_eq!(output(&fx, job), "hi\n");
        assert!(
            lock(&fx.prompter.asked).is_empty(),
            "the one asking is the one who would answer"
        );
        let spawns = spawn_events(&fx);
        assert_eq!(spawns.len(), 1);
        assert_eq!(spawns[0].decision.as_deref(), Some("local"));
        assert_eq!(spawns[0].name, "this-machine");
        assert_eq!(spawns[0].key, crate::crypto::trust::hex(&OWNER.0));
        assert!(
            spawns[0]
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("mode ask")),
            "the policy's own verdict is kept: {:?}",
            spawns[0].reason
        );
        let seen = fx.svc.local_jobs();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].caller.key, OWNER.0);
    }

    #[test]
    fn an_unlisted_command_runs_for_the_local_user_in_allow_list_mode() {
        let fx = fixture("svc-local-list", Mode::AllowList, Transport::Lan, &[]);
        let (job, _) = fx.svc.spawn_local(&me(), argv(&["true"], 1)).unwrap();
        assert_eq!(exit_of(&fx, job).code, Some(0));
        assert!(lock(&fx.prompter.asked).is_empty());
        assert!(audit_reasons(&fx).is_empty());
    }

    #[test]
    fn the_policy_still_refuses_the_local_user_and_every_refusal_is_audited() {
        let fx = fixture("svc-local-deny", Mode::Off, Transport::Lan, &[]);
        let denied = |what: &str, r: Result<(JobId, wire::JobState), ex::Error>| match r {
            Err(ex::Error::Denied(why)) => why,
            other => panic!("{what} was not denied: {other:?}"),
        };
        let why = denied("mode off", fx.svc.spawn_local(&me(), argv(&["true"], 1)));
        assert!(why.contains("mode off"), "{why}");

        fx.svc.store.set_mode(None, Mode::AllowAll).unwrap();
        let why = denied(
            "git -c",
            fx.svc
                .spawn_local(&me(), argv(&["git", "-c", "x=y", "status"], 2)),
        );
        assert!(
            why.contains("deny rule"),
            "a built-in deny rule applies: {why}"
        );

        fx.svc.store.deny(OWNER, "echo x").unwrap();
        let why = denied(
            "a deny entry",
            fx.svc.spawn_local(&me(), argv(&["echo", "x"], 3)),
        );
        assert!(
            why.contains("deny pattern"),
            "a deny entry for this machine's own key applies: {why}"
        );

        let mut abs = argv(&["true"], 4);
        abs.cwd = wire::Cwd::Abs("/".into());
        let why = denied("an absolute cwd", fx.svc.spawn_local(&me(), abs));
        assert!(
            why.contains("cwd_any"),
            "the working directory stays confined to the project: {why}"
        );

        assert!(fx.svc.local_jobs().is_empty(), "nothing ran");
        let reasons = audit_reasons(&fx);
        assert_eq!(reasons.len(), 4, "{reasons:?}");
        let refused: Vec<Event> = fx
            .svc
            .audit
            .tail(100)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == Kind::Refuse)
            .collect();
        assert!(
            refused
                .iter()
                .all(|e| e.name == "this-machine" && e.decision.as_deref() == Some("deny"))
        );
    }

    #[test]
    fn a_program_that_does_not_resolve_is_refused_for_the_local_user_too() {
        let fx = fixture("svc-local-missing", Mode::AllowAll, Transport::Lan, &[]);
        let r = fx
            .svc
            .spawn_local(&me(), argv(&["no-such-program-here"], 1));
        assert!(matches!(r, Err(ex::Error::Invalid(_))), "{r:?}");
        assert_eq!(audit_reasons(&fx).len(), 1);
    }

    #[test]
    fn the_jobs_limits_count_the_local_user_as_a_caller() {
        let fx = fixture("svc-local-limit", Mode::AllowAll, Transport::Lan, &[]);
        fx.svc
            .store
            .edit(|p| {
                p.limits.jobs_per_caller = 1;
                Ok(())
            })
            .unwrap();
        let (job, _) = fx
            .svc
            .spawn_local(&me(), argv(&["sleep", "30"], 1))
            .unwrap();
        let r = fx.svc.spawn_local(&me(), argv(&["sleep", "30"], 2));
        assert!(matches!(r, Err(ex::Error::Denied(_))), "{r:?}");
        fx.svc.local_kill(job).unwrap();
        assert_eq!(exit_of(&fx, job).reason, job::ExitReason::Killed);
    }

    #[test]
    fn the_environment_of_a_local_job_is_scrubbed_like_a_remote_one() {
        let fx = fixture("svc-local-env", Mode::AllowAll, Transport::Lan, &[]);
        let mut req = sh("echo ${SECRET_TOKEN-unset}", 1);
        req.env = vec![(Name::new("SECRET_TOKEN").unwrap(), "hunter2".into())];
        let (job, _) = fx.svc.spawn_local(&me(), req).unwrap();
        exit_of(&fx, job);
        assert_eq!(output(&fx, job), "unset\n");
        let spawns = spawn_events(&fx);
        assert_eq!(spawns[0].env_dropped, ["SECRET_TOKEN"]);
    }

    #[test]
    fn the_local_user_steers_its_own_jobs_and_forgets_them_once_they_end() {
        let fx = fixture("svc-local-steer", Mode::AllowAll, Transport::Lan, &[]);
        let mut req = argv(&["cat"], 1);
        req.stdin = true;
        let (job, _) = fx.svc.spawn_local(&me(), req).unwrap();
        fx.svc.local_input(job, b"one\n", false).unwrap();
        until("echoed input", || {
            (output(&fx, job) == "one\n").then_some(())
        });
        assert!(
            matches!(fx.svc.local_forget(job), Err(ex::Error::Busy)),
            "a running job stays"
        );
        fx.svc.local_input(job, &[], true).unwrap();
        assert_eq!(exit_of(&fx, job).code, Some(0));

        let (sleeper, _) = fx
            .svc
            .spawn_local(&me(), argv(&["sleep", "30"], 2))
            .unwrap();
        until("the group to exist", || {
            fx.svc.local_signal(sleeper, wire::Sig::Usr1).ok()
        });
        until("the job to end by the signal", || {
            fx.svc
                .table
                .wait(Actor::Local, sleeper, Duration::from_millis(20))
                .unwrap()
        });
        assert!(matches!(
            fx.svc.local_signal(sleeper, wire::Sig::Term),
            Err(ex::Error::Invalid(_))
        ));
        fx.svc.local_forget(job).unwrap();
        fx.svc.local_forget(sleeper).unwrap();
        assert!(matches!(fx.svc.local_forget(job), Err(ex::Error::NotFound)));
        assert!(fx.svc.local_jobs().is_empty());
    }

    #[test]
    fn a_local_pull_reads_the_nodes_own_store_into_every_destination() {
        let fx = fixture("svc-local-pull", Mode::Off, Transport::Lan, &[]);
        let src = fx.st.join("notes.txt");
        let data = content(150_000, 9);
        fs::write(&src, &data).unwrap();
        let offer = fx
            .svc
            .publish(&src, Name::new("notes.txt").unwrap(), Scope::Temp, None)
            .unwrap();
        let t = fx.svc.pull_local(PullDest::Tmp(None), offer.id).unwrap();
        assert!(t.starts_with(fx.svc.tmp.node_dir()));
        assert_eq!(fs::read(&t).unwrap(), data);
        let to = fx.st.join("copy.txt");
        assert_eq!(
            fx.svc
                .pull_local(PullDest::Path(to.clone(), false), offer.id)
                .unwrap(),
            to
        );
        assert_eq!(fs::read(&to).unwrap(), data);
        let e = fx
            .svc
            .pull_local(PullDest::Path(to.clone(), false), offer.id)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        let d = fx.svc.pull_local(PullDest::Downloads, offer.id).unwrap();
        assert_eq!(d, fx.st.join("Downloads").join("notes.txt"));
        assert_eq!(fs::read(&d).unwrap(), data);

        fx.svc.unpublish(offer.id);
        let e = fx
            .svc
            .pull_local(PullDest::Tmp(None), offer.id)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
