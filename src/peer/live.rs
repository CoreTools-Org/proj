// the peer node of a running `proj host` or `proj join`: started once the session is up, stopped before the
// session's engine is torn down. short-lived cli commands find it through the handles registered here

use super::{
    LiveNode, Node, NodeCfg, NodeEvent, RelayHost, SignalCfg, Timeouts,
    offers::claim_store,
    prompt::Prompts,
    services::{Services, ServicesCfg},
    types::Transport,
};
use crate::cloud::{
    Account,
    shared::{Keeper, KeeperEvent, KeyApprover, Shared, SharedStore},
};
use crate::crypto::{
    approvals::{Approvals, Standing, storable_name},
    trust::{Identity, PeerKey, hex, now_unix},
};
use crate::exec::{
    audit::Audit,
    job::{JobId, JobState, JobView},
    policy::{Admission, ApprovalsView, RosterMember, RosterView},
};
use crate::proto::{Name, hs::Ceiling, peer::Access};
use crate::remote::fleet::{self, Fleet, Poller};
use crate::tui::{RemoteCounts, UiBus, UiCmd};
use crossbeam_channel::{Receiver, Sender, bounded, never, select, tick};
use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// the keeper runs this often on its own, and this long after the machines online last changed
const KEEP_EVERY: Duration = Duration::from_secs(5 * 60);
const KEEP_SETTLE: Duration = Duration::from_secs(2);
// the machines are published again at the beacon cadence, so one going stale by age shows
const COUNT_EVERY: Duration = Duration::from_secs(15);
// the counts and this machine's job table are looked at this often; the rows are rebuilt only when they changed
const JOBS_EVERY: Duration = Duration::from_secs(1);
const PAUSE_STEP: Duration = Duration::from_millis(100);
const WAITING_NOTE: &str =
    "shared storage: waiting for a machine that holds the project key to share it with this one";
const CHECK_NOTE: &str = "shared storage: the project key could not be checked";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn lan_project(host: &PeerKey) -> String {
    format!("lan-{}", host.fpr_hex())
}

// a lan project has no server id: this machine names it by the host and a scope that tells the host's
// projects apart here, the folder on the host or the mount on a guest
pub fn lan_project_in(host: &PeerKey, scope: &str) -> String {
    let tail = hex(&blake3::hash(scope.as_bytes()).as_bytes()[..4]);
    format!("{}-{tail}", lan_project(host))
}

// what a session knows about its node before the node starts
#[derive(Clone)]
pub struct NodeSpec {
    pub project_id: String,
    pub transport: Transport,
    // this machine's name in handshakes
    pub name: Name,
    pub identity: Arc<Identity>,
    // the store as read in this project (see `cli::node_spec`), the one the session admits relay guests by
    pub approvals: Arc<Approvals>,
    // where jobs run: the project root on a host, the mount on a guest
    pub root: PathBuf,
    pub state: PathBuf,
    // where exec-policy.toml lives
    pub config: PathBuf,
    pub bus: Arc<UiBus>,
    // the proj account that signals a relay or cloud project; None on a lan
    pub account: Option<Account>,
    // a cloud-hosted project: this machine keeps its shared key, through the same account
    pub keeper: bool,
    // the lan host's listener, where a guest reaches the host's own node
    pub host_addr: Option<std::net::SocketAddr>,
    // a relay guest's host as it pinned it; see `NodeCfg::relay_host`
    pub relay_host: Option<Arc<dyn RelayHost>>,
}

// the services admit a relay guest's pinned host as its node does, up to the ceiling it has at each request
struct HostTrust {
    approvals: Arc<Approvals>,
    host: Arc<dyn RelayHost>,
}

impl ApprovalsView for HostTrust {
    fn admission(&self, key: &PeerKey) -> Admission {
        match self.approvals.admission(key) {
            Admission::Unknown if self.host.is(key) => self
                .host
                .ceiling()
                .map_or(Admission::Unknown, Admission::Approved),
            a => a,
        }
    }
}

// the node's roster as the exec policy reads it
#[derive(Default)]
struct NodeRoster(OnceLock<Weak<Node>>);

fn access_ceiling(a: Access) -> Ceiling {
    match a {
        Access::Viewer => Ceiling::Viewer,
        Access::Editor | Access::Owner => Ceiling::Editor,
    }
}

impl RosterView for NodeRoster {
    fn member(&self, key: &PeerKey) -> Option<RosterMember> {
        let node = self.0.get()?.upgrade()?;
        node.roster()
            .into_iter()
            .find(|e| e.key == *key)
            .map(|e| RosterMember {
                role: access_ceiling(e.role),
                ephemeral: e.ephemeral,
                scoped: e.scoped,
            })
    }
}

// an unapproved machine gets the shared key once both users compared the code of a first-contact session,
// which the node records in the approvals store; a machine that is not online cannot be asked now
struct NodeApprover {
    node: Weak<Node>,
    approvals: Arc<Approvals>,
}

impl KeyApprover for NodeApprover {
    fn approve(&self, who: &PeerKey, _name: &Name) -> bool {
        let Some(node) = self.node.upgrade() else {
            return false;
        };
        if !online(&node.presence(), who) {
            return false;
        }
        let _ = node.connect_auto(who);
        matches!(self.approvals.standing(who), Standing::Approved(_))
    }
}

