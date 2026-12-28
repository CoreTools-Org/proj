// the node's jobs: spawn, attach, input, signals, limits, revocation and the shutdown that ends them all
use super::{
    Error,
    audit::{self, Audit, Event, ExitLog, Kind, Side},
    env::{self, EnvPolicy},
    now_ms,
    record::{self, Owner, Records},
    ring::{Chunk, FRAME_MAX, POOL_MAX, Pool, RING_DEFAULT, RING_MAX, Ring, Stream},
    spawn::{self, Caps, Cmd, Cwd, Io, Launch, Place, SpawnReq},
};
use crate::sys::{
    lock,
    proc::{self, Group, Hit, Procs, Tree, exit_signal},
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
    process::{Child, ExitStatus},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub type JobId = u64;
pub type KeyId = [u8; 32];

pub const TABLE_MAX: usize = 64;
pub const INPUT_MAX: usize = 1 << 20;
pub const RETAIN: Duration = Duration::from_secs(3600);
pub const NONCE_TTL: Duration = Duration::from_secs(600);
const RATE_WINDOW: Duration = Duration::from_secs(60);
// how long the readers get to notice a stop
const READER_STOP: Duration = Duration::from_millis(300);
const READER_GRACE: Duration = Duration::from_secs(1);
const INPUT_CHUNK: usize = 64 * 1024;
const SUP_IDLE: Duration = Duration::from_secs(60);
// how often the processes below each running job are looked for
const TRACK_EVERY: Duration = Duration::from_secs(1);
// how often each running job's record is marked with the node still alive
const TOUCH_EVERY: Duration = Duration::from_secs(5);
// a job being ended is swept for descendants at once and again this much later, which catches what
// forked while the first sweep signalled
const SWEEP_AGAIN: Duration = Duration::from_millis(200);
const SWEEPS: u8 = 2;
// the longest wall-clock limit a job can have
pub const WALL_MAX: Duration = Duration::from_secs(30 * 24 * 3600);
// the terminal's end-of-file character
const VEOF: u8 = 0x04;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub key: KeyId,
    pub name: String,
}

// who is asking: the node's own front ends may touch any job, a remote caller only its own
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    Local,
    Caller(KeyId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sig {
    Int,
    Term,
    Kill,
    Hup,
    Quit,
    Usr1,
    Usr2,
}

impl Sig {
    pub fn name(self) -> &'static str {
        match self {
            Self::Int => "INT",
            Self::Term => "TERM",
            Self::Kill => "KILL",
            Self::Hup => "HUP",
            Self::Quit => "QUIT",
            Self::Usr1 => "USR1",
            Self::Usr2 => "USR2",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    Normal,
    Killed,
    Wall,
    Cpu,
    Mem,
    NodeQuit,
    SpawnFailed,
    CallerRevoked,
}

impl ExitReason {
    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Killed => "killed",
            Self::Wall => "wall",
            Self::Cpu => "cpu",
            Self::Mem => "mem",
            Self::NodeQuit => "node-quit",
            Self::SpawnFailed => "spawn-failed",
            Self::CallerRevoked => "caller-revoked",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: ExitReason,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub out_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Pending,
    Running,
    Exited(ExitInfo),
}

impl JobState {
    pub fn finished(&self) -> bool {
        matches!(self, Self::Exited(_))
    }
}

// the numbers the policy supplies; a request may lower them, never raise them
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub jobs: usize,
    pub jobs_per_caller: usize,
    pub spawns_per_min: usize,
    pub wall: Option<Duration>,
    // the default ring size; a request may ask for up to RING_MAX
    pub ring: u64,
    pub cpu: Option<Duration>,
    pub mem: Option<u64>,
    // time between INT, TERM and KILL when the engine ends a job
    pub kill_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            jobs: 4,
            jobs_per_caller: 2,
            spawns_per_min: 10,
            wall: Some(Duration::from_secs(12 * 3600)),
            ring: RING_DEFAULT,
            cpu: None,
            mem: None,
            kill_grace: Duration::from_secs(2),
        }
    }
}

// what the policy decided for one spawn, and why, for the audit log
#[derive(Clone, Debug, Default)]
pub struct Grant {
    pub env: EnvPolicy,
    // variables the node itself sets for this job, never the caller
    pub vars: Vec<(String, String)>,
    pub cwd_any: bool,
    pub decision: String,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct TableCfg {
    pub root: PathBuf,
    pub home: Option<PathBuf>,
    pub limits: Limits,
    pub audit: Option<Arc<Audit>>,
    pub retain: Duration,
    pub pool: u64,
}

impl TableCfg {
    pub fn new(root: PathBuf, limits: Limits, audit: Option<Arc<Audit>>) -> Self {
        Self {
            root,
            home: crate::config::home().ok(),
            limits,
            audit,
            retain: RETAIN,
            pool: POOL_MAX,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobEvent {
    Started { job: JobId, pid: u32 },
    Exited { job: JobId, exit: ExitInfo },
    AuditFailed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spawned {
    pub job: JobId,
    pub state: JobState,
    // a retry with a nonce already seen
    pub existing: bool,
    pub env_dropped: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobView {
    pub job: JobId,
    pub caller: Caller,
    pub label: Option<String>,
    pub cmd: String,
    pub cwd: String,
    pub pid: Option<u32>,
    pub pty: bool,
    pub state: JobState,
    pub started_ms: u64,
    pub out_end: u64,
}

// a reader positioned in one job's output
pub struct Reader {
    pub job: JobId,
    ring: Arc<Ring>,
    off: u64,
    // the ring as it stood when attached
    pub first: u64,
    pub end: u64,
    pub dropped: u64,
    // bytes between the requested offset and the first one still held
    pub skipped: u64,
}

impl Reader {
    pub fn offset(&self) -> u64 {
        self.off
    }

    pub fn read(&mut self, max: usize) -> Chunk {
        let c = self.ring.read_from(self.off, max);
        self.off = c.next();
        c
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        self.ring.wait_past(self.off, timeout)
    }

    pub fn notify(&self, tx: Sender<()>) {
        self.ring.notify(tx)
    }

    pub fn closed(&self) -> bool {
        self.ring.closed()
    }
}

#[derive(Default)]
struct InState {
    buf: VecDeque<u8>,
    eof: bool,
    closed: bool,
}

struct Input {
    st: Mutex<InState>,
    cv: Condvar,
}

impl Input {
    fn close(&self) {
        lock(&self.st).closed = true;
        self.cv.notify_all();
    }
}

#[derive(Clone, Copy)]
struct Kill {
    reason: ExitReason,
    stage: u8,
    next: Instant,
    sweeps: u8,
    sweep_at: Instant,
}

struct Entry {
    caller: Caller,
    label: Option<String>,
    argv: Vec<String>,
    shell: Option<String>,
    cmd: String,
    cwd: String,
    ring: Arc<Ring>,
    state: JobState,
    pid: Option<u32>,
    group: Option<Group>,
    input: Option<Arc<Input>>,
    master: Option<Arc<File>>,
    tree: Option<Arc<Tree>>,
    started_ms: u64,
    deadline: Option<Instant>,
    kill: Option<Kill>,
    user_signalled: bool,
    finished: Option<Instant>,
    signals: Vec<String>,
    bytes_in: u64,
    // the exit is being logged; the state changes once it is
    finishing: bool,
}

impl Entry {
    fn live(&self) -> bool {
        !self.state.finished()
    }
}

#[derive(Default)]
struct Inner {
    jobs: HashMap<JobId, Entry>,
    nonces: HashMap<(KeyId, [u8; 16]), (JobId, Instant)>,
    spawns: HashMap<KeyId, VecDeque<Instant>>,
    // keys whose jobs were ended by a revocation; a spawn for one needs the caller admitted again
    revoked: HashSet<KeyId>,
    subs: Vec<Sender<JobEvent>>,
    closed: bool,
    stop: bool,
}

struct Shared {
    inner: Mutex<Inner>,
    cv: Condvar,
    pool: Arc<Pool>,
    limits: Mutex<Limits>,
    root: PathBuf,
    home: Option<PathBuf>,
    audit: Option<Arc<Audit>>,
    // kept with the audit log, so a node that dies leaves what it ran on record
    records: Option<Records>,
    retain: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub running: usize,
    pub caller_running: usize,
    pub caller_recent: usize,
}

pub struct Table {
    sh: Arc<Shared>,
    sup: Mutex<Option<JoinHandle<()>>>,
    spawner: Spawner,
}

type Order = (spawn::Launch, Sender<io::Result<spawn::Launched>>);

// every job is forked from this one thread, which lives as long as the table: on linux a job's
// parent-death signal follows the thread that forked it, and terminals are opened here too
struct Spawner {
    tx: Mutex<Option<Sender<Order>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Spawner {
    fn new() -> io::Result<Self> {
        let (tx, rx) = bounded::<Order>(TABLE_MAX);
        let thread = thread::Builder::new()
            .name("proj-exec-spawn".into())
            .spawn(move || {
                for (l, reply) in rx {
                    let _ = reply.send(spawn::launch(l));
                }
            })?;
        Ok(Self {
            tx: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
        })
    }

    fn launch(&self, l: spawn::Launch) -> io::Result<spawn::Launched> {
        let gone = || io::Error::other("the job spawner has stopped");
        let tx = lock(&self.tx).clone().ok_or_else(gone)?;
        let (reply, rx) = bounded(1);
        tx.send((l, reply)).map_err(|_| gone())?;
        rx.recv().map_err(|_| gone())?
    }

    fn stop(&self) {
        lock(&self.tx).take();
        if let Some(t) = lock(&self.thread).take() {
            let _ = t.join();
        }
    }
}

fn fresh_id(taken: &HashMap<JobId, Entry>) -> io::Result<JobId> {
    loop {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
        let id = u64::from_le_bytes(b);
        if id != 0 && !taken.contains_key(&id) {
            return Ok(id);
        }
    }
}

fn min_opt<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn allowed(actor: Actor, e: &Entry) -> bool {
    match actor {
        Actor::Local => true,
        Actor::Caller(k) => e.caller.key == k,
    }
}

fn proc_sig(s: Sig) -> proc::Sig {
    match s {
        Sig::Int => proc::Sig::Int,
        Sig::Term => proc::Sig::Term,
        Sig::Kill => proc::Sig::Kill,
        Sig::Hup => proc::Sig::Hup,
        Sig::Quit => proc::Sig::Quit,
        Sig::Usr1 => proc::Sig::Usr1,
        Sig::Usr2 => proc::Sig::Usr2,
    }
}

// windows has ctrl-break and termination only
fn send(g: &Group, s: Sig) -> io::Result<()> {
    #[cfg(unix)]
    {
        g.signal(proc_sig(s))
    }
    #[cfg(windows)]
    {
        match s {
            Sig::Int => g.signal(proc::Sig::Int),
            Sig::Term | Sig::Kill => g.kill(),
            Sig::Hup | Sig::Quit | Sig::Usr1 | Sig::Usr2 => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("SIG{} is not available on windows", s.name()),
            )),
        }
    }
}

const STAGES: [Sig; 3] = [Sig::Int, Sig::Term, Sig::Kill];

fn spawn_code(e: &io::Error) -> i32 {
    match e.kind() {
        io::ErrorKind::NotFound => 127,
        io::ErrorKind::PermissionDenied => 126,
        _ => 1,
    }
}

impl Inner {
    fn emit(&mut self, ev: JobEvent) {
        self.subs
            .retain(|s| !matches!(s.try_send(ev.clone()), Err(TrySendError::Disconnected(_))));
    }

    fn evict_oldest_finished(&mut self) -> bool {
        let oldest = self
            .jobs
            .iter()
            .filter_map(|(id, e)| e.finished.map(|t| (t, *id)))
            .min();
        let Some((_, id)) = oldest else { return false };
        self.remove(id);
        true
    }

    // the job's nonce outlives it, so a late retry is told the job is gone rather than run twice
    fn remove(&mut self, id: JobId) {
        self.jobs.remove(&id);
    }

    fn expire(&mut self, now: Instant, retain: Duration) {
        let old: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, e)| e.finished.is_some_and(|t| now.duration_since(t) >= retain))
            .map(|(id, _)| *id)
            .collect();
        for id in old {
            self.remove(id);
        }
        self.nonces
            .retain(|_, (_, t)| now.duration_since(*t) < NONCE_TTL);
        for q in self.spawns.values_mut() {
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) >= RATE_WINDOW)
            {
                q.pop_front();
            }
        }
        self.spawns.retain(|_, q| !q.is_empty());
    }