fn online(nodes: &[LiveNode], who: &PeerKey) -> bool {
    nodes.iter().any(|n| !n.this && PeerKey(n.view.key) == *who)
}

// what the control socket of a running session can reach
pub struct NodeHandle {
    node: Arc<Node>,
    services: Arc<Services>,
    keeper: Option<Arc<Mutex<Keeper>>>,
    shared: Option<Arc<Shared>>,
    approvals: Arc<Approvals>,
    project_id: String,
    root: PathBuf,
    transport: Transport,
    ended: AtomicBool,
}

impl NodeHandle {
    // the server ended this node for good, as when another node of this machine took its place
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    pub fn node(&self) -> &Arc<Node> {
        &self.node
    }

    pub fn services(&self) -> &Arc<Services> {
        &self.services
    }

    // the shared key keeper of a cloud-hosted project; a tick may wait on a code compare
    pub fn keeper(&self) -> Option<&Arc<Mutex<Keeper>>> {
        self.keeper.as_ref()
    }

    // the cloud shared storage of a cloud-hosted project, usable while the keeper runs
    pub fn shared(&self) -> Option<&Arc<Shared>> {
        self.shared.as_ref()
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    // the approvals store as this node reads it: for its own project, or the lan trust on a lan
    pub fn approvals(&self) -> &Arc<Approvals> {
        &self.approvals
    }

    // the project root on a host, the mount on a guest
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }
}

static HANDLES: Mutex<Vec<Arc<NodeHandle>>> = Mutex::new(Vec::new());

// the nodes running in this process
pub fn handles() -> Vec<Arc<NodeHandle>> {
    lock(&HANDLES).clone()
}

// a running node, stopped by `stop` or when dropped
pub struct NodeRun {
    handle: Arc<NodeHandle>,
    prompts: Arc<Prompts>,
    bus: Arc<UiBus>,
    stop: Option<Sender<()>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    poller: Option<Poller>,
}

impl NodeRun {
    pub fn start(spec: NodeSpec, signal: SignalCfg) -> io::Result<NodeRun> {
        let store = spec
            .account
            .as_ref()
            .filter(|_| spec.keeper)
            .map(|a| Arc::new(a.api()) as Arc<dyn SharedStore>);
        Self::start_with(spec, signal, store)
    }

    // `store` reaches the shared storage of a cloud-hosted project; None keeps no shared key
    pub(crate) fn start_with(
        spec: NodeSpec,
        signal: SignalCfg,
        store: Option<Arc<dyn SharedStore>>,
    ) -> io::Result<NodeRun> {
        let prompts = Prompts::new(spec.bus.clone());
        let approvals = spec.approvals.clone();
        let audit = Arc::new(Audit::open(&spec.state.join("audit"))?);
        claim_store(&spec.state, &spec.project_id, spec.transport)?;
        let roster = Arc::new(NodeRoster::default());
        let deny_in = approvals.clone();
        let on_deny = Arc::new(move |k: &PeerKey| {
            let name = match deny_in.standing(k) {
                Standing::Approved(a) => a.name,
                _ => storable_name(
                    &Name::new(&k.fpr_hex()).expect("hex digits are a valid name"),
                    k,
                ),
            };
            let _ = deny_in.deny(k, name, now_unix());
        });
        let relay_host = spec
            .relay_host
            .filter(|_| spec.transport == Transport::Relay);
        let approvals_view: Arc<dyn ApprovalsView + Send + Sync> = match &relay_host {
            Some(h) => Arc::new(HostTrust {
                approvals: approvals.clone(),
                host: h.clone(),
            }),
            None => approvals.clone(),
        };
        let services = Services::new(ServicesCfg {
            state: spec.state.clone(),
            config: spec.config.clone(),
            root: spec.root.clone(),
            project: spec.project_id.clone(),
            key: spec.identity.id(),
            transport: spec.transport,
            prompter: prompts.clone(),
            approvals: approvals_view,
            roster: roster.clone(),
            audit,
            on_deny,
            clock: None,
            load: None,
            downloads: None,
        })?;
        let node = Node::start(NodeCfg {
            project_id: spec.project_id.clone(),
            transport: spec.transport,
            signal,
            name: spec.name.clone(),
            identity: spec.identity.clone(),
            approvals: approvals.clone(),
            services: services.clone(),
            verifier: prompts.clone(),
            timeouts: Timeouts::default(),
            relay_host,
        });
        let node = match node {
            Ok(n) => Arc::new(n),
            Err(e) => {
                prompts.close();
                services.shutdown();
                return Err(e);
            }
        };
        let _ = roster.0.set(Arc::downgrade(&node));
        let events = node.subscribe();
        let stopping = Arc::new(AtomicBool::new(false));
        let (shared, keeper) = match store {
            Some(store) => {
                let flag = stopping.clone();
                let pause: crate::cloud::shared::Pause = Arc::new(move |d: Duration| {
                    let until = Instant::now() + d;
                    while !flag.load(Ordering::Acquire) && Instant::now() < until {
                        thread::sleep(
                            PAUSE_STEP.min(until.saturating_duration_since(Instant::now())),
                        );
                    }
                });
                let shared = Arc::new(
                    Shared::new(
                        store,
                        &spec.project_id,
                        spec.identity.clone(),
                        approvals.clone(),
                        spec.state.join("shared-spool"),
                    )
                    .with_pause(pause),
                );
                let approver = Arc::new(NodeApprover {
                    node: Arc::downgrade(&node),
                    approvals: approvals.clone(),
                });
                let keeper = Arc::new(Mutex::new(Keeper::new(shared.clone(), approver)));
                (Some(shared), Some(keeper))
            }
            None => (None, None),
        };
        let handle = Arc::new(NodeHandle {
            node,
            services,
            keeper,
            shared,
            approvals: approvals.clone(),
            project_id: spec.project_id,
            root: spec.root,
            transport: spec.transport,
            ended: AtomicBool::new(false),
        });
        let (stop_tx, stop_rx) = bounded(1);
        let mut w = Worker {
            handle: handle.clone(),
            bus: spec.bus.clone(),
            approvals: approvals.clone(),
            stop: stop_rx,
            events,
            counts: RemoteCounts::default(),
            fleet: None,
            keep_at: handle.keeper.as_ref().map(|_| Instant::now()),
            online: BTreeSet::new(),
            needs: HashMap::new(),
            jobs_seen: Vec::new(),
        };
        let worker = match thread::Builder::new()
            .name("proj-peer-live".into())
            .spawn(move || w.run())
        {
            Ok(w) => w,
            Err(e) => {
                prompts.close();
                handle.node.stop();
                handle.services.shutdown();
                return Err(e);
            }
        };
        let poller = match Poller::start(handle.clone(), approvals.clone(), spec.bus.clone()) {
            Ok(p) => p,
            Err(e) => {
                let _ = stop_tx.send(());
                let _ = worker.join();
                prompts.close();
                handle.node.stop();
                handle.services.shutdown();
                return Err(e);
            }
        };
        lock(&HANDLES).push(handle.clone());
        Ok(NodeRun {
            handle,
            prompts,
            bus: spec.bus,
            stop: Some(stop_tx),
            stopping,
            worker: Some(worker),
            poller: Some(poller),
        })
    }

    pub fn handle(&self) -> &Arc<NodeHandle> {
        &self.handle
    }

    // true when the command answered one of the node's prompts
    pub fn answer(&self, c: &UiCmd) -> bool {
        self.prompts.answer(c)
    }

    // prompts end unanswered, the node and its sessions stop, then the services kill their jobs and clean up
    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        let Some(stop) = self.stop.take() else {
            return;
        };
        self.stopping.store(true, Ordering::Release);
        self.prompts.close();
        let _ = stop.send(());
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        // the poller may sit in a dial to a machine that never answers; the node's stop is what ends it
        if let Some(p) = &self.poller {
            p.cancel();
        }
        lock(&HANDLES).retain(|h| !Arc::ptr_eq(h, &self.handle));
        self.handle.node.stop();
        if let Some(mut p) = self.poller.take() {
            p.stop();
        }
        self.handle.services.shutdown();
        self.bus.update(|s| {
            s.exec_asks.clear();
            s.peer_asks.clear();
            s.remote = RemoteCounts::default();
            s.fleet = Fleet::default();
        });
    }
}

impl Drop for NodeRun {
    fn drop(&mut self) {
        self.halt();
    }
}

struct Worker {
    handle: Arc<NodeHandle>,
    bus: Arc<UiBus>,
    approvals: Arc<Approvals>,
    stop: Receiver<()>,
    events: Receiver<NodeEvent>,
    counts: RemoteCounts,
    // the machines and this machine's jobs as last published
    fleet: Option<Fleet>,
    // when the keeper runs next; None without a keeper
    keep_at: Option<Instant>,
    online: BTreeSet<[u8; 32]>,
    // machines that need a code compare before they get the shared key, retried when they come online
    needs: HashMap<PeerKey, Name>,
    // this machine's jobs as last counted
    jobs_seen: Vec<JobMark>,
}

// what a job row shows that can change while the job lives
type JobMark = (JobId, JobState, u64);

fn job_marks(jobs: &[JobView]) -> Vec<JobMark> {
    jobs.iter().map(|j| (j.job, j.state, j.out_end)).collect()
}

// the keeper's next run: its usual interval, or sooner when a rotation it owes asks to be retried
fn next_keep(now: Instant, retry: Option<Duration>) -> Instant {
    now + retry.map_or(KEEP_EVERY, |r| r.min(KEEP_EVERY))
}

impl Worker {
    fn run(&mut self) {
        let full = tick(COUNT_EVERY);
        let jobs = tick(JOBS_EVERY);
        self.count();
        self.publish();
        loop {
            let keep = match self.keep_at {
                Some(at) => crossbeam_channel::at(at),
                None => never(),
            };
            let events = self.events.clone();
            select! {
                recv(self.stop) -> _ => return,
                recv(events) -> ev => match ev {
                    Ok(ev) => self.on_event(ev),
                    Err(_) => self.events = never(),
                },
                recv(full) -> _ => {
                    self.count();
                    self.publish();
                }
                recv(jobs) -> _ => {
                    if self.count() {
                        self.publish();
                    }
                }
                recv(keep) -> _ => self.keep(),
            }
        }
    }