    // starts or takes over the INT, TERM, KILL sequence; a node quit takes over any other reason
    fn begin_kill(&mut self, id: JobId, reason: ExitReason, grace: Duration, now: Instant) {
        let Some(e) = self.jobs.get_mut(&id) else {
            return;
        };
        if !e.live() {
            return;
        }
        match &mut e.kill {
            Some(k) => {
                if reason == ExitReason::NodeQuit {
                    k.reason = reason;
                }
            }
            None => {
                // what the job started since the last look is found while its parents still lead back
                // to the job, before the signal can end them; the supervisor sweeps once more later
                let swept = e.tree.as_ref().map(|t| t.signal(proc_sig(STAGES[0])));
                if let Some(g) = &e.group {
                    let _ = send(g, STAGES[0]);
                }
                // a job still being started gets the signal once it has a group
                e.kill = Some(Kill {
                    reason,
                    stage: 0,
                    next: now + grace,
                    sweeps: u8::from(swept.is_some()),
                    sweep_at: if swept.is_some() {
                        now + SWEEP_AGAIN
                    } else {
                        now
                    },
                });
            }
        }
    }

    // advances due escalations and starts wall kills; returns the next instant anything is due
    fn tick(&mut self, now: Instant, grace: Duration, retain: Duration) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let walls: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, e)| e.live() && e.kill.is_none() && e.deadline.is_some_and(|d| d <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in walls {
            self.begin_kill(id, ExitReason::Wall, grace, now);
        }
        for e in self.jobs.values_mut() {
            if !e.live() {
                if let Some(f) = e.finished {
                    next = min_opt(next, Some(f + retain));
                }
                continue;
            }
            if let Some(k) = &mut e.kill {
                if k.next <= now {
                    let stage = (k.stage as usize + 1).min(STAGES.len() - 1);
                    // the tree first: it stops what it finds before anything is killed
                    if STAGES[stage] == Sig::Kill
                        && let Some(t) = &e.tree
                    {
                        t.kill();
                        (k.sweeps, k.sweep_at) = (SWEEPS - 1, now + SWEEP_AGAIN);
                    }
                    if let Some(g) = &e.group {
                        let _ = send(g, STAGES[stage]);
                    }
                    k.stage = stage as u8;
                    k.next = now + grace;
                }
                next = min_opt(next, Some(k.next));
            } else if let Some(d) = e.deadline {
                next = min_opt(next, Some(d));
            }
        }
        for (_, t) in self.nonces.values() {
            next = min_opt(next, Some(*t + NONCE_TTL));
        }
        next
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn limits(&self) -> Limits {
        *lock(&self.limits)
    }

    fn log(&self, ev: Event) {
        let Some(a) = &self.audit else { return };
        if let Err(e) = a.append(&ev) {
            self.lock()
                .emit(JobEvent::AuditFailed(format!("exec audit log: {e}")));
        }
    }

    fn event(&self, kind: Kind, id: JobId, e: &Entry) -> Event {
        let mut ev = Event::new(kind, Side::Target, &e.caller.key, &e.caller.name);
        ev.job = Some(audit::job_id(id));
        ev.started_ms = Some(e.started_ms);
        ev.argv = e.argv.clone();
        ev.shell = e.shell.clone();
        ev.cwd = Some(e.cwd.clone());
        ev
    }

    // the exit is logged outside the table lock, and the job shows as exited only once it is in the log
    fn finish(&self, id: JobId, status: io::Result<ExitStatus>, hit: Option<Hit>) {
        let (exit, ev) = {
            let mut g = self.lock();
            let Some(e) = g.jobs.get_mut(&id) else { return };
            if e.state.finished() || e.finishing {
                return;
            }
            e.finishing = true;
            let (code, signal) = match &status {
                Ok(s) => (s.code(), exit_signal(s)),
                Err(_) => (None, None),
            };
            let by_signal = signal.is_some() || cfg!(windows);
            let reason = match (e.kill, hit) {
                (Some(k), _) => k.reason,
                (None, _) if e.user_signalled && by_signal => ExitReason::Killed,
                (None, Some(Hit::Cpu)) => ExitReason::Cpu,
                (None, Some(Hit::Mem)) => ExitReason::Mem,
                (None, Some(Hit::Killed)) => ExitReason::Killed,
                (None, None) => ExitReason::Normal,
            };
            let exit = ExitInfo {
                code,
                signal,
                reason,
                started_ms: e.started_ms,
                ended_ms: now_ms(),
                out_bytes: e.ring.bounds().1,
            };
            let mut ev = self.event(Kind::Exit, id, e);
            ev.exit = Some(ExitLog {
                code,
                signal,
                reason: reason.name().to_owned(),
                ended_ms: exit.ended_ms,
            });
            ev.signals = e.signals.clone();
            ev.bytes_in = e.bytes_in;
            ev.bytes_out = exit.out_bytes;
            (exit, ev)
        };
        let logged = self.audit.as_ref().map(|a| a.append(&ev));
        let unrecorded = self.records.as_ref().map(|r| r.remove(id));
        {
            let mut g = self.lock();
            if let Some(e) = g.jobs.get_mut(&id) {
                e.state = JobState::Exited(exit);
                e.finished = Some(Instant::now());
                e.group = None;
                e.tree = None;
                e.kill = None;
                if let Some(i) = e.input.take() {
                    i.close();
                }
                e.master = None;
                e.ring.close();
            }
            g.emit(JobEvent::Exited { job: id, exit });
            if let Some(Err(err)) = logged {
                g.emit(JobEvent::AuditFailed(format!("exec audit log: {err}")));
            }
            if let Some(Err(err)) = unrecorded {
                g.emit(JobEvent::AuditFailed(format!("exec job record: {err}")));
            }
        }
        self.cv.notify_all();
    }
}

// tells a job's output pumps to stop once the job is over; on unix a byte in the pipe wakes a pump that
// is waiting for output, so an idle pump sleeps until either arrives
struct Stop {
    flag: AtomicBool,
    #[cfg(unix)]
    wake: (io::PipeReader, io::PipeWriter),
}

impl Stop {
    fn new() -> io::Result<Self> {
        Ok(Self {
            flag: AtomicBool::new(false),
            #[cfg(unix)]
            wake: io::pipe()?,
        })
    }

    fn set(&self) {
        self.flag.store(true, Ordering::Release);
        #[cfg(unix)]
        let _ = (&self.wake.1).write(&[1]);
    }