    fn soon(&mut self, after: Duration) {
        if let Some(at) = self.keep_at.as_mut() {
            *at = (*at).min(Instant::now() + after);
        }
    }

    fn on_event(&mut self, ev: NodeEvent) {
        match ev {
            NodeEvent::Roster => {
                self.publish();
                self.soon(KEEP_SETTLE);
            }
            NodeEvent::Presence => {
                self.publish();
                let nodes = self.handle.node.presence();
                let now: BTreeSet<[u8; 32]> = nodes
                    .iter()
                    .filter(|n| !n.this)
                    .map(|n| n.view.key)
                    .collect();
                if now != self.online {
                    self.online = now;
                    self.soon(KEEP_SETTLE);
                }
            }
            NodeEvent::SharedRotate { project } => {
                if project == self.handle.project_id {
                    self.soon(Duration::ZERO);
                }
            }
            NodeEvent::Online(_) => {}
            NodeEvent::Fatal(why) => {
                self.handle.ended.store(true, Ordering::Release);
                self.bus.update(|s| s.alert(format!("peer node: {why}")));
            }
        }
    }

    // the machines and this machine's jobs, to the console, when they changed
    fn publish(&mut self) {
        let (machines, here) = fleet::here(&fleet::ctx_of(&self.handle, self.approvals.clone()));
        let same = self
            .fleet
            .as_ref()
            .is_some_and(|f| f.machines == machines && f.here == here);
        if same {
            return;
        }
        self.bus.update(|s| {
            s.fleet.live = true;
            s.fleet.machines = machines.clone();
            s.fleet.here = here.clone();
        });
        self.fleet = Some(Fleet {
            live: true,
            machines,
            here,
            ..Fleet::default()
        });
    }

    // true when this machine's job table changed since it was last counted
    fn count(&mut self) -> bool {
        let views = self.handle.services.local_jobs();
        let marks = job_marks(&views);
        let changed = marks != self.jobs_seen;
        self.jobs_seen = marks;
        let jobs = views.iter().filter(|j| !j.state.finished()).count();
        let (incoming, outgoing) = self.handle.node.sessions();
        let c = RemoteCounts {
            jobs: u32::try_from(jobs).unwrap_or(u32::MAX),
            incoming: u32::try_from(incoming).unwrap_or(u32::MAX),
            outgoing: u32::try_from(outgoing).unwrap_or(u32::MAX),
        };
        if c != self.counts {
            self.counts = c;
            self.bus.update(|s| s.remote = c);
        }
        changed
    }

    // a machine waiting for the key that came online gets its code compare now, then the keeper runs again; one
    // whose compare was declined or let lapse waits until someone connects to it
    fn retry_needs(&mut self) -> bool {
        let node = &self.handle.node;
        let nodes = node.presence();
        let ready: Vec<PeerKey> = self
            .needs
            .keys()
            .filter(|k| online(&nodes, k) && !node.declined(k))
            .copied()
            .collect();
        let mut approved = false;
        for k in ready {
            let _ = self.handle.node.connect_auto(&k);
            if matches!(self.approvals.standing(&k), Standing::Approved(_)) {
                self.needs.remove(&k);
                approved = true;
            }
        }
        approved
    }

    fn keep(&mut self) {
        let Some(keeper) = self.handle.keeper.clone() else {
            self.keep_at = None;
            return;
        };
        let mut again = self.retry_needs();
        let mut retry = None;
        for _ in 0..2 {
            let (r, owed) = {
                let mut k = lock(&keeper);
                (k.tick(), k.retry_in())
            };
            retry = owed;
            self.report(r);
            if !again {
                break;
            }
            again = false;
        }
        self.keep_at = Some(next_keep(Instant::now(), retry));
    }

    fn note(&self, text: String) {
        self.bus.update(|s| s.alert(text));
    }

    fn report(&mut self, r: Result<Vec<KeeperEvent>, crate::cloud::shared::Error>) {
        let evs = match r {
            Ok(evs) => evs,
            Err(e) => {
                self.note(format!("{CHECK_NOTE}: {e}"));
                return;
            }
        };
        for ev in evs {
            match ev {
                KeeperEvent::Ready { .. } => {
                    // the key is here now: what said it was missing goes
                    let stale = |a: &String| a == WAITING_NOTE || a.starts_with(CHECK_NOTE);
                    self.bus.update(|s| s.alerts.retain(|a| !stale(a)));
                }
                KeeperEvent::Waiting => self.note(WAITING_NOTE.into()),
                KeeperEvent::Created { epoch } => {
                    self.note(format!("shared storage: created the project key (epoch {epoch})"))
                }
                KeeperEvent::Repaired { count } => {
                    self.note(format!("shared storage: shared the project key with {count} machines"))
                }
                KeeperEvent::Rotated { epoch, rewrapped } => self.note(format!(
                    "shared storage: rotated the project key to epoch {epoch}, {rewrapped} files moved onto it"
                )),
                KeeperEvent::NeedsApproval { who, name } => {
                    self.note(format!(
                        "shared storage: {} ({}) needs a code compare before it gets the project key; it is asked when both machines are online",
                        crate::tui::view::clean(name.as_str(), 40),
                        who.fpr_hex()
                    ));
                    self.needs.insert(who, name);
                }
                KeeperEvent::Refused { reason } => self.note(format!("shared storage: {reason}")),
            }
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    #[test]
    fn the_keeper_runs_again_at_the_retry_a_rotation_asks_for_and_otherwise_at_its_interval() {
        let now = Instant::now();
        assert_eq!(next_keep(now, None), now + KEEP_EVERY);
        let soon = Duration::from_secs(7);
        assert_eq!(next_keep(now, Some(soon)), now + soon);
        assert_eq!(next_keep(now, Some(KEEP_EVERY * 3)), now + KEEP_EVERY);
    }

    #[test]
    fn the_job_rows_are_rebuilt_only_when_a_job_starts_changes_state_or_writes() {
        use crate::exec::job::{Caller, ExitInfo, ExitReason};
        let view = |job, state, out_end| JobView {
            job,
            caller: Caller {
                key: [1; 32],
                name: "me".into(),
            },
            label: None,
            cmd: "make".into(),
            cwd: ".".into(),
            pid: Some(4),
            pty: false,
            state,
            started_ms: 1,
            out_end,
        };
        let running = JobState::Running;
        let a = job_marks(&[view(1, running, 10)]);
        assert_eq!(a, job_marks(&[view(1, running, 10)]));
        assert_ne!(a, job_marks(&[view(1, running, 11)]), "output grew");
        assert_ne!(a, job_marks(&[view(1, running, 10), view(2, running, 0)]));
        assert_ne!(a, job_marks(&[]));
        let x = ExitInfo {
            code: Some(0),
            signal: None,
            reason: ExitReason::Normal,
            started_ms: 1,
            ended_ms: 2,
            out_bytes: 10,
        };
        let ended = job_marks(&[view(1, JobState::Exited(x), 10)]);
        assert_ne!(a, ended, "the job ended");
    }

    #[test]
    fn lan_projects_of_one_host_get_their_own_ids_and_stores() {
        let host = PeerKey([4; 32]);
        let a = lan_project_in(&host, "/work/a");
        assert_eq!(a, lan_project_in(&host, "/work/a"));
        assert_ne!(a, lan_project_in(&host, "/work/b"));
        assert_ne!(a, lan_project_in(&PeerKey([5; 32]), "/work/a"));
        assert!(a.starts_with(&format!("{}-", lan_project(&host))));
        assert!(a.len() <= 64, "the id would be hashed into its store name");
    }

    use super::*;
    use crate::cloud::api::{
        KeysPost, KeysSaved, NewSharedObject, PartAck, SharedBody, SharedCreated, SharedError,
        SharedKeys, SharedList, SharedObject, SharedPatch, SharedSettings,
    };
    use crate::exec::policy::{Mode, PolicyStore};
    use crate::peer::{PeerError, SessionOffer, SigEvent, SigLimits, Signaller, types::Prompter};
    use crate::proto::{hs::Role, peer::Beacon};
    use crate::sys::ipc::PairStream;
    use std::{fs, sync::atomic::AtomicUsize};

    pub(crate) const WAIT: Duration = Duration::from_secs(20);

    // a private state dir removed when dropped
    pub(crate) struct Dir(pub(crate) PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn dir(tag: &str) -> Dir {
        Dir(crate::peer::tmp::tests::state(tag))
    }

    pub(crate) fn policy(config: &Path, mode: Mode) {
        PolicyStore::new(config)
            .edit(|p| {
                p.mode = mode;
                p.allow_root = true;
                p.prompt_timeout = Duration::from_secs(10);
                Ok(())
            })
            .unwrap();
    }

    // services the way a node runs them, over the state, config and root inside `d`
    pub(crate) fn services(
        d: &Dir,
        key: PeerKey,
        transport: Transport,
        prompter: Arc<dyn Prompter>,
        approvals: Arc<Approvals>,
        roster: Arc<dyn RosterView + Send + Sync>,
    ) -> Arc<Services> {
        let root = d.0.join("root");
        let _ = fs::create_dir(&root);
        Services::new(ServicesCfg {
            state: d.0.clone(),
            config: d.0.join("config"),
            root,
            project: "proj-test".into(),
            key,
            transport,
            prompter,
            approvals,
            roster,
            audit: Arc::new(Audit::open(&d.0.join("audit")).unwrap()),
            on_deny: Arc::new(|_: &PeerKey| {}),
            clock: None,
            load: None,
            downloads: Some(d.0.join("Downloads")),
        })
        .unwrap()
    }

    pub(crate) fn eventually(what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + WAIT;
        while !f() {
            assert!(Instant::now() < until, "timed out waiting: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    // a signaller the test drives by hand
    #[derive(Default)]
    struct HandSig {
        events: Mutex<Option<crossbeam_channel::Sender<SigEvent>>>,
    }

    impl HandSig {
        fn send(&self, ev: SigEvent) {
            if let Some(tx) = lock(&self.events).as_ref() {
                let _ = tx.send(ev);
            }
        }
    }

    impl Signaller for HandSig {
        fn start(&self, events: crossbeam_channel::Sender<SigEvent>) -> io::Result<()> {
            let _ = events.send(SigEvent::Online(true));
            let _ = events.send(SigEvent::Hello {
                machine: "me".into(),
                limits: SigLimits::default(),
            });
            *lock(&self.events) = Some(events);
            Ok(())
        }
        fn open(&self, _: &PeerKey, _: Duration) -> Result<SessionOffer, PeerError> {
            Err(PeerError::Offline("nobody here".into()))
        }
        fn stream(
            &self,
            _: &SessionOffer,
            _: crate::cloud::path::PathRole,
        ) -> io::Result<PairStream> {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
        fn close(&self, _: &str) {}
        fn beacon(&self, _: &Beacon) {}
        fn stop(&self) {
            *lock(&self.events) = None;
        }
    }

    fn refused() -> SharedError {
        SharedError::Forbidden("not in this test".into())
    }

    // counts the key refreshes a keeper tick starts with and refuses everything
    #[derive(Default)]
    struct CountingStore {
        keys: AtomicUsize,
    }

    impl SharedStore for CountingStore {
        fn server(&self) -> String {
            "proj.test".to_owned()
        }

        fn list(&self, _: &str) -> Result<SharedList, SharedError> {
            Err(refused())
        }
        fn create(&self, _: &str, _: &NewSharedObject) -> Result<SharedCreated, SharedError> {
            Err(refused())
        }
        fn put_part(&self, _: &str, _: &str, _: u32, _: &[u8]) -> Result<PartAck, SharedError> {
            Err(refused())
        }
        fn complete(&self, _: &str, _: &str, _: &str) -> Result<SharedObject, SharedError> {
            Err(refused())
        }
        fn body(&self, _: &str, _: &str, _: Option<(u64, u64)>) -> Result<SharedBody, SharedError> {
            Err(refused())
        }
        fn update(&self, _: &str, _: &str, _: &SharedPatch) -> Result<SharedObject, SharedError> {
            Err(refused())
        }
        fn delete(&self, _: &str, _: &str) -> Result<(), SharedError> {
            Err(refused())
        }
        fn keys(&self, _: &str) -> Result<SharedKeys, SharedError> {
            self.keys.fetch_add(1, Ordering::SeqCst);
            Err(refused())
        }
        fn save_keys(&self, _: &str, _: &KeysPost) -> Result<KeysSaved, SharedError> {
            Err(refused())
        }
        fn settings(&self, _: &str) -> Result<SharedSettings, SharedError> {
            Err(refused())
        }
        fn set_retention(&self, _: &str, _: &str) -> Result<String, SharedError> {
            Err(refused())
        }
    }

    fn spec(d: &Dir, bus: &Arc<UiBus>, id: &Arc<Identity>, transport: Transport) -> NodeSpec {
        policy(&d.0.join("config"), Mode::Off);
        NodeSpec {
            project_id: "p-test".into(),
            transport,
            name: Name::new("box").unwrap(),
            identity: id.clone(),
            approvals: Arc::new(Approvals::load(&d.0).unwrap()),
            root: {
                let r = d.0.join("root");
                let _ = fs::create_dir(&r);
                r
            },
            state: d.0.clone(),
            config: d.0.join("config"),
            bus: bus.clone(),
            account: None,
            keeper: transport == Transport::Cloud,
            host_addr: None,
            relay_host: None,
        }
    }

    fn seen(n: u8) -> crate::peer::NodeSeen {
        crate::peer::NodeSeen {
            machine: format!("m{n}"),
            view: crate::peer::lan::own_view(&PeerKey([n; 32]), &Name::new("x").unwrap(), None),
            age: None,
        }
    }

    #[test]
    fn the_keeper_runs_at_start_on_a_rotation_for_its_project_and_when_the_machines_online_change()
    {
        let d = dir("keeper");
        let (bus, _wake) = UiBus::new(Role::Guest);
        let id = Arc::new(Identity::generate().unwrap());
        let sig = Arc::new(HandSig::default());
        let store = Arc::new(CountingStore::default());
        let run = NodeRun::start_with(
            spec(&d, &bus, &id, Transport::Cloud),
            SignalCfg::With(sig.clone()),
            Some(store.clone()),
        )
        .unwrap();
        let ticks = || store.keys.load(Ordering::SeqCst);
        eventually("the tick at start", || ticks() == 1);
        assert!(run.handle().keeper().is_some() && run.handle().shared().is_some());
        eventually("the failed check to show", || {
            bus.read().alerts.iter().any(|a| a.starts_with(CHECK_NOTE))
        });

        sig.send(SigEvent::SharedRotate("p-test".into()));
        eventually("a tick on the rotation", || ticks() == 2);
        sig.send(SigEvent::SharedRotate("another".into()));
        // the same machines online, reported again, are no change
        sig.send(SigEvent::Presence(Vec::new()));
        sig.send(SigEvent::Presence(Vec::new()));
        thread::sleep(KEEP_SETTLE + Duration::from_millis(500));
        assert_eq!(
            ticks(),
            2,
            "another project's rotation and unchanged presence run nothing"
        );

        sig.send(SigEvent::Presence(vec![seen(9)]));
        sig.send(SigEvent::Presence(vec![seen(9)]));
        eventually("a tick after the machines online changed", || ticks() == 3);
        thread::sleep(KEEP_SETTLE + Duration::from_millis(500));
        assert_eq!(ticks(), 3, "one change, one tick");
        run.stop();
    }

    #[test]
    fn stopping_ends_the_node_and_its_services_and_unregisters_the_handle() {
        let d = dir("stop");
        let (bus, _wake) = UiBus::new(Role::Host);
        let id = Arc::new(Identity::generate().unwrap());
        let run = NodeRun::start(
            spec(&d, &bus, &id, Transport::Lan),
            SignalCfg::With(Arc::new(HandSig::default())),
        )
        .unwrap();
        let h = run.handle().clone();
        assert!(h.keeper().is_none(), "a lan node keeps no cloud key");
        assert!(handles().iter().any(|x| Arc::ptr_eq(x, &h)));
        run.stop();
        assert!(!handles().iter().any(|x| Arc::ptr_eq(x, &h)));
        let other = PeerKey([3; 32]);
        assert!(matches!(
            h.node().connect(&other),
            Err(PeerError::Offline(_))
        ));
        let caller = crate::peer::CallerInfo {
            key: other,
            name: Name::new("laptop").unwrap(),
            access: Access::Editor,
            ceiling: Ceiling::Editor,
            ephemeral: false,
            scoped: false,
            transport: Transport::Lan,
        };
        let req = crate::proto::peer::SpawnReq {
            cmd: crate::proto::peer::Cmd::Argv(vec!["true".into()]),
            cwd: crate::proto::peer::Cwd::Home,
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: crate::proto::peer::Limits::default(),
            label: None,
            nonce: [1; 16],
        };
        let r = h.services().handle(
            &caller,
            1,
            crate::proto::peer::PeerOp::Spawn(req),
            Arc::new(NullTx),
        );
        assert!(
            matches!(r, Some(Err(crate::proto::peer::PeerErr::Denied))),
            "the services refuse work once shut down: {r:?}"
        );
    }

    #[test]
    fn the_node_publishes_its_machines_and_this_machines_jobs_to_the_console_and_clears_them_at_stop()
     {
        use crate::proto::{
            RelPath,
            peer::{Cmd, Cwd, Limits, SpawnReq},
        };
        let d = dir("fleet");
        let (bus, _wake) = UiBus::new(Role::Host);
        let id = Arc::new(Identity::generate().unwrap());
        let sig = Arc::new(HandSig::default());
        let run = NodeRun::start(
            spec(&d, &bus, &id, Transport::Lan),
            SignalCfg::With(sig.clone()),
        )
        .unwrap();
        eventually("the node to publish", || bus.read().fleet.live);
        assert!(bus.read().fleet.here.is_empty());

        sig.send(SigEvent::Presence(vec![seen(9)]));
        eventually("the machine online", || {
            bus.read()
                .fleet
                .machines
                .iter()
                .any(|m| m.machine_id == "m9" && m.online && m.key == [9; 32])
        });

        policy(&d.0.join("config"), Mode::AllowAll);
        let req = SpawnReq {
            cmd: Cmd::Argv(vec!["sleep".into(), "30".into()]),
            cwd: Cwd::Project(RelPath::root()),
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: Limits::default(),
            label: None,
            nonce: [2; 16],
        };
        let svc = run.handle().services().clone();
        let (job, _) = svc.spawn_local(&Name::new("box").unwrap(), req).unwrap();
        let state = |want: &'static str| {
            let bus = bus.clone();
            move || bus.read().fleet.here.iter().any(|j| j.state == want)
        };
        eventually("the job to show running", state("running"));
        svc.local_kill(job).unwrap();
        eventually("the job to show ended", state("exited"));
        let row = bus.read().fleet.here[0].clone();
        assert_eq!(
            row.caller,
            id.id().fpr_hex(),
            "the machine's own jobs carry its own key"
        );

        run.stop();
        assert_eq!(bus.read().fleet, crate::remote::fleet::Fleet::default());
    }

    // a signaller whose opens never answer until it is stopped
    #[derive(Default)]
    struct HangSig {
        events: Mutex<Option<crossbeam_channel::Sender<SigEvent>>>,
        dialing: AtomicBool,
        stopped: AtomicBool,
    }

    impl HangSig {
        fn send_presence(&self, seen: Vec<crate::peer::NodeSeen>) {
            if let Some(tx) = lock(&self.events).as_ref() {
                let _ = tx.send(SigEvent::Presence(seen));
            }
        }
    }

    impl Signaller for HangSig {
        fn start(&self, events: crossbeam_channel::Sender<SigEvent>) -> io::Result<()> {
            let _ = events.send(SigEvent::Online(true));
            let _ = events.send(SigEvent::Hello {
                machine: "me".into(),
                limits: SigLimits::default(),
            });
            *lock(&self.events) = Some(events);
            Ok(())
        }
        fn open(&self, _: &PeerKey, _: Duration) -> Result<SessionOffer, PeerError> {
            self.dialing.store(true, Ordering::SeqCst);
            let until = Instant::now() + Duration::from_secs(30);
            while !self.stopped.load(Ordering::SeqCst) && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            Err(PeerError::Offline("nobody answered".into()))
        }
        fn stream(
            &self,
            _: &SessionOffer,
            _: crate::cloud::path::PathRole,
        ) -> io::Result<PairStream> {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
        fn close(&self, _: &str) {}
        fn beacon(&self, _: &Beacon) {}
        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            *lock(&self.events) = None;
        }
    }

    #[test]
    fn stopping_does_not_wait_for_the_fleet_poll_to_dial_a_machine_that_never_answers() {
        use crate::crypto::approvals::{Approval, Via};
        let d = dir("fleet-hang");
        let (bus, _wake) = UiBus::new(Role::Host);
        let _front = bus.front();
        let id = Arc::new(Identity::generate().unwrap());
        let sp = spec(&d, &bus, &id, Transport::Lan);
        let other = Identity::generate().unwrap();
        sp.approvals
            .approve(Approval {
                key: other.id(),
                public: other.public.clone(),
                ceiling: Ceiling::Editor,
                name: Name::new("far").unwrap(),
                added_unix: now_unix(),
                via: Via::Local,
            })
            .unwrap();
        let sig = Arc::new(HangSig::default());
        let run = NodeRun::start(sp, SignalCfg::With(sig.clone())).unwrap();
        // the poll asks only a machine this one started jobs on
        run.handle().services().note_started_on(other.id());
        let view = crate::peer::lan::own_view(&other.id(), &Name::new("far").unwrap(), None);
        sig.send_presence(vec![crate::peer::NodeSeen {
            machine: "far".into(),
            view,
            age: None,
        }]);
        eventually("the poll to be dialing", || {
            sig.dialing.load(Ordering::SeqCst)
        });
        let t0 = Instant::now();
        run.stop();
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "stop took {:?} with a dial in progress",
            t0.elapsed()
        );
    }

    #[test]
    fn a_session_op_treats_only_a_machine_approved_for_its_own_project_as_approved() {
        use crate::crypto::approvals::{Approval, Via};
        let d = dir("ops-scope");
        let (bus, _wake) = UiBus::new(Role::Guest);
        let id = Arc::new(Identity::generate().unwrap());
        let mut sp = spec(&d, &bus, &id, Transport::Relay);
        let store = Approvals::load(&d.0).unwrap();
        sp.approvals = store.in_project("proj.test", "p-test");
        let run = NodeRun::start(sp, SignalCfg::With(Arc::new(HandSig::default()))).unwrap();
        let other = Identity::generate().unwrap();
        let approval = || Approval {
            key: other.id(),
            public: other.public.clone(),
            ceiling: Ceiling::Editor,
            name: Name::new("far").unwrap(),
            added_unix: now_unix(),
            via: Via::Sas,
        };
        store
            .in_project("proj.test", "another")
            .approve(approval())
            .unwrap();
        store.approve(approval()).unwrap();
        let far = LiveNode {
            machine: "far".into(),
            this: false,
            view: crate::peer::lan::own_view(&other.id(), &Name::new("far").unwrap(), None),
            age: None,
        };
        let ctx = crate::remote::ops::node_ctx(run.handle());
        assert!(
            !crate::remote::ops::approved(&ctx, &far),
            "approved for another project and the lan only"
        );
        store
            .in_project("proj.test", "p-test")
            .approve(approval())
            .unwrap();
        assert!(crate::remote::ops::approved(&ctx, &far));
        run.stop();
    }

    struct Pinned(crate::crypto::trust::PublicKeys, Mutex<Option<Ceiling>>);

    impl RelayHost for Pinned {
        fn keys(&self) -> &crate::crypto::trust::PublicKeys {
            &self.0
        }
        fn ceiling(&self) -> Option<Ceiling> {
            *lock(&self.1)
        }
    }

    #[test]
    fn the_services_admit_the_pinned_relay_host_while_its_pin_holds_and_until_it_is_denied() {
        let d = dir("host-trust");
        let approvals = Arc::new(Approvals::load(&d.0).unwrap());
        let (host, other) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let pin = Arc::new(Pinned(
            host.public.clone(),
            Mutex::new(Some(Ceiling::Editor)),
        ));
        let trust = HostTrust {
            approvals: approvals.clone(),
            host: pin.clone(),
        };
        assert_eq!(
            trust.admission(&host.id()),
            Admission::Approved(Ceiling::Editor)
        );
        assert_eq!(trust.admission(&other.id()), Admission::Unknown);
        *lock(&pin.1) = Some(Ceiling::Viewer);
        assert_eq!(
            trust.admission(&host.id()),
            Admission::Approved(Ceiling::Viewer),
            "a lowered ceiling applies to the next request"
        );
        *lock(&pin.1) = None;
        assert_eq!(
            trust.admission(&host.id()),
            Admission::Unknown,
            "a cleared pin admits nothing"
        );
        *lock(&pin.1) = Some(Ceiling::Editor);
        approvals
            .deny(&host.id(), Name::new("host").unwrap(), 1)
            .unwrap();
        assert_eq!(trust.admission(&host.id()), Admission::Denied);
    }

    struct NullTx;

    impl crate::peer::Tx for NullTx {
        fn send(&self, _: crate::proto::peer::PeerMsg) -> bool {
            false
        }
        fn chunk(&self, _: crate::proto::ReqId, _: u64, _: Vec<u8>, _: bool) -> bool {
            false
        }
    }
}