    fn is_set(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

// whether output is ready to read rather than the stop being set
#[cfg(unix)]
fn ready<R: std::os::fd::AsFd>(r: &R, stop: &Stop) -> bool {
    use std::os::fd::AsFd;
    proc::readable(r.as_fd(), stop.wake.0.as_fd()).unwrap_or(true)
}

#[cfg(windows)]
fn ready<R>(_r: &R, _stop: &Stop) -> bool {
    true
}

#[cfg(unix)]
trait Source: Read + std::os::fd::AsFd + Send + 'static {}
#[cfg(unix)]
impl<T: Read + std::os::fd::AsFd + Send + 'static> Source for T {}
#[cfg(windows)]
trait Source: Read + Send + 'static {}
#[cfg(windows)]
impl<T: Read + Send + 'static> Source for T {}

// copies one pipe or terminal into the ring until it ends, or until told to stop once the job is over. `_alive` comes
// first and so is dropped last: whoever hears that this ended finds the ring let go of
fn pump<R: Source>(_alive: Sender<()>, mut r: R, stream: Stream, ring: Arc<Ring>, stop: Arc<Stop>) {
    let mut buf = vec![0u8; FRAME_MAX];
    while !stop.is_set() {
        if !ready(&r, &stop) {
            continue;
        }
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => ring.push(stream, &buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // a terminal whose last slave closed reads as an error
            Err(_) => break,
        }
    }
}

fn feed<W: Write>(mut w: W, input: &Input) {
    let mut chunk = Vec::with_capacity(INPUT_CHUNK);
    loop {
        {
            let mut st = lock(&input.st);
            while st.buf.is_empty() && !st.eof && !st.closed {
                st = input.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.closed || (st.buf.is_empty() && st.eof) {
                return;
            }
            let n = st.buf.len().min(INPUT_CHUNK);
            chunk.clear();
            chunk.extend(st.buf.drain(..n));
        }
        if w.write_all(&chunk).and_then(|()| w.flush()).is_err() {
            input.close();
            return;
        }
    }
}

fn named<F: FnOnce() + Send + 'static>(name: &str, f: F) -> io::Result<()> {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(f)
        .map(|_| ())
}

type ReaderTask = (Box<dyn FnOnce() + Send>, &'static str);

// the readers end when every holder of the pipes is gone; one that escaped the group is given up on after a grace
#[allow(clippy::too_many_arguments)]
fn wait_job(
    sh: &Shared,
    id: JobId,
    mut child: Child,
    group: Group,
    tree: Option<Arc<Tree>>,
    limits: proc::Limits,
    readers: Receiver<()>,
    stop: Arc<Stop>,
) {
    let waited = proc::wait_used(&mut child);
    let hit = waited
        .as_ref()
        .ok()
        .and_then(|(s, used)| proc::limit_hit(&group, s, limits, *used));
    let status = waited.map(|(s, _)| s);
    // the job is its whole group and whatever left it while it ran: nothing it started outlives it
    let _ = group.kill_group();
    if let Some(t) = &tree {
        t.kill();
    }
    if let Err(RecvTimeoutError::Timeout) = readers.recv_timeout(READER_GRACE) {
        stop.set();
        let _ = readers.recv_timeout(READER_STOP);
    }
    // once more, for what forked while the first pass signalled
    if let Some(t) = &tree {
        t.kill();
    }
    stop.set();
    sh.finish(id, status, hit);
}

impl Table {
    // what the jobs of a node that died left behind is ended before this table takes any
    pub fn new(cfg: TableCfg) -> io::Result<Self> {
        let records = match &cfg.audit {
            Some(a) => {
                record::recover(a)?;
                Some(Records::open(record::dir_of(a), Owner::me())?)
            }
            None => None,
        };
        let sh = Arc::new(Shared {
            inner: Mutex::new(Inner::default()),
            cv: Condvar::new(),
            pool: Pool::new(cfg.pool),
            limits: Mutex::new(cfg.limits),
            root: cfg.root,
            home: cfg.home,
            audit: cfg.audit,
            records,
            retain: cfg.retain,
        });
        let spawner = Spawner::new()?;
        let s = sh.clone();
        let sup = thread::Builder::new()
            .name("proj-exec-sup".into())
            .spawn(move || supervise(&s))?;
        Ok(Self {
            sh,
            sup: Mutex::new(Some(sup)),
            spawner,
        })
    }

    pub fn caps(&self) -> Caps {
        spawn::caps()
    }

    pub fn set_limits(&self, l: Limits) {
        *lock(&self.sh.limits) = l;
        self.sh.cv.notify_all();
    }

    pub fn subscribe(&self) -> Receiver<JobEvent> {
        let (tx, rx) = bounded(1024);
        self.sh.lock().subs.push(tx);
        rx
    }

    // a revoked caller stays refused here
    pub fn spawn(&self, caller: &Caller, req: SpawnReq, grant: &Grant) -> Result<Spawned, Error> {
        self.spawn_checked(caller, req, grant, &|| true, false)
    }

    // `admitted` is asked again under the table lock, so a revocation racing the spawn either refuses
    // it here or finds the job in the table; with `readmits` a caller admitted again leaves the revoked set
    pub fn spawn_checked(
        &self,
        caller: &Caller,
        req: SpawnReq,
        grant: &Grant,
        admitted: &dyn Fn() -> bool,
        readmits: bool,
    ) -> Result<Spawned, Error> {
        req.validate()?;
        if req.pty.is_some() && !spawn::caps().pty {
            return Err(Error::Unsupported("this node has no terminals".into()));
        }
        if req.limits.mem.is_some() && !proc::MEM_LIMIT {
            return Err(Error::Unsupported(
                "this node cannot limit a job's memory".into(),
            ));
        }
        let lim = self.sh.limits();
        let now = Instant::now();
        {
            let mut g = self.sh.lock();
            g.expire(now, self.sh.retain);
            if let Some(s) = Self::retried(&g, caller, &req) {
                return s;
            }
        }
        let place = Place {
            root: self.sh.root.clone(),
            home: self.sh.home.clone(),
            cwd_any: grant.cwd_any,
        };
        let dir = spawn::resolve(&req.cwd, &place)?;
        let ring_cap = req
            .limits
            .ring
            .unwrap_or(lim.ring)
            .clamp(FRAME_MAX as u64, RING_MAX);
        let (argv, shell) = match &req.cmd {
            Cmd::Argv(a) => (a.clone(), None),
            Cmd::Shell(s) => (Vec::new(), Some(s.clone())),
        };
        let cwd = match &req.cwd {
            Cwd::Project(p) => p.clone(),
            Cwd::Abs(p) => p.clone(),
            Cwd::Home => "~".into(),
        };
        let started_ms = now_ms();
        let (id, ring) = {
            let mut g = self.sh.lock();
            if g.closed {
                return Err(Error::Denied("the node is shutting down".into()));
            }
            if let Some(s) = Self::retried(&g, caller, &req) {
                return s;
            }
            if !admitted() {
                return Err(Error::Denied(
                    "the caller is no longer admitted here".into(),
                ));
            }
            if g.revoked.contains(&caller.key) {
                if !readmits {
                    return Err(Error::Denied("the caller was revoked".into()));
                }
                g.revoked.remove(&caller.key);
            }
            let recent = g.spawns.get(&caller.key).map_or(0, VecDeque::len);
            if recent >= lim.spawns_per_min {
                return Err(Error::Limit(format!(
                    "at most {} spawns a minute",
                    lim.spawns_per_min
                )));
            }
            let live = g.jobs.values().filter(|e| e.live()).count();
            if live >= lim.jobs {
                return Err(Error::Limit(format!("at most {} running jobs", lim.jobs)));
            }
            let mine = g
                .jobs
                .values()
                .filter(|e| e.live() && e.caller.key == caller.key)
                .count();
            if mine >= lim.jobs_per_caller {
                return Err(Error::Limit(format!(
                    "at most {} running jobs per caller",
                    lim.jobs_per_caller
                )));
            }
            while g.jobs.len() >= TABLE_MAX {
                if !g.evict_oldest_finished() {
                    return Err(Error::Limit("the job table is full".into()));
                }
            }
            let lease = loop {
                if let Some(l) = self.sh.pool.reserve(ring_cap) {
                    break l;
                }
                if !g.evict_oldest_finished() {
                    return Err(Error::Limit("output buffers are full".into()));
                }
            };
            let id = fresh_id(&g.jobs)?;
            let ring = Arc::new(Ring::new(ring_cap, Some(lease)));
            g.jobs.insert(
                id,
                Entry {
                    caller: caller.clone(),
                    label: req.label.clone(),
                    argv: argv.clone(),
                    shell: shell.clone(),
                    cmd: req.display(),
                    cwd: cwd.clone(),
                    ring: ring.clone(),
                    state: JobState::Pending,
                    pid: None,
                    group: None,
                    input: None,
                    master: None,
                    tree: None,
                    started_ms,
                    deadline: None,
                    kill: None,
                    user_signalled: false,
                    finished: None,
                    signals: Vec::new(),
                    bytes_in: 0,
                    finishing: false,
                },
            );
            g.nonces.insert((caller.key, req.nonce), (id, now));
            g.spawns.entry(caller.key).or_default().push_back(now);
            (id, ring)
        };
        let own: Vec<(String, String)> = env::job_vars()
            .into_iter()
            .chain(grant.vars.iter().cloned())
            .collect();
        let built = env::build(
            &grant.env,
            std::env::vars_os(),
            &req.env,
            &own,
            id,
            &caller.name,
        );
        let limits = proc::Limits {
            cpu_s: min_opt(req.limits.cpu, lim.cpu).map(|d| d.as_secs().max(1)),
            mem: min_opt(req.limits.mem, lim.mem),
        };
        let wall = min_opt(req.limits.wall, lim.wall);
        let mut ev = Event::new(Kind::Spawn, Side::Target, &caller.key, &caller.name);
        ev.job = Some(audit::job_id(id));
        ev.argv = argv;
        ev.shell = shell;
        ev.cwd = Some(cwd);
        ev.decision = Some(grant.decision.clone());
        ev.reason = Some(grant.reason.clone());
        ev.env_dropped = built.dropped.clone();
        let launched = Stop::new()
            .and_then(|stop| {
                self.spawner
                    .launch(Launch {
                        cmd: req.cmd.clone(),
                        arg0: req.arg0.clone(),
                        dir,
                        env: built.vars.clone(),
                        stdin: req.stdin,
                        pty: req.pty,
                        limits,
                    })
                    .map(|l| (l, stop))
            })
            .and_then(
                |(l, stop)| match self.record(id, caller, &ev, &l, started_ms) {
                    Ok(()) => Ok((l, stop)),
                    Err(e) => {
                        let spawn::Launched {
                            mut child, group, ..
                        } = l;
                        let _ = group.kill();
                        let _ = child.wait();
                        Err(io::Error::other(format!("cannot record the job: {e}")))
                    }
                },
            );
        let (l, stop) = match launched {
            Ok(l) => l,
            Err(e) => {
                ring.push(
                    Stream::Err,
                    format!("proj: cannot start the command: {e}\n").as_bytes(),
                );
                let state = {
                    let mut g = self.sh.lock();
                    let exit = match g.jobs.get_mut(&id) {
                        Some(en) => {
                            let exit = ExitInfo {
                                code: Some(spawn_code(&e)),
                                signal: None,
                                reason: ExitReason::SpawnFailed,
                                started_ms: en.started_ms,
                                ended_ms: now_ms(),
                                out_bytes: ring.bounds().1,
                            };
                            en.state = JobState::Exited(exit);
                            en.finished = Some(Instant::now());
                            exit
                        }
                        None => return Err(Error::NotFound),
                    };
                    ring.close();
                    g.emit(JobEvent::Exited { job: id, exit });
                    JobState::Exited(exit)
                };
                self.sh.cv.notify_all();
                ev.started_ms = Some(now_ms());
                ev.exit = Some(ExitLog {
                    code: Some(spawn_code(&e)),
                    signal: None,
                    reason: ExitReason::SpawnFailed.name().to_owned(),
                    ended_ms: now_ms(),
                });
                self.sh.log(ev);
                return Ok(Spawned {
                    job: id,
                    state,
                    existing: false,
                    env_dropped: built.dropped,
                });
            }
        };
        Ok(self.start(
            id,
            l,
            stop,
            ring,
            req.stdin,
            limits,
            wall,
            ev,
            built.dropped,
        ))
    }

    fn record(
        &self,
        id: JobId,
        caller: &Caller,
        ev: &Event,
        l: &spawn::Launched,
        started_ms: u64,
    ) -> io::Result<()> {
        let Some(r) = &self.sh.records else {
            return Ok(());
        };
        r.write(
            id,
            &caller.key,
            &caller.name,
            &ev.argv,
            ev.shell.as_deref(),
            ev.cwd.as_deref().unwrap_or_default(),
            l.child.id(),
            started_ms,
        )
    }

    fn retried(g: &Inner, caller: &Caller, req: &SpawnReq) -> Option<Result<Spawned, Error>> {
        let (job, _) = g.nonces.get(&(caller.key, req.nonce))?;
        Some(match g.jobs.get(job) {
            Some(e) => Ok(Spawned {
                job: *job,
                state: e.state,
                existing: true,
                env_dropped: Vec::new(),
            }),
            None => Err(Error::NotFound),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        &self,
        id: JobId,
        l: spawn::Launched,
        stop: Stop,
        ring: Arc<Ring>,
        stdin: bool,
        limits: proc::Limits,
        wall: Option<Duration>,
        mut ev: Event,
        env_dropped: Vec<String>,
    ) -> Spawned {
        let spawn::Launched { child, group, io } = l;
        let pid = child.id();
        let tree = Tree::new(pid).map(Arc::new);
        let input = stdin.then(|| {
            Arc::new(Input {
                st: Mutex::new(InState::default()),
                cv: Condvar::new(),
            })
        });
        let stop = Arc::new(stop);
        let (alive_tx, alive_rx) = bounded::<()>(1);
        let mut readers: Vec<ReaderTask> = Vec::new();
        let mut writer: Option<Box<dyn Write + Send>> = None;
        let mut master = None;
        match io {
            Io::Pipes {
                stdin: pipe,
                stdout,
                stderr,
            } => {
                let (r, s, a) = (ring.clone(), stop.clone(), alive_tx.clone());
                readers.push((
                    Box::new(move || pump(a, stdout, Stream::Out, r, s)),
                    "proj-exec-out",
                ));
                let (r, s, a) = (ring.clone(), stop.clone(), alive_tx.clone());
                readers.push((
                    Box::new(move || pump(a, stderr, Stream::Err, r, s)),
                    "proj-exec-err",
                ));
                writer = pipe.map(|p| Box::new(p) as Box<dyn Write + Send>);
            }
            Io::Pty { reader, master: m } => {
                let (r, s, a) = (ring.clone(), stop.clone(), alive_tx.clone());
                readers.push((
                    Box::new(move || pump(a, reader, Stream::Pty, r, s)),
                    "proj-exec-pty",
                ));
                if stdin {
                    writer = m
                        .try_clone()
                        .ok()
                        .map(|f| Box::new(f) as Box<dyn Write + Send>);
                }
                master = Some(Arc::new(m));
            }
        }
        drop((alive_tx, ring));
        let grace = self.sh.limits().kill_grace;
        {
            let mut g = self.sh.lock();
            let closing = g.closed;
            if let Some(e) = g.jobs.get_mut(&id) {
                e.state = JobState::Running;
                e.pid = Some(pid);
                e.group = Some(group.clone());
                e.input = input.clone();
                e.master = master;
                e.tree = tree.clone();
                e.deadline = wall.and_then(|w| Instant::now().checked_add(w.min(WALL_MAX)));
                ev.started_ms = Some(e.started_ms);
                if let Some(k) = e.kill {
                    let _ = send(&group, STAGES[k.stage as usize]);
                }
            }
            g.emit(JobEvent::Started { job: id, pid });
            if closing {
                g.begin_kill(id, ExitReason::NodeQuit, grace, Instant::now());
            }
        }
        self.sh.cv.notify_all();
        self.sh.log(ev);
        for (f, name) in readers {
            if named(name, f).is_err() {
                let _ = group.kill();
            }
        }
        if let (Some(w), Some(inp)) = (writer, input.clone()) {
            let i = inp.clone();
            if named("proj-exec-in", move || feed(w, &i)).is_err() {
                inp.close();
            }
        }
        let (sh, g2) = (self.sh.clone(), group.clone());
        let waiter = named("proj-exec-wait", move || {
            wait_job(&sh, id, child, g2, tree, limits, alive_rx, stop)
        });
        if let Err(e) = waiter {
            let _ = group.kill();
            self.sh.finish(id, Err(e), None);
        }
        let state = self
            .sh
            .lock()
            .jobs
            .get(&id)
            .map_or(JobState::Running, |e| e.state);
        Spawned {
            job: id,
            state,
            existing: false,
            env_dropped,
        }
    }

    fn entry(g: &mut Inner, actor: Actor, job: JobId) -> Result<&mut Entry, Error> {
        g.jobs
            .get_mut(&job)
            .filter(|e| allowed(actor, e))
            .ok_or(Error::NotFound)
    }

    pub fn attach(&self, actor: Actor, job: JobId, from: u64) -> Result<Reader, Error> {
        let ring = Self::entry(&mut self.sh.lock(), actor, job)?.ring.clone();
        let (first, end, dropped) = ring.bounds();
        Ok(Reader {
            job,
            ring,
            off: from,
            first,
            end,
            dropped,
            skipped: first.saturating_sub(from),
        })
    }

    // queues bytes for the job's stdin; more than INPUT_MAX waiting is Busy, and nothing is taken
    pub fn input(&self, actor: Actor, job: JobId, data: &[u8], eof: bool) -> Result<(), Error> {
        let mut g = self.sh.lock();
        let e = Self::entry(&mut g, actor, job)?;
        if !e.live() {
            return Err(Error::Invalid("the job has ended".into()));
        }
        let inp = e
            .input
            .clone()
            .ok_or_else(|| Error::Invalid("the job was started without input".into()))?;
        let pty = e.master.is_some();
        {
            let mut st = lock(&inp.st);
            if st.closed || st.eof {
                return Err(Error::Invalid("the job's input is closed".into()));
            }
            let extra = usize::from(eof && pty);
            if st.buf.len() + data.len() + extra > INPUT_MAX {
                return Err(Error::Busy);
            }
            st.buf.extend(data);
            if eof {
                if pty {
                    st.buf.push_back(VEOF);
                } else {
                    st.eof = true;
                }
            }
        }
        inp.cv.notify_all();
        e.bytes_in += data.len() as u64;
        Ok(())
    }

    pub fn signal(&self, actor: Actor, job: JobId, sig: Sig) -> Result<(), Error> {
        let ev = {
            let mut g = self.sh.lock();
            let e = Self::entry(&mut g, actor, job)?;
            if !e.live() {
                return Err(Error::Invalid("the job has ended".into()));
            }
            let grp = e
                .group
                .as_ref()
                .ok_or_else(|| Error::Invalid("the job has not started yet".into()))?;
            if let Err(err) = send(grp, sig)
                && err.kind() == io::ErrorKind::Unsupported
            {
                return Err(err.into());
            }
            e.user_signalled = true;
            e.signals.push(sig.name().to_owned());
            let mut ev = self.sh.event(Kind::Signal, job, e);
            ev.signals = vec![sig.name().to_owned()];
            ev
        };
        self.sh.log(ev);
        Ok(())
    }

    // INT, then TERM, then KILL, each after the grace period
    pub fn kill(&self, actor: Actor, job: JobId) -> Result<(), Error> {
        let grace = self.sh.limits().kill_grace;
        let ev = {
            let mut g = self.sh.lock();
            let e = Self::entry(&mut g, actor, job)?;
            if !e.live() {
                return Ok(());
            }
            let mut ev = self.sh.event(Kind::Signal, job, e);
            ev.reason = Some("kill".into());
            g.begin_kill(job, ExitReason::Killed, grace, Instant::now());
            ev
        };
        self.sh.cv.notify_all();
        self.sh.log(ev);
        Ok(())
    }

    pub fn resize(&self, actor: Actor, job: JobId, rows: u16, cols: u16) -> Result<(), Error> {
        if rows == 0 || cols == 0 {
            return Err(Error::Invalid(
                "a terminal needs at least one row and column".into(),
            ));
        }
        let m = {
            let mut g = self.sh.lock();
            let e = Self::entry(&mut g, actor, job)?;
            if !spawn::caps().pty {
                return Err(Error::Unsupported("this node has no terminals".into()));
            }
            e.master
                .clone()
                .ok_or_else(|| Error::Invalid("the job has no terminal".into()))?
        };
        Ok(spawn::resize(&m, rows, cols)?)
    }

    // the exit once the job has one, or None when the timeout passes or the table stops first
    pub fn wait(
        &self,
        actor: Actor,
        job: JobId,
        timeout: Duration,
    ) -> Result<Option<ExitInfo>, Error> {
        let until = Instant::now() + timeout;
        let mut g = self.sh.lock();
        loop {
            if let JobState::Exited(x) = Self::entry(&mut g, actor, job)?.state {
                return Ok(Some(x));
            }
            let now = Instant::now();
            if now >= until || g.stop {
                return Ok(None);
            }
            g = self
                .sh
                .cv
                .wait_timeout(g, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    // drops a finished job and its output; a running one is Busy
    pub fn forget(&self, actor: Actor, job: JobId) -> Result<(), Error> {
        let mut g = self.sh.lock();
        if Self::entry(&mut g, actor, job)?.live() {
            return Err(Error::Busy);
        }
        g.remove(job);
        Ok(())
    }

    pub fn jobs(&self, actor: Actor, mine: bool) -> Vec<JobView> {
        let g = self.sh.lock();
        let mut out: Vec<JobView> = g
            .jobs
            .iter()
            .filter(|(_, e)| !mine || allowed(actor, e))
            .map(|(id, e)| JobView {
                job: *id,
                caller: e.caller.clone(),
                label: e.label.clone(),
                cmd: e.cmd.clone(),
                cwd: e.cwd.clone(),
                pid: e.pid,
                pty: e.master.is_some(),
                state: e.state,
                started_ms: e.started_ms,
                out_end: e.ring.bounds().1,
            })
            .collect();
        out.sort_by_key(|v| (v.started_ms, v.job));
        out
    }

    // running jobs, and `key`'s running jobs and those it started since `since_ms`, counted in place
    pub fn counts(&self, key: Option<&KeyId>, since_ms: u64) -> Counts {
        let g = self.sh.lock();
        let mut c = Counts::default();
        for e in g.jobs.values() {
            let mine = key.is_some_and(|k| e.caller.key == *k);
            if e.live() {
                c.running += 1;
                c.caller_running += usize::from(mine);
            }
            c.caller_recent += usize::from(mine && e.started_ms >= since_ms);
        }
        c
    }

    // a revoked, denied or demoted caller: its running jobs are ended and its retries forgotten
    pub fn kill_caller(&self, key: &KeyId, name: &str) -> usize {
        let grace = self.sh.limits().kill_grace;
        let n = {
            let mut g = self.sh.lock();
            let ids: Vec<JobId> = g
                .jobs
                .iter()
                .filter(|(_, e)| e.live() && e.caller.key == *key)
                .map(|(id, _)| *id)
                .collect();
            let now = Instant::now();
            for id in &ids {
                g.begin_kill(*id, ExitReason::CallerRevoked, grace, now);
            }
            g.nonces.retain(|(k, _), _| k != key);
            g.spawns.remove(key);
            g.revoked.insert(*key);
            ids.len()
        };
        self.sh.cv.notify_all();
        let mut ev = Event::new(Kind::Revoke, Side::Target, key, name);
        ev.reason = Some(format!("{n} running jobs ended"));
        self.sh.log(ev);
        n
    }

    // ends every job with the usual escalation and returns once none is left; no spawn is accepted after it
    pub fn shutdown(&self) {
        let grace = self.sh.limits().kill_grace;
        let mut g = self.sh.lock();
        g.closed = true;
        let now = Instant::now();
        let ids: Vec<JobId> = g
            .jobs
            .iter()
            .filter(|(_, e)| e.live())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            g.begin_kill(id, ExitReason::NodeQuit, grace, now);
        }
        self.sh.cv.notify_all();
        let hard = now + grace * 4 + READER_GRACE + Duration::from_secs(5);
        while g.jobs.values().any(Entry::live) {
            let now = Instant::now();
            if now >= hard {
                break;
            }
            let next = g.tick(now, grace, self.sh.retain).unwrap_or(hard);
            let wait = next
                .min(hard)
                .saturating_duration_since(now)
                .clamp(Duration::from_millis(5), Duration::from_millis(100));
            g = self
                .sh
                .cv
                .wait_timeout(g, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        g.stop = true;
        drop(g);
        self.sh.cv.notify_all();
        if let Some(h) = lock(&self.sup).take() {
            let _ = h.join();
        }
        self.spawner.stop();
    }

    #[cfg(all(test, unix))]
    fn tracked(&self, job: JobId) -> usize {
        self.sh
            .lock()
            .jobs
            .get(&job)
            .and_then(|e| e.tree.as_ref())
            .map_or(0, |t| t.len())
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn supervise(sh: &Shared) {
    let mut g = sh.lock();
    let mut tracked: Option<Instant> = None;
    let mut touched: Option<Instant> = None;
    loop {
        if g.stop {
            return;
        }
        let lim = sh.limits();
        let now = Instant::now();
        g.expire(now, sh.retain);
        let mut next = g.tick(now, lim.kill_grace, sh.retain);
        let mut sweeps: Vec<(Arc<Tree>, Sig)> = Vec::new();
        for e in g.jobs.values_mut().filter(|e| e.live()) {
            let (Some(k), Some(t)) = (&mut e.kill, &e.tree) else {
                continue;
            };
            if k.sweeps >= SWEEPS {
                continue;
            }
            if k.sweep_at <= now {
                sweeps.push((t.clone(), STAGES[k.stage as usize]));
                k.sweeps += 1;
                k.sweep_at = now + SWEEP_AGAIN;
            }
            if k.sweeps < SWEEPS {
                next = min_opt(next, Some(k.sweep_at));
            }
        }
        if !sweeps.is_empty() {
            drop(g);
            for (t, s) in &sweeps {
                t.signal(proc_sig(*s));
            }
            g = sh.lock();
            continue;
        }
        if let Some(records) = &sh.records {
            let started: Vec<JobId> = g
                .jobs
                .iter()
                .filter(|(_, e)| e.live() && e.pid.is_some())
                .map(|(id, _)| *id)
                .collect();
            if !started.is_empty() {
                if touched.is_none_or(|t| now.saturating_duration_since(t) >= TOUCH_EVERY) {
                    drop(g);
                    for id in started {
                        let _ = records.touch(id);
                    }
                    touched = Some(Instant::now());
                    g = sh.lock();
                    continue;
                }
                next = min_opt(next, touched.map(|t| t + TOUCH_EVERY));
            }
        }
        let trees: Vec<Arc<Tree>> = g
            .jobs
            .values()
            .filter(|e| e.live())
            .filter_map(|e| e.tree.clone())
            .collect();
        if !trees.is_empty() {
            if tracked.is_none_or(|t| now.saturating_duration_since(t) >= TRACK_EVERY) {
                drop(g);
                let procs = Procs::now();
                for t in &trees {
                    t.track_in(&procs);
                }
                tracked = Some(Instant::now());
                g = sh.lock();
                continue;
            }
            next = min_opt(next, tracked.map(|t| t + TRACK_EVERY));
        }
        let wait = next
            .map_or(SUP_IDLE, |t| t.saturating_duration_since(now))
            .clamp(Duration::from_millis(5), SUP_IDLE);
        g = sh
            .cv
            .wait_timeout(g, wait)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::exec::spawn::ReqLimits;

    const LONG: Duration = Duration::from_secs(20);

    struct Fixture {
        root: PathBuf,
        table: Table,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.table.shutdown();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        let d = std::env::temp_dir().join(format!(
            "proj-job-{tag}-{}-{:x}",
            std::process::id(),
            u64::from_le_bytes(b)
        ));
        std::fs::create_dir_all(&d).unwrap();
        crate::sys::paths::canonicalize(&d).unwrap()
    }

    fn quick() -> Limits {
        Limits {
            jobs: 16,
            jobs_per_caller: 16,
            spawns_per_min: 1000,
            wall: None,
            ring: RING_DEFAULT,
            cpu: None,
            mem: None,
            kill_grace: Duration::from_millis(200),
        }
    }

    fn fixture(tag: &str, limits: Limits) -> Fixture {
        fixture_with(tag, limits, None, POOL_MAX)
    }

    fn fixture_with(tag: &str, limits: Limits, audit: Option<Arc<Audit>>, pool: u64) -> Fixture {
        let root = scratch(tag);
        let mut cfg = TableCfg::new(root.clone(), limits, audit);
        cfg.home = None;
        cfg.pool = pool;
        Fixture {
            table: Table::new(cfg).unwrap(),
            root,
        }
    }

    fn caller(n: u8) -> Caller {
        Caller {
            key: [n; 32],
            name: format!("caller-{n}"),
        }
    }

    fn grant() -> Grant {
        Grant {
            env: EnvPolicy::standard(),
            vars: Vec::new(),
            cwd_any: false,
            decision: "allow".into(),
            reason: "test".into(),
        }
    }

    fn req(cmd: Cmd, nonce: u8) -> SpawnReq {
        SpawnReq {
            cmd,
            cwd: Cwd::Project(String::new()),
            env: vec![],
            stdin: false,
            pty: None,
            limits: ReqLimits::default(),
            label: None,
            arg0: None,
            nonce: [nonce; 16],
        }
    }

    fn sh(s: &str, nonce: u8) -> SpawnReq {
        req(Cmd::Shell(s.into()), nonce)
    }

    fn argv(a: &[&str], nonce: u8) -> SpawnReq {
        req(
            Cmd::Argv(a.iter().map(|s| (*s).to_owned()).collect()),
            nonce,
        )
    }

    fn run(f: &Fixture, c: &Caller, r: SpawnReq) -> JobId {
        f.table.spawn(c, r, &grant()).unwrap().job
    }

    fn done(f: &Fixture, job: JobId) -> ExitInfo {
        f.table
            .wait(Actor::Local, job, LONG)
            .unwrap()
            .expect("the job ended in time")
    }

    fn output(f: &Fixture, job: JobId) -> (String, String) {
        let mut r = f.table.attach(Actor::Local, job, 0).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        for fr in r.read(usize::MAX).frames {
            match fr.stream {
                Stream::Err => err.extend(fr.data),
                _ => out.extend(fr.data),
            }
        }
        (
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    // the first line of output, once there is one
    fn first_line(f: &Fixture, job: JobId) -> String {
        let r = f.table.attach(Actor::Local, job, 0).unwrap();
        let t = Instant::now();
        while t.elapsed() < LONG {
            let (out, _) = output(f, job);
            if let Some((l, _)) = out.split_once('\n') {
                return l.trim().to_owned();
            }
            r.wait(Duration::from_millis(200));
        }
        panic!("no output from the job");
    }

    fn gone(pid: u32) -> bool {
        let g = Group::from_pid(pid, false).unwrap();
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(10) {
            if !g.alive() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    }

    #[test]
    fn a_short_process_runs_and_its_output_and_exit_are_kept() {
        let f = fixture("echo", quick());
        let c = caller(1);
        let j = run(&f, &c, argv(&["/bin/echo", "hello"], 1));
        let x = done(&f, j);
        assert_eq!(
            (x.code, x.signal, x.reason),
            (Some(0), None, ExitReason::Normal)
        );
        assert_eq!(x.out_bytes, 6);
        assert!(x.ended_ms >= x.started_ms);
        assert_eq!(output(&f, j), ("hello\n".into(), String::new()));
        let j = run(&f, &c, sh("echo out; echo err >&2; exit 3", 2));
        assert_eq!(done(&f, j).code, Some(3));
        assert_eq!(output(&f, j), ("out\n".into(), "err\n".into()));
        let v = f.table.jobs(Actor::Local, false);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|v| v.caller == c && v.state.finished()));
    }

    #[test]
    fn the_job_gets_its_identity_and_never_the_callers_refused_variables() {
        let f = fixture("env", quick());
        let mut r = argv(&["/usr/bin/env"], 1);
        r.env = vec![("PATH".into(), "/evil".into()), ("CI".into(), "1".into())];
        let s = f.table.spawn(&caller(1), r, &grant()).unwrap();
        assert_eq!(s.env_dropped, vec!["PATH", "CI"]);
        done(&f, s.job);
        let (out, _) = output(&f, s.job);
        assert!(out.contains(&format!("PROJ_EXEC_JOB={:016x}\n", s.job)));
        assert!(out.contains("PROJ_EXEC_CALLER=caller-1\n"));
        assert!(!out.contains("/evil"));
        assert!(!out.contains("CI=1"));
    }

    #[test]
    fn job_ids_are_random_not_sequential() {
        let f = fixture("ids", quick());
        let ids: Vec<JobId> = (0..4)
            .map(|i| run(&f, &caller(1), argv(&["/usr/bin/true"], i)))
            .collect();
        for w in ids.windows(2) {
            assert!(w[1].abs_diff(w[0]) > 16, "{ids:x?}");
        }
    }

    #[test]
    fn a_missing_program_is_a_spawn_failure_with_its_reason() {
        let f = fixture("missing", quick());
        let s = f
            .table
            .spawn(&caller(1), argv(&["/nonexistent/prog"], 1), &grant())
            .unwrap();
        let JobState::Exited(x) = s.state else {
            panic!("a failed spawn ends at once")
        };
        assert_eq!((x.code, x.reason), (Some(127), ExitReason::SpawnFailed));
        assert!(output(&f, s.job).1.contains("cannot start"));
    }

    #[test]
    fn a_retried_spawn_with_the_same_nonce_returns_the_same_job() {
        let f = fixture("nonce", quick());
        let (a, b) = (caller(1), caller(2));
        let first = f
            .table
            .spawn(&a, argv(&["/bin/sleep", "30"], 7), &grant())
            .unwrap();
        assert!(!first.existing);
        let again = f
            .table
            .spawn(&a, argv(&["/bin/sleep", "30"], 7), &grant())
            .unwrap();
        assert_eq!((again.job, again.existing), (first.job, true));
        let other = f
            .table
            .spawn(&a, argv(&["/usr/bin/true"], 8), &grant())
            .unwrap();
        assert_ne!(other.job, first.job);
        let theirs = f
            .table
            .spawn(&b, argv(&["/usr/bin/true"], 7), &grant())
            .unwrap();
        assert_ne!(theirs.job, first.job);
        let live = f
            .table
            .jobs(Actor::Local, false)
            .iter()
            .filter(|v| v.cmd.contains("sleep"))
            .count();
        assert_eq!(live, 1);
        f.table.kill(Actor::Local, first.job).unwrap();
        done(&f, first.job);
        f.table.forget(Actor::Local, first.job).unwrap();
        assert!(matches!(
            f.table.spawn(&a, argv(&["/bin/sleep", "30"], 7), &grant()),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn job_caller_and_rate_limits_are_enforced() {
        let f = fixture(
            "limits",
            Limits {
                jobs: 2,
                jobs_per_caller: 1,
                spawns_per_min: 3,
                ..quick()
            },
        );
        let (a, b, c) = (caller(1), caller(2), caller(3));
        let ja = run(&f, &a, argv(&["/bin/sleep", "30"], 1));
        assert!(matches!(
            f.table.spawn(&a, argv(&["/bin/sleep", "30"], 2), &grant()),
            Err(Error::Limit(_))
        ));
        let jb = run(&f, &b, argv(&["/bin/sleep", "30"], 1));
        assert!(matches!(
            f.table.spawn(&c, argv(&["/bin/sleep", "30"], 1), &grant()),
            Err(Error::Limit(_))
        ));
        for j in [ja, jb] {
            f.table.signal(Actor::Local, j, Sig::Kill).unwrap();
            assert_eq!(done(&f, j).reason, ExitReason::Killed);
        }
        let j = run(&f, &a, argv(&["/usr/bin/true"], 3));
        done(&f, j);
        let j = run(&f, &a, argv(&["/usr/bin/true"], 4));
        done(&f, j);
        let err = f.table.spawn(&a, argv(&["/usr/bin/true"], 5), &grant());
        assert!(matches!(err, Err(Error::Limit(m)) if m.contains("a minute")));
        run(&f, &c, argv(&["/usr/bin/true"], 1));
    }

    #[test]
    fn the_oldest_finished_job_is_evicted_when_the_table_is_full() {
        let f = fixture("evict", quick());
        let c = caller(1);
        let mut ids = Vec::new();
        let small = |n: u8| {
            let mut r = argv(&["/usr/bin/true"], n);
            r.limits.ring = Some(1);
            r
        };
        for i in 0..TABLE_MAX {
            let j = run(&f, &c, small(i as u8));
            done(&f, j);
            ids.push(j);
        }
        assert_eq!(f.table.jobs(Actor::Local, false).len(), TABLE_MAX);
        let j = run(&f, &c, small(200));
        done(&f, j);
        assert_eq!(f.table.jobs(Actor::Local, false).len(), TABLE_MAX);
        assert!(matches!(
            f.table.attach(Actor::Local, ids[0], 0),
            Err(Error::NotFound)
        ));
        assert!(f.table.attach(Actor::Local, ids[1], 0).is_ok());
    }

    // output that looks, as it is let go of, at whether its buffer is gone and whether its end was heard of
    struct Watching {
        pipe: io::PipeReader,
        ring: std::sync::Weak<Ring>,
        over: Receiver<()>,
        seen: Sender<(bool, bool)>,
    }

    impl Read for Watching {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.pipe.read(buf)
        }
    }

    #[cfg(unix)]
    impl std::os::fd::AsFd for Watching {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.pipe.as_fd()
        }
    }

    impl Drop for Watching {
        fn drop(&mut self) {
            let heard = self.over.try_recv() == Err(crossbeam_channel::TryRecvError::Disconnected);
            let _ = self.seen.send((self.ring.upgrade().is_none(), heard));
        }
    }

    #[test]
    fn output_lets_go_of_its_buffer_before_its_end_is_heard_of() {
        let (pipe, w) = io::pipe().unwrap();
        drop(w);
        let ring = Arc::new(Ring::new(FRAME_MAX as u64, None));
        let (alive, over) = bounded::<()>(1);
        let (seen, saw) = bounded(1);
        let r = Watching {
            pipe,
            ring: Arc::downgrade(&ring),
            over: over.clone(),
            seen,
        };
        pump(alive, r, Stream::Out, ring, Arc::new(Stop::new().unwrap()));
        assert_eq!(saw.recv(), Ok((true, false)));
        assert!(over.recv().is_err());
    }

    #[test]
    fn ring_space_comes_from_the_shared_pool_and_finished_jobs_give_it_back() {
        let small = FRAME_MAX as u64;
        let f = fixture_with(
            "pool",
            Limits {
                ring: small,
                ..quick()
            },
            None,
            2 * small,
        );
        let c = caller(1);
        let a = run(&f, &c, argv(&["/bin/sleep", "30"], 1));
        let b = run(&f, &c, argv(&["/bin/sleep", "30"], 2));
        assert!(matches!(
            f.table.spawn(&c, argv(&["/usr/bin/true"], 3), &grant()),
            Err(Error::Limit(m)) if m.contains("output")
        ));
        f.table.signal(Actor::Local, a, Sig::Kill).unwrap();
        done(&f, a);
        let j = run(&f, &c, argv(&["/usr/bin/true"], 4));
        done(&f, j);
        assert!(matches!(
            f.table.attach(Actor::Local, a, 0),
            Err(Error::NotFound)
        ));
        f.table.signal(Actor::Local, b, Sig::Kill).unwrap();
        done(&f, b);
    }

    #[test]
    fn a_small_ring_drops_the_oldest_output_and_says_how_much() {
        let f = fixture("ring", quick());
        let mut r = sh("head -c 100000 /dev/zero", 1);
        r.limits.ring = Some(1);
        let j = run(&f, &caller(1), r);
        let x = done(&f, j);
        assert_eq!(x.out_bytes, 100_000);
        let mut rd = f.table.attach(Actor::Local, j, 0).unwrap();
        assert_eq!(rd.dropped, 100_000 - FRAME_MAX as u64);
        assert_eq!(
            (rd.first, rd.end, rd.skipped),
            (rd.dropped, 100_000, rd.dropped)
        );
        let c = rd.read(usize::MAX);
        assert_eq!(c.len(), FRAME_MAX);
        assert!(c.closed);
        assert_eq!(rd.offset(), 100_000);
        let mut later = f.table.attach(Actor::Local, j, 99_990).unwrap();
        assert_eq!((later.skipped, later.read(100).len()), (0, 10));
    }

    #[test]
    fn input_reaches_stdin_and_a_full_buffer_is_busy() {
        let f = fixture("stdin", quick());
        let mut r = argv(&["/bin/cat"], 1);
        r.stdin = true;
        let j = run(&f, &caller(1), r);
        f.table.input(Actor::Local, j, b"hello ", false).unwrap();
        f.table.input(Actor::Local, j, b"world", true).unwrap();
        assert!(matches!(
            f.table.input(Actor::Local, j, b"late", false),
            Err(Error::Invalid(_))
        ));
        assert_eq!(done(&f, j).code, Some(0));
        assert_eq!(output(&f, j).0, "hello world");
        let mut r = sh("sleep 30", 2);
        r.stdin = true;
        let j = run(&f, &caller(1), r);
        f.table
            .input(Actor::Local, j, &vec![b'x'; INPUT_MAX], false)
            .unwrap();
        assert!(matches!(
            f.table
                .input(Actor::Local, j, &vec![b'y'; INPUT_MAX], false),
            Err(Error::Busy)
        ));
        f.table.kill(Actor::Local, j).unwrap();
        done(&f, j);
        let j = run(&f, &caller(1), argv(&["/bin/sleep", "30"], 3));
        assert!(matches!(
            f.table.input(Actor::Local, j, b"x", false),
            Err(Error::Invalid(_))
        ));
        f.table.kill(Actor::Local, j).unwrap();
        done(&f, j);
    }

    #[test]
    fn kill_escalates_past_ignored_signals_and_takes_the_whole_group() {
        let f = fixture("kill", quick());
        let j = run(
            &f,
            &caller(1),
            sh("trap '' INT TERM; sleep 100 & echo $!; wait", 1),
        );
        let grand: u32 = first_line(&f, j).parse().unwrap();
        let pid = f.table.jobs(Actor::Local, false)[0].pid.unwrap();
        assert!(!gone_now(grand) && !gone_now(pid));
        let t = Instant::now();
        f.table.kill(Actor::Local, j).unwrap();
        let x = done(&f, j);
        assert!(
            t.elapsed() >= Duration::from_millis(350),
            "INT and TERM were ignored for a while"
        );
        assert_eq!(
            (x.reason, x.signal),
            (ExitReason::Killed, Some(libc::SIGKILL))
        );
        assert!(gone(pid) && gone(grand), "a process survived the kill");
    }

    fn gone_now(pid: u32) -> bool {
        !Group::from_pid(pid, false).unwrap().alive()
    }

    #[test]
    fn a_signal_reaches_the_job_and_ends_it_as_killed() {
        let f = fixture("signal", quick());
        let j = run(&f, &caller(1), argv(&["/bin/sleep", "30"], 1));
        f.table.signal(Actor::Local, j, Sig::Usr1).unwrap();
        let x = done(&f, j);
        assert_eq!(
            (x.signal, x.reason),
            (Some(libc::SIGUSR1), ExitReason::Killed)
        );
        assert!(matches!(
            f.table.signal(Actor::Local, j, Sig::Term),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn the_wall_limit_ends_a_job() {
        let f = fixture(
            "wall",
            Limits {
                wall: Some(Duration::from_secs(3600)),
                ..quick()
            },
        );
        let mut r = argv(&["/bin/sleep", "30"], 1);
        r.limits.wall = Some(Duration::from_millis(300));
        let t = Instant::now();
        let j = run(&f, &caller(1), r);
        let x = done(&f, j);
        assert_eq!(x.reason, ExitReason::Wall);
        assert!(t.elapsed() >= Duration::from_millis(300));
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_cpu_limit_ends_a_busy_job() {
        let f = fixture("cpu", quick());
        let mut r = sh("while :; do :; done", 1);
        r.limits.cpu = Some(Duration::from_secs(1));
        let j = run(&f, &caller(1), r);
        let x = done(&f, j);
        assert_eq!(x.reason, ExitReason::Cpu);
    }

    #[test]
    fn an_outside_kill_under_a_cpu_limit_is_a_kill_not_the_limit() {
        let f = fixture("oom", quick());
        let mut r = sh("kill -9 $$", 1);
        r.limits.cpu = Some(Duration::from_secs(30));
        let j = run(&f, &caller(1), r);
        let x = done(&f, j);
        assert_eq!(
            (x.signal, x.reason),
            (Some(libc::SIGKILL), ExitReason::Killed)
        );
    }

    #[test]
    fn a_wall_limit_past_any_clock_does_not_panic() {
        let f = fixture(
            "wallmax",
            Limits {
                wall: Some(Duration::MAX),
                ..quick()
            },
        );
        let j = run(&f, &caller(1), argv(&["/usr/bin/true"], 1));
        assert_eq!(done(&f, j).reason, ExitReason::Normal);
    }

    #[test]
    fn a_revoked_caller_needs_admitting_again_before_it_spawns() {
        let f = fixture("revoked", quick());
        let a = caller(1);
        f.table.kill_caller(&a.key, &a.name);
        assert!(matches!(
            f.table.spawn(&a, argv(&["/usr/bin/true"], 1), &grant()),
            Err(Error::Denied(_))
        ));
        // a revocation that lands after the caller passed its own checks is caught under the lock
        let gate =
            f.table
                .spawn_checked(&a, argv(&["/usr/bin/true"], 2), &grant(), &|| false, true);
        assert!(matches!(gate, Err(Error::Denied(_))));
        assert!(f.table.jobs(Actor::Local, false).is_empty());
        let j = f
            .table
            .spawn_checked(&a, argv(&["/usr/bin/true"], 3), &grant(), &|| true, true)
            .unwrap()
            .job;
        done(&f, j);
        run(&f, &a, argv(&["/usr/bin/true"], 4));
    }

    #[test]
    fn a_process_that_left_the_jobs_group_ends_with_the_job() {
        let f = fixture("escape", quick());
        let script = "my $p = fork; if (!$p) { POSIX::setsid(); exec 'sleep', '100' } $| = 1; print qq($p\n); sleep 100";
        let j = run(
            &f,
            &caller(1),
            argv(&["/usr/bin/perl", "-MPOSIX", "-e", script], 1),
        );
        let escaped: u32 = first_line(&f, j).parse().unwrap();
        let t = Instant::now();
        while f.table.tracked(j) == 0 {
            assert!(t.elapsed() < LONG, "the escaped process was never seen");
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!gone_now(escaped));
        f.table.kill(Actor::Local, j).unwrap();
        done(&f, j);
        assert!(gone(escaped), "pid {escaped} outlived its job");
    }

    #[test]
    fn a_process_that_left_the_group_just_before_the_kill_ends_with_the_job() {
        let f = fixture("escape-late", quick());
        // the fork comes after the first look at the tree, and the parent dies on the first signal
        let script = "select(undef, undef, undef, 0.3); my $p = fork; if (!$p) { POSIX::setsid(); exec 'sleep', '100' } $| = 1; print qq($p\n); sleep 100";
        for (n, revoke) in [(1u8, false), (2, true)] {
            let c = caller(n);
            let j = run(&f, &c, argv(&["/usr/bin/perl", "-MPOSIX", "-e", script], n));
            let escaped: u32 = first_line(&f, j).parse().unwrap();
            assert!(!gone_now(escaped));
            if revoke {
                f.table.kill_caller(&c.key, &c.name);
            } else {
                f.table.kill(Actor::Local, j).unwrap();
            }
            done(&f, j);
            assert!(
                gone(escaped),
                "pid {escaped} outlived its job (revoke {revoke})"
            );
        }
    }

    #[test]
    fn callers_reach_only_their_own_jobs() {
        let f = fixture("actor", quick());
        let (a, b) = (caller(1), caller(2));
        let j = run(&f, &a, argv(&["/bin/sleep", "30"], 1));
        let them = Actor::Caller(b.key);
        assert!(matches!(f.table.attach(them, j, 0), Err(Error::NotFound)));
        assert!(matches!(
            f.table.signal(them, j, Sig::Kill),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            f.table.input(them, j, b"x", true),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            f.table.wait(them, j, Duration::ZERO),
            Err(Error::NotFound)
        ));
        assert!(matches!(f.table.forget(them, j), Err(Error::NotFound)));
        assert!(f.table.jobs(them, true).is_empty());
        assert_eq!(f.table.jobs(Actor::Caller(a.key), true).len(), 1);
        assert!(matches!(
            f.table.forget(Actor::Caller(a.key), j),
            Err(Error::Busy)
        ));
        assert_eq!(
            f.table
                .wait(Actor::Caller(a.key), j, Duration::from_millis(10))
                .unwrap(),
            None
        );
        f.table.kill(Actor::Caller(a.key), j).unwrap();
        done(&f, j);
        f.table.forget(Actor::Caller(a.key), j).unwrap();
        assert!(matches!(
            f.table.attach(Actor::Local, j, 0),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn revoking_a_caller_ends_only_its_jobs() {
        let f = fixture("revoke", quick());
        let (a, b) = (caller(1), caller(2));
        let ja = run(&f, &a, sh("trap '' INT; sleep 30", 1));
        let jb = run(&f, &b, argv(&["/bin/sleep", "30"], 1));
        assert_eq!(f.table.kill_caller(&a.key, &a.name), 1);
        assert_eq!(done(&f, ja).reason, ExitReason::CallerRevoked);
        assert_eq!(
            f.table
                .wait(Actor::Local, jb, Duration::from_millis(50))
                .unwrap(),
            None
        );
        f.table.kill(Actor::Local, jb).unwrap();
        assert_eq!(done(&f, jb).reason, ExitReason::Killed);
    }

    #[test]
    fn shutdown_ends_every_job_and_leaves_no_process_behind() {
        let f = fixture("shutdown", quick());
        let c = caller(1);
        let stubborn = run(&f, &c, sh("trap '' INT TERM; sleep 100 & echo $!; wait", 1));
        let grand: u32 = first_line(&f, stubborn).parse().unwrap();
        let plain = run(&f, &caller(2), argv(&["/bin/sleep", "100"], 1));
        let pids: Vec<u32> = f
            .table
            .jobs(Actor::Local, false)
            .iter()
            .map(|v| v.pid.unwrap())
            .collect();
        f.table.shutdown();
        for j in [stubborn, plain] {
            let JobState::Exited(x) = f
                .table
                .jobs(Actor::Local, false)
                .iter()
                .find(|v| v.job == j)
                .unwrap()
                .state
            else {
                panic!("shutdown returned with a job still running")
            };
            assert_eq!(x.reason, ExitReason::NodeQuit);
        }
        for p in pids.into_iter().chain([grand]) {
            assert!(gone(p), "pid {p} survived the shutdown");
        }
        assert!(matches!(
            f.table.spawn(&c, argv(&["/usr/bin/true"], 9), &grant()),
            Err(Error::Denied(_))
        ));
    }

    #[test]
    fn a_terminal_job_reads_input_and_follows_resizes() {
        let f = fixture("pty", quick());
        let mut r = sh("stty size; read a; stty size; echo got:$a", 1);
        r.stdin = true;
        r.pty = Some((24, 80));
        let j = run(&f, &caller(1), r);
        assert_eq!(first_line(&f, j), "24 80");
        f.table.resize(Actor::Local, j, 50, 132).unwrap();
        f.table.input(Actor::Local, j, b"abc\n", false).unwrap();
        assert_eq!(done(&f, j).code, Some(0));
        let mut rd = f.table.attach(Actor::Local, j, 0).unwrap();
        let c = rd.read(usize::MAX);
        assert!(c.frames.iter().all(|fr| fr.stream == Stream::Pty));
        let text = String::from_utf8_lossy(
            &c.frames
                .iter()
                .flat_map(|fr| fr.data.clone())
                .collect::<Vec<u8>>(),
        )
        .into_owned();
        assert!(text.contains("50 132"), "{text:?}");
        assert!(text.contains("got:abc"), "{text:?}");
        let plain = run(&f, &caller(1), argv(&["/bin/sleep", "30"], 2));
        assert!(matches!(
            f.table.resize(Actor::Local, plain, 10, 10),
            Err(Error::Invalid(_))
        ));
        f.table.kill(Actor::Local, plain).unwrap();
        done(&f, plain);
    }

    #[test]
    fn events_and_the_audit_log_follow_each_job() {
        let root = scratch("audit");
        let audit = Arc::new(Audit::open(&root.join("audit")).unwrap());
        let f = fixture_with("audited", quick(), Some(audit.clone()), POOL_MAX);
        let rx = f.table.subscribe();
        let mut r = argv(&["/bin/echo", "x"], 1);
        r.env = vec![("GH_TOKEN".into(), "hunter2".into())];
        let j = run(&f, &caller(1), r);
        let x = done(&f, j);
        let evs: Vec<JobEvent> = rx.try_iter().collect();
        assert!(matches!(evs[0], JobEvent::Started { job, .. } if job == j));
        assert_eq!(evs[1], JobEvent::Exited { job: j, exit: x });
        let log = audit.tail(10).unwrap();
        let kinds: Vec<Kind> = log.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![Kind::Spawn, Kind::Exit]);
        assert!(log.iter().all(|e| e.job == Some(audit::job_id(j))));
        assert_eq!(log[0].argv, vec!["/bin/echo", "x"]);
        assert_eq!(log[0].env_dropped, vec!["GH_TOKEN"]);
        assert_eq!(log[1].bytes_out, 2);
        assert_eq!(log[1].exit.as_ref().unwrap().reason, "normal");
        let text = std::fs::read_to_string(audit.path()).unwrap();
        assert!(!text.contains("hunter2"));
        drop(f);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_running_job_is_on_record_until_its_exit_is_logged() {
        let root = scratch("record");
        let audit = Arc::new(Audit::open(&root.join("audit")).unwrap());
        let f = fixture_with("recorded", quick(), Some(audit.clone()), POOL_MAX);
        let j = run(&f, &caller(1), sh("sleep 30", 1));
        let file = record::dir_of(&audit).join(format!("{}.job", audit::job_id(j)));
        let r: record::Record = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let pid = f.table.jobs(Actor::Local, false)[0].pid.unwrap();
        assert_eq!((r.job, r.pid, r.key), (j, pid, caller(1).key));
        assert_eq!(r.start, proc::start_time(pid));
        assert_eq!(r.node, Owner::me());
        f.table.kill(Actor::Local, j).unwrap();
        done(&f, j);
        assert!(!file.exists());
        drop(f);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_table_started_after_a_node_died_ends_that_nodes_jobs() {
        let root = scratch("crashed");
        let audit = Arc::new(Audit::open(&root.join("audit")).unwrap());
        let f = fixture_with("crashed", quick(), Some(audit.clone()), POOL_MAX);
        let j = run(&f, &caller(1), sh("sleep 30 & exec sleep 30", 1));
        let pid = f.table.jobs(Actor::Local, false)[0].pid.unwrap();
        let file = record::dir_of(&audit).join(format!("{}.job", audit::job_id(j)));
        let mut r: record::Record = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        r.node.start = Some(r.node.start.map_or(1, |s| s ^ 1));
        crate::config::write_private(
            file.parent().unwrap(),
            file.file_name().unwrap().to_str().unwrap(),
            &serde_json::to_vec(&r).unwrap(),
        )
        .unwrap();
        let again = fixture_with("restarted", quick(), Some(audit.clone()), POOL_MAX);
        let x = done(&f, j);
        assert_eq!(x.signal, Some(libc::SIGKILL));
        assert!(gone(pid));
        let crashed: Vec<_> = audit
            .tail(usize::MAX)
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.exit
                    .as_ref()
                    .is_some_and(|x| x.reason == record::NODE_CRASH)
            })
            .collect();
        assert_eq!(crashed.len(), 1);
        assert_eq!(crashed[0].job, Some(audit::job_id(j)));
        drop((f, again));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::exec::spawn::ReqLimits;

    fn table(tag: &str) -> (Table, PathBuf) {
        let root = std::env::temp_dir().join(format!("proj-job-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = TableCfg::new(root.clone(), Limits::default(), None);
        cfg.home = None;
        (Table::new(cfg).unwrap(), root)
    }

    fn req(a: &[&str]) -> SpawnReq {
        SpawnReq {
            cmd: Cmd::Argv(a.iter().map(|s| (*s).to_owned()).collect()),
            cwd: Cwd::Project(String::new()),
            env: vec![],
            stdin: false,
            pty: None,
            limits: ReqLimits::default(),
            label: None,
            arg0: None,
            nonce: [1; 16],
        }
    }

    fn grant() -> Grant {
        let mut env = EnvPolicy::standard();
        env.pass.extend(["SYSTEMROOT".into(), "COMSPEC".into()]);
        Grant {
            env,
            ..Grant::default()
        }
    }

    #[test]
    fn pipes_only_and_unix_signals_are_unsupported() {
        let (t, root) = table("win");
        let c = Caller {
            key: [1; 32],
            name: "c".into(),
        };
        let mut r = req(&["cmd.exe", "/C", "exit 3"]);
        r.pty = Some((24, 80));
        assert!(matches!(
            t.spawn(&c, r, &grant()),
            Err(Error::Unsupported(_))
        ));
        let j = t
            .spawn(&c, req(&["cmd.exe", "/C", "exit 3"]), &grant())
            .unwrap()
            .job;
        let x = t
            .wait(Actor::Local, j, Duration::from_secs(20))
            .unwrap()
            .unwrap();
        assert_eq!((x.code, x.reason), (Some(3), ExitReason::Normal));
        let mut r = req(&["cmd.exe", "/C", "ping -n 30 127.0.0.1 >NUL"]);
        r.nonce = [2; 16];
        let j = t.spawn(&c, r, &grant()).unwrap().job;
        for s in [Sig::Hup, Sig::Quit, Sig::Usr1, Sig::Usr2] {
            assert!(matches!(
                t.signal(Actor::Local, j, s),
                Err(Error::Unsupported(_))
            ));
        }
        t.signal(Actor::Local, j, Sig::Term).unwrap();
        let x = t
            .wait(Actor::Local, j, Duration::from_secs(20))
            .unwrap()
            .unwrap();
        assert_eq!(x.reason, ExitReason::Killed);
        drop(t);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
