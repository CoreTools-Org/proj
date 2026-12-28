pub mod client;
pub mod inventory;
pub mod lan;
pub mod live;
pub mod offers;
pub mod prompt;
pub mod seat;
pub mod server_sig;
pub mod services;
pub mod session;
pub mod splice;
pub mod tmp;
pub mod types;

// the peer node: signalling, end-to-end sessions between machines of one project, and the caller side of them.
// a target admits a caller only by its own approvals store; the signaller's roster can only remove keys or lower roles

pub use client::{JobOut, JobStream, PeerClient, Pull, PullBody, Spawned};
pub use session::PeerHello;
pub use types::{CallerInfo, ExecAsk, PeerVerify, Prompter, Transport, Tx, Verifier};

use crate::cloud::{Account, path::PathRole};
use crate::crypto::{
    approvals::{Approval, Approvals, Standing, Via, storable_name},
    noise::Established,
    trust::{Identity, PeerKey, PublicKeys, now_unix},
};
use crate::net::conn::CloseReason;
use crate::proto::{
    Msg, Name, ReqId,
    hs::{Ceiling, HsHello, HsMode, PairStep, Role},
    peer::{Access, Beacon, Caps, JobId, NodeView, PeerErr, PeerOp, PeerReply, SessionId},
};
use crate::sys::ipc::PairStream;
use client::{Caller, Dial};
use crossbeam_channel::{Receiver, Sender, bounded, never, select, unbounded};
use session::{Conn, Opening, PeerGate, Session, Side};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fmt, io,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// the dispatcher wakes for its next deadline, an event, a new session or a stop, and at least this often
const HEARTBEAT: Duration = Duration::from_secs(15);
// the server takes a beacon at most every 5 s and wants one at least every 15 s
const BEACON_MIN: Duration = Duration::from_secs(5);
const BEACON_EVERY: Duration = Duration::from_secs(15);
const DENY_POLL: Duration = Duration::from_secs(2);
// this long without the signalling channel and the roster is stale: callers are cut until a fresh one arrives
pub const CTL_GRACE: Duration = Duration::from_secs(60);
// a cached outgoing session with nothing in flight is closed after this long
const OUT_IDLE: Duration = Duration::from_secs(300);
// sessions per key in both directions, per caller and target, and in all; the server holds the first two too
const PEER_MAX: usize = 8;
const PAIR_MAX: usize = 2;
const ACTIVE_MAX: usize = 64;
const SUB_QUEUE: usize = 256;
// code compares with one machine open at once, each way; the ones this machine starts in an hour with one machine,
// and in all against a flood of distinct keys, of which this machine's own dials may take only a share
const INCOMING_OPEN_PER_PEER: usize = 1;
const OUTGOING_OPEN_MAX: usize = 1;
const OUTGOING_PER_PEER_HOUR: usize = 6;
const OUTGOING_PER_HOUR: usize = 60;
const OUTGOING_AUTO_HOUR: usize = OUTGOING_PER_HOUR * 4 / 5;
const HOUR: Duration = Duration::from_secs(3600);
// a machine that asked a dial which may not compare codes for a compare is not dialed by one again for this long
const UNPAIRED_FOR: Duration = Duration::from_secs(30);
const SLOT_POLL: Duration = Duration::from_millis(20);
// a machine can ask for a compare before the end of the one it just gave up was dealt with here
const COMPARE_ENDS: Duration = Duration::from_secs(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug)]
pub enum PeerError {
    // no session could be had: the target is not connected, the signalling is down or the path was lost
    Offline(String),
    // this machine or the target refused the other's key
    Denied(String),
    // the target lets this machine look, never execute
    Viewer,
    // the target's policy or limits said no
    Refused(PeerErr),
    NotFound,
    // the target failed to do what was asked
    Failed,
    // the target answered with keys other than the pinned or requested ones; nothing was changed
    KeyMismatch,
    // the key is not a machine of this project
    Unknown,
    Timeout,
    Protocol(String),
    // a dial that may not start a code compare met a machine that needs one
    Unpaired(String),
}

impl PeerError {
    // why a machine could not be reached, for callers that skip it: unpaired, offline, timeout, denied or error
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unpaired(_) => "unpaired",
            Self::Offline(_) => "offline",
            Self::Timeout => "timeout",
            Self::Denied(_) | Self::KeyMismatch | Self::Viewer => "denied",
            Self::Refused(_)
            | Self::NotFound
            | Self::Failed
            | Self::Unknown
            | Self::Protocol(_) => "error",
        }
    }
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline(why) => write!(f, "target offline: {why}"),
            Self::Denied(why) => write!(f, "denied: {why}"),
            Self::Viewer => f.write_str("this machine is a viewer there and cannot execute"),
            Self::Refused(PeerErr::Busy) => f.write_str("the target is busy"),
            Self::Refused(PeerErr::Limit) => f.write_str("refused by the target's limits"),
            Self::Refused(PeerErr::Unsupported) => f.write_str("the target does not support that"),
            Self::Refused(e) => write!(f, "refused by the target's policy ({e:?})"),
            Self::NotFound => f.write_str("not found on the target"),
            Self::Failed => f.write_str("the target failed to carry it out"),
            Self::KeyMismatch => f.write_str(
                "the target answered with a different key than the approved one; nothing was changed. \
                 check the machine, then `proj forget` it and compare codes again",
            ),
            Self::Unknown => f.write_str("that key is not a machine of this project"),
            Self::Timeout => f.write_str("the target did not answer in time"),
            Self::Protocol(why) => write!(f, "peer protocol error: {why}"),
            Self::Unpaired(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for PeerError {}

impl From<PeerErr> for PeerError {
    fn from(e: PeerErr) -> Self {
        match e {
            PeerErr::Denied => Self::Denied("the target refused the request".into()),
            PeerErr::Viewer => Self::Viewer,
            PeerErr::NotFound => Self::NotFound,
            PeerErr::Io => Self::Failed,
            PeerErr::Busy | PeerErr::Limit | PeerErr::Unsupported | PeerErr::Invalid => {
                Self::Refused(e)
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    // waiting for the signaller to set a session up
    pub open: Duration,
    pub handshake: Duration,
    // both users comparing a code
    pub verify: Duration,
    // a request without a wait of its own
    pub call: Duration,
    // nothing heard on a session for this long ends it
    pub idle: Duration,
    // a session with nothing to send pings this often
    pub ping: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            open: Duration::from_secs(10),
            handshake: Duration::from_secs(10),
            verify: Duration::from_secs(crate::proto::hs::PAIR_TIMEOUT_S),
            call: Duration::from_secs(30),
            idle: Duration::from_secs(45),
            ping: Duration::from_secs(15),
        }
    }
}

// what the node calls on the services behind it; `services::Services` is the real one
pub trait Handler: Send + Sync {
    // `None` when the handler answers later through `tx` itself
    fn handle(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        op: PeerOp,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>>;
    fn credit(&self, caller: &CallerInfo, job: JobId, bytes: u32);
    // a session ended: attachments go, jobs stay
    fn detach_caller(&self, caller: &CallerInfo);
    // the key lost its standing: its jobs are killed
    fn revoke_caller(&self, key: &PeerKey);
    // the keys, other than this machine's own, that own a job still running
    fn job_callers(&self) -> Vec<PeerKey> {
        Vec::new()
    }
    fn beacon(&self, seq: u64) -> Beacon;
    fn caps(&self) -> Caps;
}

impl Handler for services::Services {
    fn handle(
        &self,
        caller: &CallerInfo,
        id: ReqId,
        op: PeerOp,
        tx: Arc<dyn Tx>,
    ) -> Option<Result<PeerReply, PeerErr>> {
        services::Services::handle(self, caller, id, op, tx)
    }

    fn credit(&self, caller: &CallerInfo, job: JobId, bytes: u32) {
        services::Services::credit(self, caller, job, bytes)
    }

    fn detach_caller(&self, caller: &CallerInfo) {
        services::Services::detach_caller(self, caller)
    }

    fn revoke_caller(&self, key: &PeerKey) {
        services::Services::revoke_caller(self, key)
    }

    fn job_callers(&self) -> Vec<PeerKey> {
        services::Services::job_callers(self)
    }

    fn beacon(&self, seq: u64) -> Beacon {
        services::Services::beacon(self, seq)
    }

    fn caps(&self) -> Caps {
        services::Services::caps(self)
    }
}

// one session as the signalling plane set it up, from this machine's side
#[derive(Clone, Debug)]
pub struct SessionOffer {
    // the signaller's name for the session
    pub id: String,
    pub session: SessionId,
    pub secret: [u8; 32],
    pub stun: Vec<String>,
    // the other machine, as the signaller names it; the handshake proves it
    pub peer: PeerKey,
    pub machine: String,
    pub name: Name,
    pub role: Access,
    // the target's keys as the signaller states them; advisory only
    pub peer_keys: Option<PublicKeys>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RosterEntry {
    pub key: PeerKey,
    pub machine: String,
    pub name: Name,
    pub role: Access,
    pub ephemeral: bool,
    pub scoped: bool,
}

// a node the signaller reports online; `age` is how old its beacon was when reported
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSeen {
    pub machine: String,
    pub view: NodeView,
    pub age: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigLimits {
    pub peer_max: usize,
    pub pair_max: usize,
    pub stale_after: Duration,
}

impl Default for SigLimits {
    fn default() -> Self {
        Self {
            peer_max: PEER_MAX,
            pair_max: PAIR_MAX,
            stale_after: Duration::from_secs(45),
        }
    }
}

#[derive(Debug)]
pub enum SigEvent {
    Online(bool),
    Hello {
        machine: String,
        limits: SigLimits,
    },
    Roster(Vec<RosterEntry>),
    Presence(Vec<NodeSeen>),
    Upsert(NodeSeen),
    Leave(String),
    Beacon {
        machine: String,
        beacon: Beacon,
        stale: bool,
    },
    // another machine opens a session to this one
    Offer(SessionOffer),
    Closed {
        session: String,
        reason: String,
    },
    SharedRotate(String),
    // the signalling ended for good
    Fatal(String),
}

// the signalling plane of a project: the proj server for relay and cloud projects, the lan host later
pub trait Signaller: Send + Sync {
    // starts delivering events, in order
    fn start(&self, events: Sender<SigEvent>) -> io::Result<()>;
    // asks for a session with `to`; the answer names the session and its path secret
    fn open(&self, to: &PeerKey, wait: Duration) -> Result<SessionOffer, PeerError>;
    // one side's byte stream for a session; the carriers and the direct upgrade run under it
    fn stream(&self, offer: &SessionOffer, role: PathRole) -> io::Result<PairStream>;
    // the session is over or refused; the other party hears of it
    fn close(&self, session: &str);
    // advisory: dropped while offline
    fn beacon(&self, b: &Beacon);
    fn stop(&self);

    // the role in the target's handshake hello: a peer's, or a lan host's own when its listener takes the session
    fn answers_as(&self, offer: &SessionOffer) -> Role {
        let _ = offer;
        Role::Peer
    }

    // whether the other machines reach this one through this signaller; None while that cannot be told
    fn holds_place(&self) -> Option<bool> {
        None
    }

    // takes the place back from another session of this machine; true when that took a new connection
    fn regain(&self) -> bool {
        false
    }

    // how often its connection was made; each may have cost another session of this machine the place
    fn joins(&self) -> u64 {
        0
    }
}

#[derive(Clone)]
pub enum SignalCfg {
    // the proj server's peers channel, for relay and cloud projects
    Server(Account),
    // a signaller the owner provides, as the lan host's will be
    With(Arc<dyn Signaller>),
}

// the host of a relay project as this guest pinned it, by a code compare or `proj trust pin-host`; asked at every
// decision, so a cleared pin or a changed exec policy takes effect at once
pub trait RelayHost: Send + Sync {
    // the keys the session was joined with
    fn keys(&self) -> &PublicKeys;
    // what the host may do here without an approval; None while the pin no longer holds exactly `keys`
    fn ceiling(&self) -> Option<Ceiling>;

    fn is(&self, key: &PeerKey) -> bool {
        self.keys().id() == *key
    }
}

pub struct NodeCfg {
    pub project_id: String,
    pub transport: Transport,
    pub signal: SignalCfg,
    // this machine's name in handshakes
    pub name: Name,
    pub identity: Arc<Identity>,
    // the store as read in this node's project: every decision of the node uses it
    pub approvals: Arc<Approvals>,
    pub services: Arc<dyn Handler>,
    pub verifier: Arc<dyn Verifier>,
    pub timeouts: Timeouts,
    // a relay guest's pinned host: a resumed session proving exactly these keys needs no code compare
    pub relay_host: Option<Arc<dyn RelayHost>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeEvent {
    Online(bool),
    Roster,
    Presence,
    // an editor node should start a new shared key epoch
    SharedRotate { project: String },
    Fatal(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveNode {
    pub machine: String,
    // this machine itself
    pub this: bool,
    pub view: NodeView,
    pub age: Option<Duration>,
}

// the name this machine approved the key under, else the one the roster gave, which the server chose
fn local_name(standing: &Standing, roster: &Name) -> (Name, bool) {
    match standing {
        Standing::Approved(a) => (a.name.clone(), true),
        _ => (roster.clone(), false),
    }
}

fn ceiling_access(c: Ceiling) -> Access {
    match c {
        Ceiling::Viewer => Access::Viewer,
        Ceiling::Editor => Access::Editor,
    }
}

fn role_ceiling(a: Access) -> Ceiling {
    match a {
        Access::Viewer => Ceiling::Viewer,
        Access::Editor | Access::Owner => Ceiling::Editor,
    }
}

fn rank(a: Access) -> u8 {
    match a {
        Access::Viewer => 0,
        Access::Editor => 1,
        Access::Owner => 2,
    }
}

fn min_access(a: Access, b: Access) -> Access {
    if rank(a) <= rank(b) { a } else { b }
}

fn tenth(a: u64, b: u64, scale: u64) -> bool {
    a.abs_diff(b) * 10 > scale.max(1)
}

// a change worth telling the others before the next regular beacon
fn moved(a: &Beacon, b: &Beacon) -> bool {
    let cpu = u64::from(b.cpus) * 1000;
    a.cpus != b.cpus
        || a.mem_total != b.mem_total
        || a.jobs_running != b.jobs_running
        || a.jobs_max != b.jobs_max
        || a.exec_mode != b.exec_mode
        || a.pty != b.pty
        || a.version != b.version
        || tenth(a.cpu_free_milli.into(), b.cpu_free_milli.into(), cpu)
        || tenth(a.load1_milli.into(), b.load1_milli.into(), cpu)
        || tenth(a.mem_avail, b.mem_avail, b.mem_total)
}

// a beacon every 15 s, or after 5 s when something moved by more than a tenth
#[derive(Default)]
pub(crate) struct BeaconTimer {
    last: Option<(Instant, Beacon)>,
    checked: Option<Instant>,
    seq: u64,
}

impl BeaconTimer {
    fn check_due(&self, now: Instant) -> bool {
        self.checked
            .is_none_or(|c| now.saturating_duration_since(c) >= BEACON_MIN)
    }

    fn due(&self, now: Instant, b: &Beacon) -> bool {
        match &self.last {
            None => true,
            Some((at, old)) => {
                let age = now.saturating_duration_since(*at);
                age >= BEACON_EVERY || (age >= BEACON_MIN && moved(old, b))
            }
        }
    }

    fn sent(&mut self, now: Instant, b: Beacon) {
        self.seq = b.seq;
        self.last = Some((now, b));
    }

    // a fresh connection hears a beacon at the next check
    fn reset(&mut self) {
        self.last = None;
        self.checked = None;
    }
}

#[derive(Default)]
struct Presence {
    nodes: BTreeMap<String, (NodeView, Option<Instant>)>,
}

impl Presence {
    fn at(now: Instant, age: Option<Duration>) -> Option<Instant> {
        age.map(|a| now.checked_sub(a).unwrap_or(now))
    }

    fn replace(&mut self, list: Vec<NodeSeen>, now: Instant) {
        self.nodes = list
            .into_iter()
            .map(|s| (s.machine, (s.view, Self::at(now, s.age))))
            .collect();
    }

    fn upsert(&mut self, s: NodeSeen, now: Instant) {
        self.nodes.insert(s.machine, (s.view, Self::at(now, s.age)));
    }

    fn beacon(&mut self, machine: &str, b: Beacon, stale: bool, now: Instant) {
        if let Some((view, at)) = self.nodes.get_mut(machine) {
            view.beacon = Some(b);
            view.stale = stale;
            *at = Some(now);
        }
    }

    fn list(&self, now: Instant, me: Option<&str>, stale_after: Duration) -> Vec<LiveNode> {
        self.nodes
            .iter()
            .map(|(machine, (view, at))| {
                let age = at.map(|t| now.saturating_duration_since(t));
                let mut view = view.clone();
                view.stale = view.stale || age.is_some_and(|a| a >= stale_after);
                LiveNode {
                    machine: machine.clone(),
                    this: me == Some(machine.as_str()),
                    view,
                    age,
                }
            })
            .collect()
    }
}

struct Roster {
    keys: HashMap<PeerKey, RosterEntry>,
    // nothing is admitted before the first roster, nor after the grace without the signalling
    stale: bool,
    online: bool,
    offline_since: Option<Instant>,
}

struct LiveSession {
    sig_id: String,
    key: PeerKey,
    incoming: bool,
    conn: Arc<Conn>,
}

type Slots = Arc<Mutex<HashMap<(PeerKey, bool), usize>>>;

// a session slot held while the session is being set up
struct Reserved {
    slots: Slots,
    key: (PeerKey, bool),
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let mut s = lock(&self.slots);
        if let Some(n) = s.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                s.remove(&self.key);
            }
        }
    }
}

type OutSlot = Arc<Mutex<Option<Arc<Caller>>>>;

// a slot locked by a dial in progress holds no live session yet, and is never waited for
fn try_slot(slot: &OutSlot) -> Option<std::sync::MutexGuard<'_, Option<Arc<Caller>>>> {
    match slot.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

// who a dial is for: this machine's user, this machine on its own (the shared key keeper), or a poll that may not
// start a code compare at all
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asker {
    User,
    Auto,
    Poll,
}

// code compares in progress, one per machine and direction, and when this machine started its own
#[derive(Default)]
struct Compares {
    open: HashMap<(PeerKey, bool), usize>,
    per_peer: HashMap<PeerKey, VecDeque<Instant>>,
    all: VecDeque<Instant>,
    // machines whose compare a user declined or let lapse, with this machine's standing for them then; only a
    // dial of this machine's user or a changed standing asks them again
    declined: HashMap<PeerKey, (u8, u64)>,
}

fn prune(q: &mut VecDeque<Instant>, now: Instant) {
    while q
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) >= HOUR)
    {
        q.pop_front();
    }
}

// held while a code compare runs
struct Comparing<'a> {
    set: &'a Mutex<Compares>,
    key: (PeerKey, bool),
}

impl Drop for Comparing<'_> {
    fn drop(&mut self) {
        let mut c = lock(self.set);
        if let Some(n) = c.open.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                c.open.remove(&self.key);
            }
        }
    }
}

// a machine that asked a non-interactive dial for a code compare, with this machine's standing for it then
struct Unpaired {
    at: Instant,
    mark: (u8, u64),
    why: String,
}

fn standing_mark(s: &Standing) -> (u8, u64) {
    match s {
        Standing::Denied(d) => (0, d.unix),
        Standing::Approved(a) => (1 + u8::from(a.ceiling == Ceiling::Editor), a.added_unix),
        Standing::Unknown => (3, 0),
    }
}

struct NodeInner {
    transport: Transport,
    name: Name,
    identity: Arc<Identity>,
    approvals: Arc<Approvals>,
    services: Arc<dyn Handler>,
    verifier: Arc<dyn Verifier>,
    t: Timeouts,
    relay_host: Option<Arc<dyn RelayHost>>,
    compares: Mutex<Compares>,
    unpaired: Mutex<HashMap<PeerKey, Unpaired>>,
    sig: Arc<dyn Signaller>,
    roster: Mutex<Roster>,
    presence: Mutex<Presence>,
    limits: Mutex<SigLimits>,
    machine: Mutex<Option<String>>,
    live: Mutex<Vec<LiveSession>>,
    // callers whose jobs a deny poll already ended, until their jobs are gone or they are approved again
    swept: Mutex<HashSet<PeerKey>>,
    opening: Slots,
    // the streams of sessions still in their handshake, shut down on stop
    handshaking: Mutex<HashMap<u64, PairStream>>,
    next_tag: AtomicU64,
    outgoing: Mutex<HashMap<PeerKey, OutSlot>>,
    subs: Mutex<Vec<Sender<NodeEvent>>>,
    beacon: Mutex<BeaconTimer>,
    stopping: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
    // wakes the dispatcher when its deadlines may have moved
    nudge: Sender<()>,
}

pub struct Node {
    inner: Arc<NodeInner>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
}

impl Node {
    pub fn start(cfg: NodeCfg) -> io::Result<Node> {
        let sig: Arc<dyn Signaller> = match cfg.signal {
            SignalCfg::Server(account) => {
                if cfg.transport == Transport::Lan {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a lan project is signalled by its host, not the proj server",
                    ));
                }
                Arc::new(server_sig::ServerSig::new(account, cfg.project_id))
            }
            SignalCfg::With(s) => s,
        };
        let (nudge, nudged) = bounded(1);
        let inner = Arc::new(NodeInner {
            transport: cfg.transport,
            name: cfg.name,
            identity: cfg.identity,
            approvals: cfg.approvals,
            services: cfg.services,
            verifier: cfg.verifier,
            t: cfg.timeouts,
            relay_host: cfg.relay_host.filter(|_| cfg.transport == Transport::Relay),
            compares: Mutex::new(Compares::default()),
            unpaired: Mutex::new(HashMap::new()),
            sig,
            roster: Mutex::new(Roster {
                keys: HashMap::new(),
                stale: true,
                online: false,
                offline_since: Some(Instant::now()),
            }),
            presence: Mutex::new(Presence::default()),
            limits: Mutex::new(SigLimits::default()),
            machine: Mutex::new(None),
            live: Mutex::new(Vec::new()),
            swept: Mutex::new(HashSet::new()),
            opening: Arc::default(),
            handshaking: Mutex::new(HashMap::new()),
            next_tag: AtomicU64::new(1),
            outgoing: Mutex::new(HashMap::new()),
            subs: Mutex::new(Vec::new()),
            beacon: Mutex::new(BeaconTimer::default()),
            stopping: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
            nudge,
        });
        let (ev_tx, ev_rx) = unbounded();
        let d = inner.clone();
        let dispatcher = thread::Builder::new()
            .name("proj-peer-node".into())
            .spawn(move || d.run(ev_rx, nudged))?;
        let node = Node {
            inner,
            dispatcher: Mutex::new(Some(dispatcher)),
        };
        if let Err(e) = node.inner.sig.start(ev_tx) {
            node.stop();
            return Err(e);
        }
        Ok(node)
    }

    pub fn id(&self) -> PeerKey {
        self.inner.identity.id()
    }

    // a client for `to`, with a session already established; later calls redial when it drops. for what this
    // machine's user asked: a compare with a machine declined before is asked again
    pub fn connect(&self, to: &PeerKey) -> Result<PeerClient, PeerError> {
        self.inner.session(to)?;
        Ok(PeerClient::new(self.inner.clone(), *to, self.inner.t.call))
    }

    // as `connect`, for polls: it never asks this machine's user or the target's to compare codes, and a machine that
    // needs a compare is `PeerError::Unpaired`; it is not dialed again for a while
    pub fn connect_known(&self, to: &PeerKey) -> Result<PeerClient, PeerError> {
        self.connect_as(to, Asker::Poll)
    }

    // as `connect`, for what this machine does on its own: a machine whose compare was declined is not asked again,
    // and these compares leave part of the hourly budget to the user's own
    pub(crate) fn connect_auto(&self, to: &PeerKey) -> Result<PeerClient, PeerError> {
        self.connect_as(to, Asker::Auto)
    }

    fn connect_as(&self, to: &PeerKey, asker: Asker) -> Result<PeerClient, PeerError> {
        let dial: Arc<dyn Dial> = Arc::new(For(self.inner.clone(), asker));
        dial.session(to)?;
        Ok(PeerClient::new(dial, *to, self.inner.t.call))
    }

    // a compare with `to` was declined or let lapse, and nothing since asks it again on this machine's own
    pub fn declined(&self, to: &PeerKey) -> bool {
        self.inner.declined(to)
    }

    // a client for `to` only while the session this machine opened to it lives; it never dials, so asking it
    // never starts a code compare on either machine
    pub fn live_client(&self, to: &PeerKey) -> Option<PeerClient> {
        let held = self.inner.held_session(to)?;
        Some(PeerClient::new(
            Arc::new(HeldOnly(held)),
            *to,
            self.inner.t.call,
        ))
    }

    pub fn presence(&self) -> Vec<LiveNode> {
        let me = lock(&self.inner.machine).clone();
        let stale_after = lock(&self.inner.limits).stale_after;
        lock(&self.inner.presence).list(Instant::now(), me.as_deref(), stale_after)
    }

    pub fn roster(&self) -> Vec<RosterEntry> {
        let mut v: Vec<RosterEntry> = lock(&self.inner.roster).keys.values().cloned().collect();
        v.sort_by(|a, b| a.machine.cmp(&b.machine));
        v
    }

    pub fn online(&self) -> bool {
        lock(&self.inner.roster).online
    }

    // live sessions other machines opened to this one, and the ones this machine opened
    pub fn sessions(&self) -> (usize, usize) {
        let live = lock(&self.inner.live);
        let open = live.iter().filter(|s| !s.conn.is_closed());
        let incoming = open.clone().filter(|s| s.incoming).count();
        (incoming, open.count() - incoming)
    }

    // a session whose handshake a listener of this machine already ran, as when a paired lan guest dials its host;
    // it is admitted exactly as a signalled one, by the roster and this machine's approvals
    pub(crate) fn adopt(&self, sock: PairStream, est: Established, hello: HsHello) {
        let inner = &self.inner;
        let key = est.remote;
        let admissible =
            !inner.stopping() && key != inner.identity.id() && inner.listed(&key).is_some();
        let slot = if admissible {
            inner.reserve(key, true)
        } else {
            None
        };
        let Some(slot) = slot else {
            let _ = sock.shutdown(std::net::Shutdown::Both);
            return;
        };
        // a failed spawn drops the stream, which ends the connection
        let this = inner.clone();
        inner.spawn("proj-peer-in", move || this.adopted(sock, est, hello, slot));
    }

    // this machine's id as the signaller knows it, once it said hello
    pub fn machine(&self) -> Option<String> {
        lock(&self.inner.machine).clone()
    }

    pub fn subscribe(&self) -> Receiver<NodeEvent> {
        let (tx, rx) = bounded(SUB_QUEUE);
        lock(&self.inner.subs).push(tx);
        rx
    }

    // ends the signalling and every session, and waits for the node's threads
    pub fn stop(&self) {
        let inner = &self.inner;
        if inner.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = inner.nudge.try_send(());
        inner.sig.stop();
        for s in lock(&inner.live).iter() {
            s.conn.close(CloseReason::Local);
        }
        for s in lock(&inner.handshaking).values() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(d) = lock(&self.dispatcher).take() {
            let _ = d.join();
        }
        loop {
            let hs: Vec<JoinHandle<()>> = lock(&inner.threads).drain(..).collect();
            if hs.is_empty() {
                break;
            }
            for h in hs {
                let _ = h.join();
            }
        }
        let slots: Vec<OutSlot> = lock(&inner.outgoing).values().cloned().collect();
        let callers: Vec<Arc<Caller>> = slots.iter().filter_map(|s| lock(s).take()).collect();
        for c in callers {
            c.close();
            c.join();
        }
        let live: Vec<Arc<Conn>> = lock(&inner.live).drain(..).map(|s| s.conn).collect();
        for c in live {
            c.join();
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop();
    }
}

// the one session a live-only client was made with; once it is gone the client is offline
struct HeldOnly(Arc<Caller>);

impl Dial for HeldOnly {
    fn session(&self, _: &PeerKey) -> Result<Arc<Caller>, PeerError> {
        if self.0.is_live() {
            Ok(self.0.clone())
        } else {
            Err(PeerError::Offline(
                "the session to that machine closed".into(),
            ))
        }
    }
}

impl Dial for NodeInner {
    fn session(&self, to: &PeerKey) -> Result<Arc<Caller>, PeerError> {
        self.session_as(to, Asker::User)
    }
}

// the dialing of a client made for a poll or for this machine on its own; its redials keep that
struct For(Arc<NodeInner>, Asker);

impl Dial for For {
    fn session(&self, to: &PeerKey) -> Result<Arc<Caller>, PeerError> {
        self.0.session_as(to, self.1)
    }
}

impl NodeInner {
    fn session_as(&self, to: &PeerKey, asker: Asker) -> Result<Arc<Caller>, PeerError> {
        match asker {
            Asker::Poll => self.known(to)?,
            Asker::Auto if self.declined(to) => {
                return Err(PeerError::Denied(format!(
                    "the code compare with {} was declined; it is asked again when someone connects to it",
                    self.shown_name(to)
                )));
            }
            Asker::Auto => {}
            Asker::User => {
                lock(&self.compares).declined.remove(to);
            }
        }
        let slot = lock(&self.outgoing).entry(*to).or_default().clone();
        let mut g = if asker == Asker::Poll {
            self.slot_when_known(&slot, to)?
        } else {
            lock(&slot)
        };
        if let Some(c) = g.as_ref()
            && c.is_live()
        {
            return Ok(c.clone());
        }
        if let Some(old) = g.take() {
            old.join();
        }
        let c = self.dial(to, asker)?;
        *g = Some(c.clone());
        Ok(c)
    }

    fn declined(&self, to: &PeerKey) -> bool {
        let mark = standing_mark(&self.approvals.standing(to));
        let mut c = lock(&self.compares);
        match c.declined.get(to) {
            Some(m) if *m == mark => true,
            Some(_) => {
                c.declined.remove(to);
                false
            }
            None => false,
        }
    }

    fn remember_declined(&self, key: PeerKey) {
        let mark = standing_mark(&self.approvals.standing(&key));
        lock(&self.compares).declined.insert(key, mark);
    }

    // a dial in progress may be waiting on a code compare; one that may not compare codes does not wait behind it
    fn slot_when_known<'a>(
        &self,
        slot: &'a OutSlot,
        to: &PeerKey,
    ) -> Result<MutexGuard<'a, Option<Arc<Caller>>>, PeerError> {
        let until = Instant::now() + self.t.open + self.t.handshake * 2;
        loop {
            if let Some(g) = try_slot(slot) {
                return Ok(g);
            }
            self.known(to)?;
            if Instant::now() >= until {
                return Err(PeerError::Offline(
                    "another session to that machine is still being set up".into(),
                ));
            }
            thread::sleep(SLOT_POLL);
        }
    }

    // the name a refusal uses for a machine: the one this machine stored, else the roster's, else its fingerprint
    fn shown_name(&self, key: &PeerKey) -> String {
        match (self.approvals.standing(key), self.listed(key)) {
            (Standing::Approved(a), _) => a.name.as_str().to_owned(),
            (_, Some(e)) => e.name.as_str().to_owned(),
            (_, None) => key.fpr_hex(),
        }
    }

    // the keys a dial pins: an approved machine's, or this relay guest's host while its pin holds; None dials for a
    // code compare
    fn pin_for(&self, to: &PeerKey) -> Result<Option<PublicKeys>, PeerError> {
        match self.approvals.standing(to) {
            Standing::Denied(_) => Err(PeerError::Denied("that machine is denied here".into())),
            Standing::Approved(a) => Ok(Some(a.public)),
            Standing::Unknown => Ok(self
                .relay_host
                .as_ref()
                .filter(|h| h.is(to) && h.ceiling().is_some())
                .map(|h| h.keys().clone())),
        }
    }

    // refuses at once what would need a code compare: a machine never approved here, one that asked for a compare
    // a moment ago while this machine's standing for it stayed the same, and one a compare with is open now
    fn known(&self, to: &PeerKey) -> Result<(), PeerError> {
        if self.pin_for(to)?.is_none() {
            return Err(PeerError::Unpaired(format!(
                "this machine has not approved {} yet; connect to it once to compare codes",
                self.shown_name(to)
            )));
        }
        if lock(&self.compares).open.contains_key(&(*to, false)) {
            return Err(PeerError::Unpaired(format!(
                "{} has not approved this machine yet; a code compare with it is waiting for an answer here",
                self.shown_name(to)
            )));
        }
        let mark = standing_mark(&self.approvals.standing(to));
        let mut cache = lock(&self.unpaired);
        let fresh = cache
            .get(to)
            .filter(|u| u.mark == mark && u.at.elapsed() < UNPAIRED_FOR)
            .map(|u| u.why.clone());
        match fresh {
            Some(why) => Err(PeerError::Unpaired(why)),
            None => {
                cache.remove(to);
                Ok(())
            }
        }
    }

    fn remember_unpaired(&self, key: PeerKey, why: &str) {
        let mark = standing_mark(&self.approvals.standing(&key));
        lock(&self.unpaired).insert(
            key,
            Unpaired {
                at: Instant::now(),
                mark,
                why: why.to_owned(),
            },
        );
    }

    // one compare per machine and direction (`asker` is None for one another machine opened); the ones this machine
    // starts are held to an hourly budget per machine and in all, and its own dials stop short of the last of it
    fn start_compare(
        &self,
        key: PeerKey,
        asker: Option<Asker>,
    ) -> Result<Comparing<'_>, PeerError> {
        let incoming = asker.is_none();
        let name = self.shown_name(&key);
        let mut c = lock(&self.compares);
        let open = c.open.get(&(key, incoming)).copied().unwrap_or(0);
        let max = if incoming {
            INCOMING_OPEN_PER_PEER
        } else {
            OUTGOING_OPEN_MAX
        };
        if open >= max {
            return Err(PeerError::Denied(format!(
                "a code compare with {name} is already waiting for an answer"
            )));
        }
        if let Some(asker) = asker {
            let now = Instant::now();
            prune(&mut c.all, now);
            c.per_peer.retain(|_, q| {
                prune(q, now);
                !q.is_empty()
            });
            if c.per_peer.get(&key).map_or(0, VecDeque::len) >= OUTGOING_PER_PEER_HOUR {
                return Err(PeerError::Denied(format!(
                    "this machine asked {name} to compare codes {OUTGOING_PER_PEER_HOUR} times in the last hour; wait before asking again"
                )));
            }
            let cap = if asker == Asker::Auto {
                OUTGOING_AUTO_HOUR
            } else {
                OUTGOING_PER_HOUR
            };
            if c.all.len() >= cap {
                return Err(PeerError::Denied(format!(
                    "this machine started {} code compares in the last hour; wait before starting another",
                    c.all.len()
                )));
            }
            c.all.push_back(now);
            c.per_peer.entry(key).or_default().push_back(now);
        }
        *c.open.entry((key, incoming)).or_default() += 1;
        Ok(Comparing {
            set: &self.compares,
            key: (key, incoming),
        })
    }

    // the same for one that another machine asks for
    fn next_compare(&self, key: PeerKey) -> Result<Comparing<'_>, PeerError> {
        let until = Instant::now() + COMPARE_ENDS;
        loop {
            let r = self.start_compare(key, None);
            if r.is_ok() || self.stopping() || Instant::now() >= until {
                return r;
            }
            thread::sleep(SLOT_POLL);
        }
    }

    // the relay host's ceiling now, on a session that resumed with exactly its pinned keys and asked for no compare
    fn host_ceiling(&self, conn: &Conn) -> Option<Ceiling> {
        let h = self.relay_host.as_ref()?;
        let plain_resume = conn.mode() == HsMode::Resume && !conn.hello().verify;
        if !(plain_resume && h.is(&conn.peer()) && conn.peer_keys() == h.keys()) {
            return None;
        }
        h.ceiling()
    }

    // approved here, or this relay guest's host while its pin holds and it is not denied
    fn admitted(&self, key: &PeerKey) -> bool {
        match self.approvals.standing(key) {
            Standing::Approved(_) => true,
            Standing::Denied(_) => false,
            Standing::Unknown => self
                .relay_host
                .as_ref()
                .is_some_and(|h| h.is(key) && h.ceiling().is_some()),
        }
    }

    fn held_session(&self, to: &PeerKey) -> Option<Arc<Caller>> {
        let slot = lock(&self.outgoing).get(to)?.clone();
        let g = try_slot(&slot)?;
        g.as_ref().filter(|c| c.is_live()).cloned()
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn emit(&self, ev: NodeEvent) {
        lock(&self.subs).retain(|s| match s.try_send(ev.clone()) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(_)) => true,
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
        });
    }

    fn spawn(&self, name: &str, f: impl FnOnce() + Send + 'static) -> bool {
        let mut ts = lock(&self.threads);
        ts.retain(|h| !h.is_finished());
        match thread::Builder::new().name(name.into()).spawn(f) {
            Ok(h) => {
                ts.push(h);
                true
            }
            Err(_) => false,
        }
    }

    fn run(self: Arc<Self>, events: Receiver<SigEvent>, nudged: Receiver<()>) {
        let mut events = events;
        let mut deny_at = Instant::now();
        loop {
            let wait = self.next_wake(Instant::now(), deny_at);
            select! {
                recv(events) -> ev => match ev {
                    Ok(ev) => self.on_event(ev),
                    Err(_) => events = never(),
                },
                recv(nudged) -> _ => {}
                default(wait) => {}
            }
            if self.stopping() {
                return;
            }
            let now = Instant::now();
            self.tick(now);
            if now.saturating_duration_since(deny_at) >= DENY_POLL {
                deny_at = now;
                self.poll_denies();
            }
        }
    }

    // the soonest of: the roster going stale, the next beacon check, a deny poll while sessions or jobs live and an
    // outgoing session reaching its idle limit; a busy session cannot reach it sooner than OUT_IDLE from now
    fn next_wake(&self, now: Instant, deny_at: Instant) -> Duration {
        let mut at = now + HEARTBEAT;
        let (online, grace) = {
            let r = lock(&self.roster);
            (
                r.online,
                r.offline_since.filter(|_| !r.stale).map(|t| t + CTL_GRACE),
            )
        };
        if let Some(g) = grace {
            at = at.min(g);
        }
        if online {
            let checked = lock(&self.beacon).checked;
            at = at.min(checked.map_or(now, |c| c + BEACON_MIN));
        }
        if lock(&self.live).iter().any(|s| !s.conn.is_closed())
            || !self.services.job_callers().is_empty()
        {
            at = at.min(deny_at + DENY_POLL);
        }
        let slots: Vec<OutSlot> = lock(&self.outgoing).values().cloned().collect();
        for slot in slots {
            let Some(g) = try_slot(&slot) else {
                continue;
            };
            if let Some(c) = g.as_ref().filter(|c| c.is_live())
                && let Some(idle) = c.idle_for(now)
            {
                at = at.min(now + OUT_IDLE.saturating_sub(idle));
            }
        }
        at.saturating_duration_since(now)
    }

    fn on_event(self: &Arc<Self>, ev: SigEvent) {
        let now = Instant::now();
        match ev {
            SigEvent::Online(on) => {
                {
                    let mut r = lock(&self.roster);
                    r.online = on;
                    if on {
                        r.offline_since = None;
                    } else if r.offline_since.is_none() {
                        r.offline_since = Some(now);
                    }
                }
                if on {
                    lock(&self.beacon).reset();
                    lock(&self.unpaired).clear();
                }
                self.emit(NodeEvent::Online(on));
            }
            SigEvent::Hello { machine, limits } => {
                *lock(&self.machine) = Some(machine);
                *lock(&self.limits) = SigLimits {
                    peer_max: limits.peer_max.clamp(1, PEER_MAX),
                    pair_max: limits.pair_max.clamp(1, PAIR_MAX),
                    stale_after: limits.stale_after,
                };
            }
            SigEvent::Roster(list) => self.on_roster(list),
            SigEvent::Presence(list) => {
                lock(&self.presence).replace(list, now);
                self.emit(NodeEvent::Presence);
            }
            SigEvent::Upsert(seen) => {
                lock(&self.presence).upsert(seen, now);
                self.emit(NodeEvent::Presence);
            }
            SigEvent::Leave(machine) => {
                lock(&self.presence).nodes.remove(&machine);
                self.emit(NodeEvent::Presence);
            }
            SigEvent::Beacon {
                machine,
                beacon,
                stale,
            } => {
                lock(&self.presence).beacon(&machine, beacon, stale, now);
                self.emit(NodeEvent::Presence);
            }
            SigEvent::Offer(offer) => self.on_offer(offer),
            SigEvent::Closed { session, .. } => {
                for s in lock(&self.live).iter().filter(|s| s.sig_id == session) {
                    s.conn.close(CloseReason::Eof);
                }
            }
            SigEvent::SharedRotate(project) => self.emit(NodeEvent::SharedRotate { project }),
            SigEvent::Fatal(why) => self.emit(NodeEvent::Fatal(why)),
        }
    }

    fn tick(&self, now: Instant) {
        let cut = {
            let mut r = lock(&self.roster);
            let over = r
                .offline_since
                .is_some_and(|t| now.saturating_duration_since(t) >= CTL_GRACE);
            if over && !r.stale {
                r.stale = true;
                true
            } else {
                false
            }
        };
        if cut {
            for s in lock(&self.live).iter().filter(|s| s.incoming) {
                s.conn.close(CloseReason::Local);
            }
        }
        self.beacon_tick(now);
        self.expire_idle(now);
    }

    fn beacon_tick(&self, now: Instant) {
        if !lock(&self.roster).online {
            return;
        }
        let seq = {
            let mut t = lock(&self.beacon);
            if !t.check_due(now) {
                return;
            }
            t.checked = Some(now);
            t.seq + 1
        };
        let b = self.services.beacon(seq);
        if b.validate().is_err() {
            return;
        }
        let mut t = lock(&self.beacon);
        if t.due(now, &b) {
            self.sig.beacon(&b);
            t.sent(now, b);
        }
    }

    fn expire_idle(&self, now: Instant) {
        let slots: Vec<OutSlot> = lock(&self.outgoing).values().cloned().collect();
        for slot in slots {
            let Some(g) = try_slot(&slot) else {
                continue;
            };
            if let Some(c) = g.as_ref()
                && c.idle_for(now).is_some_and(|d| d >= OUT_IDLE)
            {
                c.close();
            }
        }
    }

    // a deny written by `proj forget` in another process ends that key's sessions here too, as does a relay host pin
    // cleared or no longer matching, and the jobs of a caller that lost its approval, whether or not a session is open
    fn poll_denies(&self) {
        let keys: HashSet<PeerKey> = lock(&self.live)
            .iter()
            .filter(|s| !s.conn.is_closed())
            .map(|s| s.key)
            .collect();
        let mut swept = lock(&self.swept);
        for k in keys {
            let host_gone =
                self.relay_host.as_ref().is_some_and(|h| h.is(&k)) && !self.admitted(&k);
            if host_gone || matches!(self.approvals.standing(&k), Standing::Denied(_)) {
                swept.insert(k);
                self.revoke(&k);
            }
        }
        let owners: HashSet<PeerKey> = self.services.job_callers().into_iter().collect();
        swept.retain(|k| owners.contains(k));
        for k in owners {
            if self.admitted(&k) {
                swept.remove(&k);
            } else if swept.insert(k) {
                self.revoke(&k);
            }
        }
    }

    fn close_key(&self, key: &PeerKey, why: CloseReason) {
        for s in lock(&self.live).iter().filter(|s| s.key == *key) {
            s.conn.close(why.clone());
        }
    }

    fn revoke(&self, key: &PeerKey) {
        self.close_key(key, CloseReason::Revoked);
        self.services.revoke_caller(key);
    }

    // the roster can only take away: a key that left or fell to viewer loses its jobs, a changed role reconnects
    fn on_roster(&self, list: Vec<RosterEntry>) {
        let next: HashMap<PeerKey, RosterEntry> = list.into_iter().map(|e| (e.key, e)).collect();
        let (revoked, changed) = {
            let mut r = lock(&self.roster);
            let mut revoked = Vec::new();
            let mut changed = Vec::new();
            for (k, old) in &r.keys {
                match next.get(k) {
                    None => revoked.push(*k),
                    Some(e) if e.role == Access::Viewer && old.role != Access::Viewer => {
                        revoked.push(*k)
                    }
                    Some(e)
                        if e.role != old.role
                            || e.ephemeral != old.ephemeral
                            || e.scoped != old.scoped =>
                    {
                        changed.push(*k)
                    }
                    Some(_) => {}
                }
            }
            r.keys = next;
            r.stale = false;
            (revoked, changed)
        };
        for k in &revoked {
            self.revoke(k);
        }
        for k in &changed {
            self.close_key(k, CloseReason::Local);
        }
        self.emit(NodeEvent::Roster);
    }

    fn listed(&self, key: &PeerKey) -> Option<RosterEntry> {
        let r = lock(&self.roster);
        if r.stale {
            return None;
        }
        r.keys.get(key).cloned()
    }

    fn reserve(&self, key: PeerKey, incoming: bool) -> Option<Reserved> {
        let live = lock(&self.live);
        let mut opening = lock(&self.opening);
        let limits = *lock(&self.limits);
        let alive: Vec<&LiveSession> = live.iter().filter(|s| !s.conn.is_closed()).collect();
        let total = alive.len() + opening.values().sum::<usize>();
        let of_key = alive.iter().filter(|s| s.key == key).count()
            + opening
                .iter()
                .filter(|((k, _), _)| *k == key)
                .map(|(_, n)| n)
                .sum::<usize>();
        let pair = alive
            .iter()
            .filter(|s| s.key == key && s.incoming == incoming)
            .count()
            + opening.get(&(key, incoming)).copied().unwrap_or(0);
        if total >= ACTIVE_MAX || of_key >= limits.peer_max || pair >= limits.pair_max {
            return None;
        }
        *opening.entry((key, incoming)).or_default() += 1;
        Some(Reserved {
            slots: self.opening.clone(),
            key: (key, incoming),
        })
    }

    fn register(&self, sig_id: &str, key: PeerKey, incoming: bool, conn: Arc<Conn>) {
        {
            let mut live = lock(&self.live);
            live.retain(|s| !s.conn.is_closed());
            live.push(LiveSession {
                sig_id: sig_id.to_owned(),
                key,
                incoming,
                conn,
            });
        }
        let _ = self.nudge.try_send(());
    }

    fn unregister(&self, conn: &Arc<Conn>) {
        lock(&self.live).retain(|s| !Arc::ptr_eq(&s.conn, conn));
    }

    fn hold(&self, s: &PairStream) -> Option<u64> {
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        let c = s.try_clone().ok()?;
        lock(&self.handshaking).insert(tag, c);
        if self.stopping() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        Some(tag)
    }

    fn release(&self, tag: Option<u64>) {
        if let Some(t) = tag {
            lock(&self.handshaking).remove(&t);
        }
    }

    // writes the approval both users just confirmed; a key approved already keeps its own ceiling
    fn pin(&self, conn: &Conn, name: &Name, ceiling: Ceiling) -> Result<(), PeerError> {
        let key = conn.peer();
        match self.approvals.standing(&key) {
            Standing::Denied(_) => Err(PeerError::Denied("that key is denied here".into())),
            Standing::Approved(_) => Ok(()),
            Standing::Unknown => self
                .approvals
                .approve(Approval {
                    key,
                    public: conn.peer_keys().clone(),
                    ceiling,
                    name: storable_name(name, &key),
                    added_unix: now_unix(),
                    via: Via::Sas,
                })
                .map_err(|e| PeerError::Denied(format!("the approval was not saved: {e}"))),
        }
    }

    // a denied key is refused inside the handshake, so its caller hears why; an unlisted one never gets that far
    fn on_offer(self: &Arc<Self>, offer: SessionOffer) {
        let admissible = !self.stopping()
            && offer.peer != self.identity.id()
            && self.listed(&offer.peer).is_some();
        let slot = if admissible {
            self.reserve(offer.peer, true)
        } else {
            None
        };
        let Some(slot) = slot else {
            self.sig.close(&offer.id);
            return;
        };
        let this = self.clone();
        let id = offer.id.clone();
        let spawned = self.spawn("proj-peer-in", move || this.accept(offer, slot));
        if !spawned {
            self.sig.close(&id);
        }
    }

    fn accept(self: Arc<Self>, offer: SessionOffer, slot: Reserved) {
        match self.handshake_in(&offer) {
            Ok(sess) => self.serve_in(offer, sess, slot),
            Err(_) => self.sig.close(&offer.id),
        }
    }

    fn adopted(
        self: Arc<Self>,
        sock: PairStream,
        est: Established,
        hello: HsHello,
        slot: Reserved,
    ) {
        let key = est.remote;
        let Some(entry) = self.listed(&key) else {
            let _ = sock.shutdown(std::net::Shutdown::Both);
            return;
        };
        let tag = self.hold(&sock);
        let sess = session::start(sock, est, hello, &self.t);
        self.release(tag);
        let Ok(sess) = sess else { return };
        let offer = SessionOffer {
            id: format!("listener-{}", self.next_tag.fetch_add(1, Ordering::Relaxed)),
            session: [0; 16],
            secret: [0; 32],
            stun: Vec::new(),
            peer: key,
            machine: entry.machine,
            name: entry.name,
            role: entry.role,
            peer_keys: None,
        };
        self.serve_in(offer, sess, slot);
    }

    fn serve_in(self: Arc<Self>, offer: SessionOffer, sess: Session, slot: Reserved) {
        let (sess, caller) = match self.vet(sess, &offer) {
            Ok(v) => v,
            Err(_) => {
                self.sig.close(&offer.id);
                return;
            }
        };
        let conn = sess.conn.clone();
        self.register(&offer.id, offer.peer, true, conn.clone());
        drop(slot);
        lock(&self.unpaired).remove(&offer.peer);
        // a revocation between the decision and the registration would have missed this session
        if self.listed(&offer.peer).is_none()
            || matches!(self.approvals.standing(&offer.peer), Standing::Denied(_))
        {
            conn.close(CloseReason::Revoked);
        }
        session::serve(sess, caller.clone(), self.services.clone());
        self.unregister(&conn);
        self.services.detach_caller(&caller);
        self.sig.close(&offer.id);
        conn.close(CloseReason::Local);
        conn.join();
    }

    fn handshake_in(&self, offer: &SessionOffer) -> Result<Session, PeerError> {
        let stream = self
            .sig
            .stream(offer, PathRole::Host)
            .map_err(|e| PeerError::Offline(e.to_string()))?;
        let tag = self.hold(&stream);
        let sess = {
            let mut gate = PeerGate {
                expect: offer.peer,
                approvals: &self.approvals,
            };
            session::accept(stream, &self.identity, &self.name, &mut gate, &self.t)
        };
        self.release(tag);
        sess
    }

    // the target's decision: not denied, on the roster, approved here or confirmed by both users now. only a resume
    // proves the caller holds both of its static keys, so a pairing handshake always compares the code
    fn vet(&self, sess: Session, offer: &SessionOffer) -> Result<(Session, CallerInfo), PeerError> {
        let refuse = |e: PeerError| {
            sess.conn.close(CloseReason::Revoked);
            e
        };
        let standing = self.approvals.standing(&offer.peer);
        if matches!(standing, Standing::Denied(_)) {
            return Err(refuse(PeerError::Denied("denied here".into())));
        }
        let Some(entry) = self.listed(&offer.peer) else {
            return Err(refuse(PeerError::Denied("not on the roster".into())));
        };
        let approved = matches!(standing, Standing::Approved(_));
        let resumed = sess.conn.mode() == HsMode::Resume;
        let host = self.host_ceiling(&sess.conn);
        if host.is_none() && (!resumed || sess.conn.hello().verify || !approved) {
            let comparing = self.next_compare(offer.peer).map_err(refuse)?;
            if !sess.conn.send(Msg::Pair(PairStep::Verify)) {
                return Err(PeerError::Offline("the session closed".into()));
            }
            let ask = self.verify_ask(&sess.conn, offer, &entry.name, true);
            let granted = match session::confirm(&sess, &self.verifier, ask, Side::Target) {
                Ok(g) => g,
                Err(n) => {
                    drop(comparing);
                    return Err(refuse(n.err));
                }
            };
            self.pin(
                &sess.conn,
                &entry.name,
                granted.min(role_ceiling(entry.role)),
            )
            .map_err(refuse)?;
        }
        let Some(ceiling) = self.approvals.ceiling(&offer.peer).or(host) else {
            return Err(refuse(PeerError::Denied("not approved here".into())));
        };
        let (name, _) = local_name(&self.approvals.standing(&offer.peer), &entry.name);
        let caller = CallerInfo {
            key: offer.peer,
            name,
            access: min_access(ceiling_access(ceiling), entry.role),
            ceiling,
            ephemeral: entry.ephemeral,
            scoped: entry.scoped,
            transport: self.transport,
        };
        if !session::send_hello(&sess.conn, self.services.caps()) {
            return Err(PeerError::Offline("the session closed".into()));
        }
        session::recv_hello(&sess, self.t.handshake)?;
        Ok((sess, caller))
    }

    // the question a code compare puts to this machine's user, with what the roster and presence say of the machine
    fn verify_ask(
        &self,
        conn: &Conn,
        offer: &SessionOffer,
        roster: &Name,
        incoming: bool,
    ) -> PeerVerify {
        let standing = self.approvals.standing(&offer.peer);
        let (name, name_local) = local_name(&standing, roster);
        let entry = self.listed(&offer.peer);
        let view = lock(&self.presence)
            .nodes
            .values()
            .find(|(v, _)| PeerKey(v.key) == offer.peer)
            .map(|(v, _)| v.clone());
        PeerVerify {
            who: conn.peer_keys().clone(),
            name,
            name_local,
            sas: conn.sas(),
            incoming,
            timeout: self.t.verify,
            machine: offer.machine.clone(),
            os: view
                .as_ref()
                .map(|v| v.os.as_str().to_owned())
                .unwrap_or_default(),
            arch: view
                .as_ref()
                .map(|v| v.arch.as_str().to_owned())
                .unwrap_or_default(),
            ephemeral: entry.as_ref().is_some_and(|e| e.ephemeral)
                || view.as_ref().is_some_and(|v| v.ephemeral),
            sandbox: entry.as_ref().is_some_and(|e| e.scoped),
            via: match standing {
                Standing::Approved(a) if !incoming => Some(a.via),
                _ => None,
            },
            cancel: never(),
        }
    }

    fn dial(&self, to: &PeerKey, asker: Asker) -> Result<Arc<Caller>, PeerError> {
        if self.stopping() {
            return Err(PeerError::Offline("the peer node stopped".into()));
        }
        if *to == self.identity.id() {
            return Err(PeerError::Protocol(
                "a machine does not open a peer session with itself".into(),
            ));
        }
        let pin = self.pin_for(to)?;
        let slot = self
            .reserve(*to, false)
            .ok_or(PeerError::Refused(PeerErr::Busy))?;
        let offer = self.sig.open(to, self.t.open)?;
        if offer.peer != *to {
            self.sig.close(&offer.id);
            return Err(PeerError::Protocol(
                "the signaller set up a session with another machine".into(),
            ));
        }
        match self.dial_offer(&offer, pin.as_ref(), asker) {
            Ok(c) => {
                self.register(&offer.id, *to, false, c.conn().clone());
                drop(slot);
                lock(&self.unpaired).remove(to);
                lock(&self.compares).declined.remove(to);
                Ok(c)
            }
            Err(e) => {
                self.sig.close(&offer.id);
                Err(e)
            }
        }
    }

    // the caller's side: ik against the approved key, or xx and the code compare; a target key is pinned only after it.
    // a target that wants a compare from a dial that may not start one is told no and remembered for a while, and
    // one whose compare a user declined or let lapse is remembered until something asks it again
    fn dial_offer(
        &self,
        offer: &SessionOffer,
        pin: Option<&PublicKeys>,
        asker: Asker,
    ) -> Result<Arc<Caller>, PeerError> {
        let stream = self
            .sig
            .stream(offer, PathRole::Guest)
            .map_err(|e| PeerError::Offline(e.to_string()))?;
        let tag = self.hold(&stream);
        let answers = self.sig.answers_as(offer);
        let sess = session::dial(stream, &self.identity, pin, &self.name, answers, &self.t);
        self.release(tag);
        let sess = sess?;
        if sess.conn.peer() != offer.peer {
            sess.conn.close(CloseReason::Local);
            return Err(PeerError::KeyMismatch);
        }
        let hello = match session::opening(&sess, self.t.handshake)? {
            Opening::Hello(h) => {
                if pin.is_none() {
                    sess.conn
                        .close(CloseReason::Protocol("the target skipped the code compare"));
                    return Err(PeerError::Protocol(
                        "the target skipped the code compare".into(),
                    ));
                }
                h
            }
            Opening::Verify => {
                let decline = |e: PeerError| {
                    let _ = sess.conn.send(Msg::Pair(PairStep::Rejected));
                    sess.conn.close(CloseReason::Local);
                    e
                };
                if asker == Asker::Poll {
                    let why = format!(
                        "{} has not approved this machine yet",
                        self.shown_name(&offer.peer)
                    );
                    self.remember_unpaired(offer.peer, &why);
                    return Err(decline(PeerError::Unpaired(why)));
                }
                let _comparing = self
                    .start_compare(offer.peer, Some(asker))
                    .map_err(decline)?;
                let ask = self.verify_ask(&sess.conn, offer, &offer.name, false);
                let granted = match session::confirm(&sess, &self.verifier, ask, Side::Caller) {
                    Ok(g) => g,
                    Err(n) => {
                        if n.declined {
                            self.remember_declined(offer.peer);
                        }
                        sess.conn.close(CloseReason::Local);
                        return Err(n.err);
                    }
                };
                if pin.is_none()
                    && let Err(e) = self.pin(
                        &sess.conn,
                        &offer.name,
                        granted.min(role_ceiling(offer.role)),
                    )
                {
                    sess.conn.close(CloseReason::Local);
                    return Err(e);
                }
                session::recv_hello(&sess, self.t.handshake)?
            }
        };
        if !session::send_hello(&sess.conn, self.services.caps()) {
            return Err(PeerError::Offline("the session closed".into()));
        }
        Caller::start(sess, hello)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::relay_host::tests::{TmpDir, approval_of};
    use crate::proto::{
        Bytes,
        peer::{
            Cmd, Cwd, ExitInfo, ExitReason, Inv, JobEvent, JobState, Limits, PeerMsg, SpawnReq,
            Stream,
        },
    };
    use session::tests::{name, quick};
    use std::sync::Condvar;

    const JOB: JobId = 0x5eed_0001;
    const FRAME: usize = 32 << 10;
    const WAIT: Duration = Duration::from_secs(10);

    // the signalling plane in memory: offers, the two ends of each session's stream, and closes
    #[derive(Default)]
    struct Hub {
        nodes: Mutex<HashMap<PeerKey, Sender<SigEvent>>>,
        roster: Mutex<Vec<RosterEntry>>,
        ends: Mutex<HashMap<(String, bool), PairStream>>,
        parties: Mutex<HashMap<String, (PeerKey, PeerKey)>>,
        opens: AtomicU64,
        beacons: Mutex<Vec<Beacon>>,
    }

    impl Hub {
        fn tell(&self, k: &PeerKey, ev: SigEvent) {
            if let Some(tx) = lock(&self.nodes).get(k) {
                let _ = tx.send(ev);
            }
        }

        fn entry(&self, k: &PeerKey) -> Option<RosterEntry> {
            lock(&self.roster).iter().find(|e| e.key == *k).cloned()
        }
    }

    struct MemSig {
        hub: Arc<Hub>,
        me: PeerKey,
    }

    impl Signaller for MemSig {
        fn start(&self, events: Sender<SigEvent>) -> io::Result<()> {
            let roster = lock(&self.hub.roster).clone();
            let _ = events.send(SigEvent::Online(true));
            let _ = events.send(SigEvent::Hello {
                machine: self.me.fpr_hex(),
                limits: SigLimits::default(),
            });
            let _ = events.send(SigEvent::Roster(roster));
            lock(&self.hub.nodes).insert(self.me, events);
            Ok(())
        }

        fn open(&self, to: &PeerKey, _: Duration) -> Result<SessionOffer, PeerError> {
            let tx = lock(&self.hub.nodes)
                .get(to)
                .cloned()
                .ok_or_else(|| PeerError::Offline("not connected".into()))?;
            let (Some(me), Some(them)) = (self.hub.entry(&self.me), self.hub.entry(to)) else {
                return Err(PeerError::Unknown);
            };
            let n = self.hub.opens.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("s{n}");
            let (g, h) = crate::sys::ipc::pair().map_err(|e| PeerError::Offline(e.to_string()))?;
            {
                let mut ends = lock(&self.hub.ends);
                ends.insert((id.clone(), false), g);
                ends.insert((id.clone(), true), h);
            }
            lock(&self.hub.parties).insert(id.clone(), (self.me, *to));
            let offer = |e: &RosterEntry| SessionOffer {
                id: id.clone(),
                session: [n as u8; 16],
                secret: [n as u8; 32],
                stun: Vec::new(),
                peer: e.key,
                machine: e.machine.clone(),
                name: e.name.clone(),
                role: e.role,
                peer_keys: None,
            };
            let _ = tx.send(SigEvent::Offer(offer(&me)));
            Ok(offer(&them))
        }

        fn stream(&self, offer: &SessionOffer, role: PathRole) -> io::Result<PairStream> {
            lock(&self.hub.ends)
                .remove(&(offer.id.clone(), role == PathRole::Host))
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such session"))
        }

        // an end nobody claimed yet goes, which ends the other side's handshake
        fn close(&self, session: &str) {
            lock(&self.hub.ends).retain(|(id, _), _| id != session);
            let parties = lock(&self.hub.parties).remove(session);
            if let Some((a, b)) = parties {
                let other = if a == self.me { b } else { a };
                self.hub.tell(
                    &other,
                    SigEvent::Closed {
                        session: session.into(),
                        reason: "closed".into(),
                    },
                );
            }
        }

        fn beacon(&self, b: &Beacon) {
            lock(&self.hub.beacons).push(b.clone());
        }

        fn stop(&self) {
            lock(&self.hub.nodes).remove(&self.me);
        }
    }

    fn beacon(seq: u64) -> Beacon {
        Beacon {
            seq,
            cpus: 4,
            load1_milli: 500,
            cpu_free_milli: 3000,
            mem_total: 8 << 30,
            mem_avail: 4 << 30,
            jobs_running: 0,
            jobs_max: 4,
            exec_mode: "allow-all".into(),
            pty: false,
            version: "0.4.0".into(),
        }
    }

    fn exit() -> ExitInfo {
        ExitInfo {
            code: Some(0),
            signal: None,
            reason: ExitReason::Normal,
            started_ms: 1,
            ended_ms: 2,
            out_bytes: 0,
        }
    }

    // a stand-in for the services: one job whose output is `output`, sent while credit lasts
    struct Fake {
        output: Vec<u8>,
        credit: Mutex<(u64, u64)>,
        more: Condvar,
        stopped: AtomicBool,
        froms: Mutex<Vec<u64>>,
        credits: AtomicU64,
        callers: Mutex<Vec<CallerInfo>>,
        revoked: Mutex<Vec<PeerKey>>,
        owners: Mutex<Vec<PeerKey>>,
        workers: Mutex<Vec<JoinHandle<()>>>,
    }

    impl Fake {
        fn new(len: usize) -> Arc<Fake> {
            Arc::new(Fake {
                output: (0..len).map(|i| (i * 31 % 251) as u8).collect(),
                credit: Mutex::new((0, 0)),
                more: Condvar::new(),
                stopped: AtomicBool::new(false),
                froms: Mutex::new(Vec::new()),
                credits: AtomicU64::new(0),
                callers: Mutex::new(Vec::new()),
                revoked: Mutex::new(Vec::new()),
                owners: Mutex::new(Vec::new()),
                workers: Mutex::new(Vec::new()),
            })
        }

        // the next attach or a session end makes an older emitter give up
        fn retire(&self) {
            lock(&self.credit).1 += 1;
            self.more.notify_all();
        }

        fn shutdown(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            self.retire();
            let ws: Vec<JoinHandle<()>> = lock(&self.workers).drain(..).collect();
            for w in ws {
                w.join().unwrap();
            }
        }

        fn emit(&self, tx: Arc<dyn Tx>, from: u64, generation: u64) {
            let mut off = from as usize;
            while off < self.output.len() {
                let n = FRAME.min(self.output.len() - off);
                {
                    let mut c = lock(&self.credit);
                    while c.0 < n as u64 {
                        if c.1 != generation || self.stopped.load(Ordering::SeqCst) {
                            return;
                        }
                        c = self.more.wait(c).unwrap_or_else(|e| e.into_inner());
                    }
                    if c.1 != generation {
                        return;
                    }
                    c.0 -= n as u64;
                }
                let data = Bytes(self.output[off..off + n].to_vec());
                if !tx.send(PeerMsg::Out {
                    job: JOB,
                    stream: Stream::Out,
                    off: off as u64,
                    data,
                }) {
                    return;
                }
                off += n;
            }
            tx.send(PeerMsg::Event(JobEvent::Exited {
                job: JOB,
                exit: exit(),
            }));
        }
    }

    impl Handler for Arc<Fake> {
        fn handle(
            &self,
            caller: &CallerInfo,
            id: ReqId,
            op: PeerOp,
            tx: Arc<dyn Tx>,
        ) -> Option<Result<PeerReply, PeerErr>> {
            lock(&self.callers).push(caller.clone());
            match op {
                PeerOp::Inventory => Some(Ok(PeerReply::Inventory(Inv {
                    os: session::this_os(),
                    arch: session::this_arch(),
                    caps: Caps::default(),
                    beacon: beacon(1),
                }))),
                PeerOp::Spawn(_) => Some(Ok(PeerReply::Spawned {
                    job: JOB,
                    state: JobState::Running,
                })),
                PeerOp::Wait { .. } => {
                    let h = thread::spawn(move || {
                        thread::sleep(Duration::from_millis(20));
                        tx.send(PeerMsg::Resp {
                            id,
                            res: Ok(PeerReply::Waited(Some(exit()))),
                        });
                    });
                    lock(&self.workers).push(h);
                    None
                }
                PeerOp::Attach {
                    job, from, credit, ..
                } if job == JOB => {
                    lock(&self.froms).push(from);
                    let generation = {
                        let mut c = lock(&self.credit);
                        c.0 = credit.into();
                        c.1 += 1;
                        c.1
                    };
                    self.more.notify_all();
                    let me = self.clone();
                    let h = thread::spawn(move || me.emit(tx, from, generation));
                    lock(&self.workers).push(h);
                    Some(Ok(PeerReply::Attached {
                        job,
                        first: 0,
                        end: self.output.len() as u64,
                        dropped: 0,
                    }))
                }
                PeerOp::Detach { .. } => Some(Ok(PeerReply::Done)),
                _ => Some(Err(PeerErr::Unsupported)),
            }
        }

        fn credit(&self, _: &CallerInfo, job: JobId, bytes: u32) {
            assert_eq!(job, JOB);
            self.credits.fetch_add(1, Ordering::SeqCst);
            lock(&self.credit).0 += u64::from(bytes);
            self.more.notify_all();
        }

        fn detach_caller(&self, _: &CallerInfo) {
            self.retire();
        }

        fn revoke_caller(&self, key: &PeerKey) {
            lock(&self.revoked).push(*key);
        }

        fn job_callers(&self) -> Vec<PeerKey> {
            lock(&self.owners).clone()
        }

        fn beacon(&self, seq: u64) -> Beacon {
            beacon(seq)
        }

        fn caps(&self) -> Caps {
            Caps {
                exec: true,
                ..Caps::default()
            }
        }
    }

    struct Ask {
        yes: bool,
        asked: Mutex<Vec<(String, bool)>>,
    }

    impl Verifier for Ask {
        fn verify(&self, ask: PeerVerify) -> Option<Ceiling> {
            lock(&self.asked).push((ask.sas, ask.incoming));
            self.yes.then_some(Ceiling::Editor)
        }
    }

    struct Peer {
        node: Node,
        fake: Arc<Fake>,
        ask: Arc<Ask>,
        approvals: Arc<Approvals>,
        id: Arc<Identity>,
        _dir: TmpDir,
    }

    impl Peer {
        fn key(&self) -> PeerKey {
            self.id.id()
        }

        fn caller(&self, to: &PeerKey) -> Option<Arc<Caller>> {
            lock(&self.node.inner.outgoing)
                .get(to)
                .and_then(|s| lock(s).clone())
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.node.stop();
            self.fake.shutdown();
        }
    }

    fn entry(id: &Identity, n: &str, role: Access) -> RosterEntry {
        RosterEntry {
            key: id.id(),
            machine: format!("m-{n}"),
            name: name(n),
            role,
            ephemeral: false,
            scoped: false,
        }
    }

    const PROJECT: &str = "p1";

    // how a test node differs from the plain one: its pinned relay host, a verifier other than `Ask`, its timeouts
    struct Opts {
        relay_host: Option<Arc<dyn RelayHost>>,
        verifier: Option<Arc<dyn Verifier>>,
        t: Timeouts,
    }

    impl Default for Opts {
        fn default() -> Self {
            Opts {
                relay_host: None,
                verifier: None,
                t: quick(),
            }
        }
    }

    fn peer(hub: &Arc<Hub>, id: Arc<Identity>, n: &str, yes: bool, output: usize) -> Peer {
        peer_with(hub, id, n, yes, output, Opts::default())
    }

    fn peer_with(
        hub: &Arc<Hub>,
        id: Arc<Identity>,
        n: &str,
        yes: bool,
        output: usize,
        o: Opts,
    ) -> Peer {
        let dir = TmpDir::new();
        let approvals = Approvals::load(&dir.0)
            .unwrap()
            .in_project("proj.test", PROJECT);
        let fake = Fake::new(output);
        let ask = Arc::new(Ask {
            yes,
            asked: Mutex::new(Vec::new()),
        });
        let verifier: Arc<dyn Verifier> = match o.verifier {
            Some(v) => v,
            None => ask.clone(),
        };
        let node = Node::start(NodeCfg {
            project_id: PROJECT.into(),
            transport: Transport::Relay,
            signal: SignalCfg::With(Arc::new(MemSig {
                hub: hub.clone(),
                me: id.id(),
            })),
            name: name(n),
            identity: id.clone(),
            approvals: approvals.clone(),
            services: Arc::new(fake.clone()),
            verifier,
            timeouts: o.t,
            relay_host: o.relay_host,
        })
        .unwrap();
        Peer {
            node,
            fake,
            ask,
            approvals,
            id,
            _dir: dir,
        }
    }

    // two nodes of one project, both editors on the roster, neither approving the other yet
    fn two(a_yes: bool, b_yes: bool, output: usize) -> (Arc<Hub>, Peer, Peer) {
        let hub = Arc::new(Hub::default());
        let (ia, ib) = (
            Arc::new(Identity::generate().unwrap()),
            Arc::new(Identity::generate().unwrap()),
        );
        *lock(&hub.roster) = vec![
            entry(&ia, "laptop", Access::Editor),
            entry(&ib, "box", Access::Owner),
        ];
        let a = peer(&hub, ia, "laptop", a_yes, output);
        let b = peer(&hub, ib, "box", b_yes, output);
        (hub, a, b)
    }

    fn approve_both(a: &Peer, b: &Peer) {
        a.approvals
            .approve(approval_of(&b.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        b.approvals
            .approve(approval_of(&a.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
    }

    fn eventually(what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + WAIT;
        while !f() {
            assert!(Instant::now() < until, "timed out waiting: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn spawn_req() -> SpawnReq {
        SpawnReq {
            cmd: Cmd::Argv(vec!["cargo".into(), "build".into()]),
            cwd: Cwd::Home,
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: Limits::default(),
            label: None,
            nonce: [3; 16],
        }
    }

    #[test]
    fn first_contact_compares_codes_then_a_reconnect_resumes_with_ik_and_no_prompt() {
        let (_hub, a, b) = two(true, true, 0);
        let c = a.node.connect(&b.key()).unwrap();
        assert_eq!(c.inventory().unwrap().beacon.seq, 1);
        let asked_a = lock(&a.ask.asked).clone();
        let asked_b = lock(&b.ask.asked).clone();
        assert_eq!(asked_a.len(), 1);
        assert_eq!(asked_b.len(), 1);
        assert!(!asked_a[0].1 && asked_b[0].1);
        assert_eq!(asked_a[0].0, asked_b[0].0, "both users see one code");
        for (store, k) in [(&a.approvals, b.key()), (&b.approvals, a.key())] {
            match store.standing(&k) {
                Standing::Approved(ap) => {
                    assert_eq!(ap.via, Via::Sas);
                    assert_eq!(ap.ceiling, Ceiling::Editor);
                }
                s => panic!("not approved after the code compare: {s:?}"),
            }
        }
        assert!(c.hello().unwrap().caps.exec);

        a.node.inner.close_key(&b.key(), CloseReason::Local);
        eventually("the session to drop", || {
            a.caller(&b.key()).is_none_or(|s| !s.is_live())
        });
        assert_eq!(c.inventory().unwrap().os, session::this_os());
        assert_eq!(lock(&a.ask.asked).len(), 1, "no second prompt");
        assert_eq!(lock(&b.ask.asked).len(), 1, "no second prompt");
        let info = lock(&b.fake.callers).last().cloned().unwrap();
        assert_eq!(info.key, a.key());
        assert_eq!(info.access, Access::Editor);
        assert_eq!(info.transport, Transport::Relay);
    }

    #[test]
    fn an_approval_for_another_project_or_the_lan_still_needs_the_code() {
        let (_hub, a, b) = two(true, true, 0);
        for store in [
            b.approvals.in_project("proj.test", "p-other"),
            b.approvals.lan(),
        ] {
            store
                .approve(approval_of(&a.id.public, Ceiling::Editor, Via::Sas))
                .unwrap();
        }
        a.approvals
            .approve(approval_of(&b.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        let c = a.node.connect(&b.key()).unwrap();
        c.inventory().unwrap();
        assert_eq!(lock(&b.ask.asked).len(), 1, "the target compared the code");
        assert!(matches!(
            b.approvals.standing(&a.key()),
            Standing::Approved(ap) if ap.via == Via::Sas
        ));
    }

    // a caller that holds an approved machine's x25519 key but not its ml-kem key can only pair, never resume
    #[test]
    fn a_pairing_handshake_from_an_approved_key_still_compares_the_code() {
        let (hub, a, b) = two(true, false, 0);
        approve_both(&a, &b);
        let sig = MemSig {
            hub: hub.clone(),
            me: a.key(),
        };
        let offer = sig.open(&b.key(), WAIT).unwrap();
        let stream = sig.stream(&offer, PathRole::Guest).unwrap();
        let hello = HsHello {
            proto: crate::proto::PROTO,
            role: Role::Peer,
            name: name("laptop"),
            verify: false,
        };
        let mut io = &stream;
        let (est, _) = crate::crypto::noise::initiate(&mut io, &a.id, None, &hello).unwrap();
        assert_eq!(est.mode, HsMode::Pair);
        eventually("the target to ask for the code", || {
            !lock(&b.ask.asked).is_empty()
        });
        assert!(lock(&b.fake.callers).is_empty());
        drop(stream);
    }

    #[test]
    fn a_code_rejected_on_either_side_approves_nobody() {
        for (a_yes, b_yes) in [(true, false), (false, true)] {
            let (_hub, a, b) = two(a_yes, b_yes, 0);
            let r = a.node.connect(&b.key());
            assert!(matches!(r, Err(PeerError::Denied(_))), "{:?}", r.err());
            assert!(matches!(a.approvals.standing(&b.key()), Standing::Unknown));
            assert!(matches!(b.approvals.standing(&a.key()), Standing::Unknown));
            assert!(lock(&b.fake.callers).is_empty());
        }
    }

    #[test]
    fn a_denied_key_is_refused_by_the_target_and_never_dialed_by_the_caller() {
        let (hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        b.approvals.deny(&a.key(), name("laptop"), 1).unwrap();
        let r = a.node.connect(&b.key());
        assert!(matches!(r, Err(PeerError::Denied(_))), "{:?}", r.err());
        assert!(lock(&b.fake.callers).is_empty());
        assert!(lock(&b.ask.asked).is_empty());

        a.approvals.deny(&b.key(), name("box"), 1).unwrap();
        let opens = hub.opens.load(Ordering::SeqCst);
        let r = a.node.connect(&b.key());
        assert!(matches!(r, Err(PeerError::Denied(_))), "{:?}", r.err());
        assert_eq!(
            hub.opens.load(Ordering::SeqCst),
            opens,
            "a denied target is never asked for"
        );
    }

    #[test]
    fn a_key_off_the_roster_is_refused_and_a_viewer_role_lowers_access() {
        let (hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        hub.tell(
            &b.key(),
            SigEvent::Roster(vec![
                entry(&a.id, "laptop", Access::Viewer),
                entry(&b.id, "box", Access::Owner),
            ]),
        );
        eventually("the roster to apply", || {
            b.node.roster().iter().any(|e| e.role == Access::Viewer)
        });
        assert_eq!(
            lock(&b.fake.revoked).clone(),
            vec![a.key()],
            "falling to viewer kills jobs"
        );
        lock(&b.fake.revoked).clear();
        let c = a.node.connect(&b.key()).unwrap();
        c.inventory().unwrap();
        let info = lock(&b.fake.callers).last().cloned().unwrap();
        assert_eq!(info.access, Access::Viewer, "the roster lowers the role");
        assert_eq!(info.ceiling, Ceiling::Editor);

        hub.tell(
            &b.key(),
            SigEvent::Roster(vec![entry(&b.id, "box", Access::Owner)]),
        );
        eventually("the caller to be revoked", || {
            lock(&b.fake.revoked).contains(&a.key())
        });
        eventually("the session to close", || {
            a.caller(&b.key()).is_none_or(|s| !s.is_live())
        });
        assert!(c.inventory().is_err());
        assert!(matches!(
            a.approvals.standing(&b.key()),
            Standing::Approved(_)
        ));
    }

    #[test]
    fn requests_answer_now_or_later_and_errors_map() {
        let (_hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        let c = a.node.connect(&b.key()).unwrap();
        let s = c.spawn(spawn_req()).unwrap();
        assert_eq!(s.job, JOB);
        assert_eq!(s.state, JobState::Running);
        assert_eq!(c.wait(JOB, Duration::from_secs(1)).unwrap(), Some(exit()));
        let e = c.jobs(true).unwrap_err();
        assert!(matches!(e, PeerError::Refused(PeerErr::Unsupported)));
        assert_eq!(e.code(), "error");
        assert_eq!(
            lock(&a.ask.asked).len(),
            0,
            "approved keys are never prompted"
        );
    }

    #[test]
    fn attached_output_flows_on_credit_that_reading_refills() {
        let total = 3 << 20;
        let (_hub, a, b) = two(true, true, total);
        approve_both(&a, &b);
        let c = a.node.connect(&b.key()).unwrap();
        let mut got = Vec::with_capacity(total);
        let mut exited = false;
        for item in c.attach(JOB, 0, 256 << 10, false).unwrap() {
            match item.unwrap() {
                JobOut::Data { off, data, .. } => {
                    assert_eq!(off as usize, got.len());
                    got.extend_from_slice(&data);
                }
                JobOut::Event(JobEvent::Exited { .. }) => exited = true,
                o => panic!("{o:?}"),
            }
        }
        assert!(exited);
        assert!(
            got == b.fake.output,
            "the output arrives whole and in order"
        );
        assert!(
            b.fake.credits.load(Ordering::SeqCst) >= 8,
            "reading refilled the credit"
        );
    }

    #[test]
    fn a_dropped_session_reattaches_from_the_first_byte_not_received() {
        let total = 2 << 20;
        let (_hub, a, b) = two(true, true, total);
        approve_both(&a, &b);
        let c = a.node.connect(&b.key()).unwrap();
        let stream = c.attach(JOB, 0, 128 << 10, false).unwrap();
        let mut got = Vec::with_capacity(total);
        let mut at_drop = None;
        let mut exited = false;
        for item in stream {
            match item.unwrap() {
                JobOut::Data { off, data, .. } => {
                    assert_eq!(off as usize, got.len());
                    got.extend_from_slice(&data);
                }
                JobOut::Event(JobEvent::Exited { .. }) => exited = true,
                o => panic!("{o:?}"),
            }
            if at_drop.is_none() && got.len() >= 200 << 10 {
                at_drop = Some(got.len() as u64);
                a.node.inner.close_key(&b.key(), CloseReason::Local);
            }
        }
        assert!(exited);
        assert!(got == b.fake.output);
        let froms = lock(&b.fake.froms).clone();
        assert_eq!(froms.len(), 2, "{froms:?}");
        assert_eq!(froms[0], 0);
        assert!(froms[1] >= at_drop.unwrap(), "{froms:?}");
        assert_eq!(lock(&a.ask.asked).len(), 0);
    }

    #[test]
    fn a_node_beacons_and_tracks_presence() {
        let (hub, a, _b) = two(true, true, 0);
        eventually("a beacon", || !lock(&hub.beacons).is_empty());
        assert_eq!(lock(&hub.beacons)[0].seq, 1);
        // the beacon does not wait for the hello that names the machine
        eventually("the hello", || a.node.machine().is_some());
        let me = a.node.machine().unwrap();
        let seen = |machine: &str, n: u8, age: Option<Duration>| NodeSeen {
            machine: machine.into(),
            view: NodeView {
                key: [n; 32],
                name: name("x"),
                os: name("linux"),
                arch: name("x86_64"),
                access: Access::Editor,
                ephemeral: false,
                beacon: Some(beacon(1)),
                stale: false,
            },
            age,
        };
        hub.tell(
            &a.key(),
            SigEvent::Presence(vec![
                seen(&me, 1, None),
                seen("m2", 2, Some(Duration::from_secs(50))),
            ]),
        );
        eventually("presence", || a.node.presence().len() == 2);
        let p = a.node.presence();
        let this = p.iter().find(|n| n.this).unwrap();
        assert_eq!(this.machine, me);
        let other = p.iter().find(|n| n.machine == "m2").unwrap();
        assert!(other.view.stale, "a beacon older than 45 s is stale");
        hub.tell(
            &a.key(),
            SigEvent::Beacon {
                machine: "m2".into(),
                beacon: beacon(2),
                stale: false,
            },
        );
        eventually("a fresh beacon", || {
            a.node
                .presence()
                .iter()
                .any(|n| n.machine == "m2" && !n.view.stale)
        });
        hub.tell(&a.key(), SigEvent::Leave("m2".into()));
        eventually("the leave", || a.node.presence().len() == 1);
    }

    #[test]
    fn the_dispatcher_waits_for_its_next_deadline_and_polls_denies_only_while_sessions_live() {
        let (_hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        eventually("the first beacon check", || {
            lock(&a.node.inner.beacon).checked.is_some()
        });
        let now = Instant::now();
        let w = a.node.inner.next_wake(now, now);
        assert!(
            w > DENY_POLL && w <= BEACON_MIN,
            "{w:?}: an idle node waits for its next beacon check"
        );
        let c = a.node.connect(&b.key()).unwrap();
        let now = Instant::now();
        assert!(a.node.inner.next_wake(now, now) <= DENY_POLL);
        // the dispatcher may hold the slot for a moment, and live_client never waits for it
        eventually("the live session", || {
            a.node.live_client(&b.key()).is_some()
        });
        drop(c);
        a.node.stop();
        assert!(
            a.node.live_client(&b.key()).is_none(),
            "a stopped node holds no session"
        );
    }

    #[test]
    fn shared_rotation_and_fatal_signals_reach_subscribers() {
        let (hub, a, _b) = two(true, true, 0);
        let rx = a.node.subscribe();
        hub.tell(&a.key(), SigEvent::SharedRotate("p1".into()));
        hub.tell(&a.key(), SigEvent::Fatal("revoked".into()));
        let mut seen = Vec::new();
        while let Ok(ev) = rx.recv_timeout(WAIT) {
            let fatal = matches!(ev, NodeEvent::Fatal(_));
            seen.push(ev);
            if fatal {
                break;
            }
        }
        assert!(seen.contains(&NodeEvent::SharedRotate {
            project: "p1".into()
        }));
        assert!(seen.contains(&NodeEvent::Fatal("revoked".into())));
    }

    #[test]
    fn beacons_go_every_fifteen_seconds_or_after_five_when_something_moved() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut t = BeaconTimer::default();
        let b = beacon(1);
        assert!(t.check_due(t0));
        assert!(t.due(t0, &b));
        t.sent(t0, b.clone());
        assert_eq!(t.seq, 1);
        assert!(!t.due(s(14), &b));
        assert!(t.due(s(15), &b));
        let mut busy = b.clone();
        busy.jobs_running = 1;
        assert!(
            !t.due(s(4), &busy),
            "never faster than the server takes them"
        );
        assert!(t.due(s(5), &busy));
        let mut nudged = b.clone();
        nudged.cpu_free_milli += 300;
        assert!(
            !t.due(s(6), &nudged),
            "a move under a tenth waits for the regular beacon"
        );
        nudged.cpu_free_milli += 200;
        assert!(t.due(s(6), &nudged));
        let mut mem = b.clone();
        mem.mem_avail -= 1 << 30;
        assert!(t.due(s(6), &mem));
        t.checked = Some(s(6));
        assert!(!t.check_due(s(10)));
        t.reset();
        assert!(t.check_due(s(10)) && t.due(s(10), &b));
    }

    #[test]
    fn a_roster_lowered_to_viewer_or_removed_revokes_and_a_changed_role_reconnects() {
        let (_hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        let c = a.node.connect(&b.key()).unwrap();
        c.inventory().unwrap();
        let first = a.caller(&b.key()).unwrap();
        b.node.inner.on_roster(vec![
            entry(&a.id, "laptop", Access::Owner),
            entry(&b.id, "box", Access::Owner),
        ]);
        eventually("the session to close", || !first.is_live());
        assert!(
            lock(&b.fake.revoked).is_empty(),
            "a raised role only reconnects"
        );
        c.inventory().unwrap();
        b.node.inner.on_roster(vec![
            entry(&a.id, "laptop", Access::Viewer),
            entry(&b.id, "box", Access::Owner),
        ]);
        assert_eq!(lock(&b.fake.revoked).clone(), vec![a.key()]);
    }

    #[test]
    fn past_the_grace_without_signalling_callers_are_cut_until_a_roster_arrives() {
        let (_hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        let c = a.node.connect(&b.key()).unwrap();
        c.inventory().unwrap();
        let first = a.caller(&b.key()).unwrap();
        let t0 = Instant::now();
        b.node.inner.on_event(SigEvent::Online(false));
        lock(&b.node.inner.roster).offline_since = Some(t0);
        b.node.inner.tick(t0 + CTL_GRACE - Duration::from_secs(1));
        assert!(first.is_live());
        b.node.inner.tick(t0 + CTL_GRACE);
        eventually("the session to close", || !first.is_live());
        assert!(b.node.inner.listed(&a.key()).is_none());
        b.node.inner.on_event(SigEvent::Online(true));
        b.node.inner.on_roster(b.node.roster());
        assert!(b.node.inner.listed(&a.key()).is_some());
        c.inventory().unwrap();
    }

    #[test]
    fn a_deny_reaches_the_jobs_of_a_caller_with_no_session_once() {
        let (_hub, a, b) = two(true, true, 0);
        approve_both(&a, &b);
        lock(&b.fake.owners).push(a.key());
        b.node.inner.poll_denies();
        assert!(
            lock(&b.fake.revoked).is_empty(),
            "an approved caller keeps its jobs"
        );
        let now = Instant::now();
        assert!(
            b.node.inner.next_wake(now, now) <= DENY_POLL,
            "a job with no session still wakes the poll"
        );
        b.approvals.deny(&a.key(), name("laptop"), 1).unwrap();
        b.node.inner.poll_denies();
        assert_eq!(lock(&b.fake.revoked).clone(), vec![a.key()]);
        b.node.inner.poll_denies();
        assert_eq!(
            lock(&b.fake.revoked).len(),
            1,
            "a caller already swept is not revoked again while its jobs wind down"
        );
        lock(&b.fake.owners).clear();
        b.node.inner.poll_denies();
        assert!(lock(&b.node.inner.swept).is_empty());
    }

    #[test]
    fn a_caller_whose_approval_is_gone_loses_its_jobs_and_one_approved_again_is_spared() {
        let (_hub, a, b) = two(true, true, 0);
        lock(&b.fake.owners).push(a.key());
        b.node.inner.poll_denies();
        assert_eq!(
            lock(&b.fake.revoked).clone(),
            vec![a.key()],
            "no standing at all ends its jobs"
        );
        b.approvals
            .approve(approval_of(&a.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        b.node.inner.poll_denies();
        assert!(lock(&b.node.inner.swept).is_empty());
        lock(&b.fake.revoked).clear();
        b.node.inner.poll_denies();
        assert!(lock(&b.fake.revoked).is_empty());
    }

    #[test]
    fn a_dial_holding_its_slot_never_stalls_the_dispatcher() {
        let (_hub, a, _b) = two(true, true, 0);
        let slot = OutSlot::default();
        lock(&a.node.inner.outgoing).insert(PeerKey([9; 32]), slot.clone());
        let stalled = lock(&slot);
        let inner = a.node.inner.clone();
        let (done, finished) = crossbeam_channel::bounded(1);
        let t = thread::spawn(move || {
            let now = Instant::now();
            inner.tick(now + OUT_IDLE);
            inner.next_wake(now, now);
            assert!(inner.held_session(&PeerKey([9; 32])).is_none());
            let _ = done.send(());
        });
        let ran = finished.recv_timeout(WAIT);
        drop(stalled);
        t.join().unwrap();
        assert!(ran.is_ok(), "the tick waited for a dial in progress");
    }

    // the box's view of its host pin, which a test clears (`proj trust reset-cloud`) or lowers (an exec policy edit)
    struct TestPin {
        keys: PublicKeys,
        ceiling: Mutex<Option<Ceiling>>,
    }

    impl RelayHost for TestPin {
        fn keys(&self) -> &PublicKeys {
            &self.keys
        }
        fn ceiling(&self) -> Option<Ceiling> {
            *lock(&self.ceiling)
        }
    }

    // a relay host that approved its sandbox box when `approved`, and the box, which pinned `pinned` (else the host's
    // keys) as its host and approved nobody
    fn host_and_box(
        pinned: Option<&PublicKeys>,
        ceiling: Ceiling,
        approved: bool,
    ) -> (Arc<Hub>, Peer, Peer, Arc<TestPin>) {
        let hub = Arc::new(Hub::default());
        let (ih, ib) = (
            Arc::new(Identity::generate().unwrap()),
            Arc::new(Identity::generate().unwrap()),
        );
        *lock(&hub.roster) = vec![
            entry(&ih, "mac", Access::Owner),
            entry(&ib, "box", Access::Editor),
        ];
        let host = peer(&hub, ih.clone(), "mac", true, 0);
        let pin = Arc::new(TestPin {
            keys: pinned.cloned().unwrap_or_else(|| ih.public.clone()),
            ceiling: Mutex::new(Some(ceiling)),
        });
        let boxed = peer_with(
            &hub,
            ib,
            "box",
            true,
            0,
            Opts {
                relay_host: Some(pin.clone()),
                ..Opts::default()
            },
        );
        if approved {
            host.approvals
                .approve(approval_of(&boxed.id.public, Ceiling::Editor, Via::Local))
                .unwrap();
        }
        (hub, host, boxed, pin)
    }

    #[test]
    fn a_box_lets_its_pinned_relay_host_resume_without_a_code_compare() {
        let (_hub, host, boxed, _pin) = host_and_box(None, Ceiling::Viewer, true);
        let c = host.node.connect(&boxed.key()).unwrap();
        c.inventory().unwrap();
        assert!(lock(&host.ask.asked).is_empty(), "the host was asked");
        assert!(lock(&boxed.ask.asked).is_empty(), "the box was asked");
        let held = host.caller(&boxed.key()).unwrap();
        assert_eq!(held.conn().mode(), HsMode::Resume);
        let info = lock(&boxed.fake.callers).last().cloned().unwrap();
        assert_eq!(info.key, host.key());
        assert_eq!(info.ceiling, Ceiling::Viewer, "the pinned host's ceiling");
        assert_eq!(info.access, Access::Viewer);
        assert!(
            matches!(boxed.approvals.standing(&host.key()), Standing::Unknown),
            "nothing is written to the box's approvals"
        );
        lock(&boxed.fake.owners).push(host.key());
        boxed.node.inner.poll_denies();
        assert!(
            lock(&boxed.fake.revoked).is_empty(),
            "the pinned host keeps its jobs"
        );
        // the box dials its host by the pin too, and a poll may
        let back = boxed.node.connect_known(&host.key()).unwrap();
        back.inventory().unwrap();
        assert!(lock(&host.ask.asked).is_empty() && lock(&boxed.ask.asked).is_empty());
        boxed.approvals.deny(&host.key(), name("mac"), 1).unwrap();
        boxed.node.inner.poll_denies();
        assert!(
            lock(&boxed.fake.revoked).contains(&host.key()),
            "a denied host is not trusted by its pin"
        );
    }

    #[test]
    fn a_box_whose_pin_is_another_key_still_compares_codes_with_the_host() {
        let other = Identity::generate().unwrap();
        let (_hub, host, boxed, _pin) = host_and_box(Some(&other.public), Ceiling::Editor, true);
        host.node
            .connect(&boxed.key())
            .unwrap()
            .inventory()
            .unwrap();
        assert_eq!(lock(&boxed.ask.asked).len(), 1, "the box compared the code");
        assert!(matches!(
            boxed.approvals.standing(&host.key()),
            Standing::Approved(a) if a.via == Via::Sas
        ));
    }

    #[test]
    fn a_pinned_host_on_a_first_contact_or_a_resume_that_asks_for_the_code_is_not_let_in() {
        // the host never approved the box, so it dials for a first contact
        let (_hub, host, boxed, _pin) = host_and_box(None, Ceiling::Editor, false);
        host.node
            .connect(&boxed.key())
            .unwrap()
            .inventory()
            .unwrap();
        assert_eq!(lock(&boxed.ask.asked).len(), 1, "a first contact compares");

        let (hub, host, boxed, _pin) = host_and_box(None, Ceiling::Editor, true);
        let sig = MemSig {
            hub: hub.clone(),
            me: host.key(),
        };
        let offer = sig.open(&boxed.key(), WAIT).unwrap();
        let stream = sig.stream(&offer, PathRole::Guest).unwrap();
        let hello = HsHello {
            proto: crate::proto::PROTO,
            role: Role::Peer,
            name: name("mac"),
            verify: true,
        };
        let mut io = &stream;
        let (est, _) =
            crate::crypto::noise::initiate(&mut io, &host.id, Some(&boxed.id.public), &hello)
                .unwrap();
        assert_eq!(est.mode, HsMode::Resume);
        eventually("the box to ask for the code", || {
            !lock(&boxed.ask.asked).is_empty()
        });
        assert!(lock(&boxed.fake.callers).is_empty());
        drop(stream);
    }

    #[test]
    fn a_dial_that_may_not_compare_codes_is_unpaired_asks_nobody_and_does_not_redial_soon() {
        let (hub, a, b) = two(true, true, 0);
        a.approvals
            .approve(approval_of(&b.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        let e = a.node.connect_known(&b.key()).err().unwrap();
        assert!(matches!(e, PeerError::Unpaired(_)), "{e:?}");
        assert_eq!(e.code(), "unpaired");
        assert!(
            e.to_string().ends_with("has not approved this machine yet"),
            "{e}"
        );
        thread::sleep(session::PROMPT_GRACE + Duration::from_secs(1));
        assert!(lock(&a.ask.asked).is_empty(), "the caller was asked");
        assert!(lock(&b.ask.asked).is_empty(), "the target was asked");
        let opens = hub.opens.load(Ordering::SeqCst);
        let again = a.node.connect_known(&b.key()).err().unwrap();
        assert!(matches!(again, PeerError::Unpaired(_)));
        assert_eq!(hub.opens.load(Ordering::SeqCst), opens, "it dialed again");
        // a machine never approved here is not dialed at all
        let never = b.node.connect_known(&a.key()).err().unwrap();
        assert!(matches!(never, PeerError::Unpaired(_)));
        assert_eq!(hub.opens.load(Ordering::SeqCst), opens);
        // once the other side approves, a fresh signalling connection lets the next poll through
        b.approvals
            .approve(approval_of(&a.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        a.node.inner.on_event(SigEvent::Online(true));
        a.node.connect_known(&b.key()).unwrap().inventory().unwrap();
        assert!(lock(&a.ask.asked).is_empty() && lock(&b.ask.asked).is_empty());
    }

    #[test]
    fn a_compare_asked_for_as_the_one_before_it_ends_is_taken_up() {
        let (_hub, a, b) = two(true, true, 0);
        let before = b.node.inner.start_compare(a.key(), None).unwrap();
        thread::scope(|s| {
            let c = s.spawn(|| a.node.connect(&b.key()).map(|_| ()));
            thread::sleep(SLOT_POLL * 10);
            assert!(!c.is_finished(), "refused at once");
            drop(before);
            c.join().unwrap().unwrap();
        });
    }

    // declines every code compare once the test lets it
    struct Later(Receiver<()>);

    impl Verifier for Later {
        fn verify(&self, _: PeerVerify) -> Option<Ceiling> {
            let _ = self.0.recv_timeout(WAIT);
            None
        }
    }

    #[test]
    fn a_compare_the_other_machine_refused_takes_the_local_prompt_down_at_once() {
        let hub = Arc::new(Hub::default());
        let (ia, ib) = (
            Arc::new(Identity::generate().unwrap()),
            Arc::new(Identity::generate().unwrap()),
        );
        *lock(&hub.roster) = vec![
            entry(&ia, "laptop", Access::Editor),
            entry(&ib, "box", Access::Owner),
        ];
        let (bus, _wake) = crate::tui::UiBus::new(Role::Peer);
        let prompts = prompt::Prompts::new(bus.clone());
        let long = Timeouts {
            verify: Duration::from_secs(60),
            ..quick()
        };
        let a = peer_with(
            &hub,
            ia,
            "laptop",
            true,
            0,
            Opts {
                verifier: Some(prompts.clone()),
                t: long,
                ..Opts::default()
            },
        );
        let (release, gate) = bounded(1);
        let b = peer_with(
            &hub,
            ib,
            "box",
            false,
            0,
            Opts {
                verifier: Some(Arc::new(Later(gate))),
                ..Opts::default()
            },
        );
        let node = a.node.inner.clone();
        let to = b.key();
        let dialing = thread::spawn(move || node.session(&to).map(|_| ()));
        eventually("the code compare card", || !bus.read().peer_asks.is_empty());
        let card = bus.read().peer_asks[0].clone();
        assert!(!card.incoming);
        assert_eq!(card.machine, "m-box");
        release.send(()).unwrap();
        let at = Instant::now();
        eventually("the card to go", || bus.read().peer_asks.is_empty());
        assert!(
            at.elapsed() < Duration::from_secs(8),
            "the card stayed up for its whole timeout"
        );
        let r = dialing.join().unwrap();
        assert!(matches!(r, Err(PeerError::Denied(_))), "{r:?}");
        prompts.close();
    }

    #[test]
    fn one_code_compare_per_machine_each_way_and_a_budget_for_the_ones_this_machine_starts() {
        let (hub, a, b) = two(true, true, 0);
        let inner = &a.node.inner;
        let k = b.key();
        let user = Some(Asker::User);
        let out = inner.start_compare(k, user).unwrap();
        assert!(
            matches!(inner.start_compare(k, user), Err(PeerError::Denied(_))),
            "a second card for the same machine"
        );
        let incoming = inner.start_compare(k, None).unwrap();
        assert!(inner.start_compare(k, None).is_err());
        // a poll does not wait behind the open compare and does not dial
        a.approvals
            .approve(approval_of(&b.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        let opens = hub.opens.load(Ordering::SeqCst);
        assert!(matches!(
            a.node.connect_known(&k),
            Err(PeerError::Unpaired(_))
        ));
        assert_eq!(hub.opens.load(Ordering::SeqCst), opens);
        drop(out);
        drop(incoming);
        assert!(lock(&inner.compares).open.is_empty());
        // one machine is asked at most so often, whoever asks; another machine is not held to its count
        for _ in 1..OUTGOING_PER_PEER_HOUR {
            drop(inner.start_compare(k, user).unwrap());
        }
        let e = inner.start_compare(k, user).err().unwrap();
        assert!(e.to_string().contains("times in the last hour"), "{e}");
        assert!(inner.start_compare(k, Some(Asker::Auto)).is_err());
        drop(inner.start_compare(PeerKey([200; 32]), user).unwrap());
        drop(inner.start_compare(k, None).unwrap());
    }

    #[test]
    fn this_machines_own_compares_leave_the_last_of_the_hourly_budget_to_its_user() {
        let (_hub, a, _b) = two(true, true, 0);
        let inner = &a.node.inner;
        for n in 0..OUTGOING_AUTO_HOUR {
            drop(
                inner
                    .start_compare(PeerKey([n as u8; 32]), Some(Asker::Auto))
                    .unwrap(),
            );
        }
        let e = inner
            .start_compare(PeerKey([250; 32]), Some(Asker::Auto))
            .err()
            .unwrap();
        assert!(e.to_string().contains("in the last hour"), "{e}");
        for n in OUTGOING_AUTO_HOUR..OUTGOING_PER_HOUR {
            drop(
                inner
                    .start_compare(PeerKey([n as u8; 32]), Some(Asker::User))
                    .unwrap(),
            );
        }
        assert!(
            inner
                .start_compare(PeerKey([251; 32]), Some(Asker::User))
                .is_err(),
            "the whole budget is a cap against a flood of keys"
        );
    }

    // a laptop, a box whose user declines every code compare, and a nas whose user accepts
    fn three() -> (Arc<Hub>, Peer, Peer, Peer) {
        let hub = Arc::new(Hub::default());
        let ids: Vec<Arc<Identity>> = (0..3)
            .map(|_| Arc::new(Identity::generate().unwrap()))
            .collect();
        *lock(&hub.roster) = vec![
            entry(&ids[0], "laptop", Access::Editor),
            entry(&ids[1], "box", Access::Editor),
            entry(&ids[2], "nas", Access::Editor),
        ];
        let a = peer(&hub, ids[0].clone(), "laptop", true, 0);
        let b = peer(&hub, ids[1].clone(), "box", false, 0);
        let c = peer(&hub, ids[2].clone(), "nas", true, 0);
        (hub, a, b, c)
    }

    #[test]
    fn a_declined_machine_is_not_asked_again_by_this_machine_on_its_own_and_the_user_still_connects_elsewhere()
     {
        let (hub, a, b, c) = three();
        let r = a.node.connect_auto(&b.key());
        assert!(matches!(r, Err(PeerError::Denied(_))), "{:?}", r.err());
        assert_eq!(lock(&b.ask.asked).len(), 1);
        assert!(a.node.declined(&b.key()));
        let opens = hub.opens.load(Ordering::SeqCst);
        for _ in 0..50 {
            assert!(a.node.connect_auto(&b.key()).is_err());
        }
        assert_eq!(
            hub.opens.load(Ordering::SeqCst),
            opens,
            "the keeper dialed a declined machine"
        );
        assert_eq!(
            lock(&b.ask.asked).len(),
            1,
            "the declined machine was asked again"
        );
        a.node.connect(&c.key()).unwrap().inventory().unwrap();
        // the user asking for it is what asks it again
        assert!(a.node.connect(&b.key()).is_err());
        assert_eq!(lock(&b.ask.asked).len(), 2);
        assert!(a.node.declined(&b.key()));
        // and a changed standing for it here
        a.approvals
            .approve(approval_of(&b.id.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        assert!(!a.node.declined(&b.key()));
    }

    #[test]
    fn a_cleared_host_pin_ends_the_hosts_session_and_its_next_offer_compares_codes() {
        let (_hub, host, boxed, pin) = host_and_box(None, Ceiling::Editor, true);
        host.node
            .connect(&boxed.key())
            .unwrap()
            .inventory()
            .unwrap();
        assert!(lock(&boxed.ask.asked).is_empty());
        let first = host.caller(&boxed.key()).unwrap();
        *lock(&pin.ceiling) = None;
        boxed.node.inner.poll_denies();
        assert!(lock(&boxed.fake.revoked).contains(&host.key()));
        eventually("the host's session to end", || !first.is_live());
        host.node
            .connect(&boxed.key())
            .unwrap()
            .inventory()
            .unwrap();
        assert_eq!(
            lock(&boxed.ask.asked).len(),
            1,
            "the box compared codes once its pin was gone"
        );
    }

    #[test]
    fn a_lowered_host_ceiling_applies_to_the_next_offer() {
        let (_hub, host, boxed, pin) = host_and_box(None, Ceiling::Editor, true);
        let c = host.node.connect(&boxed.key()).unwrap();
        c.inventory().unwrap();
        let info = lock(&boxed.fake.callers).last().cloned().unwrap();
        assert_eq!(info.ceiling, Ceiling::Editor);
        *lock(&pin.ceiling) = Some(Ceiling::Viewer);
        let first = host.caller(&boxed.key()).unwrap();
        host.node.inner.close_key(&boxed.key(), CloseReason::Local);
        eventually("the session to drop", || !first.is_live());
        c.inventory().unwrap();
        let info = lock(&boxed.fake.callers).last().cloned().unwrap();
        assert_eq!(info.ceiling, Ceiling::Viewer);
        assert_eq!(info.access, Access::Viewer);
        assert!(lock(&boxed.ask.asked).is_empty());
    }

    #[test]
    fn peer_errors_classify_for_callers_that_skip_a_machine() {
        assert_eq!(PeerError::Unpaired("x".into()).code(), "unpaired");
        assert_eq!(PeerError::Offline("x".into()).code(), "offline");
        assert_eq!(PeerError::Timeout.code(), "timeout");
        for e in [
            PeerError::Denied("x".into()),
            PeerError::KeyMismatch,
            PeerError::Viewer,
        ] {
            assert_eq!(e.code(), "denied", "{e:?}");
        }
        for e in [
            PeerError::Refused(PeerErr::Busy),
            PeerError::NotFound,
            PeerError::Failed,
            PeerError::Unknown,
            PeerError::Protocol("x".into()),
        ] {
            assert_eq!(e.code(), "error", "{e:?}");
        }
        assert_eq!(
            PeerError::Unpaired("box has not approved this machine yet".into()).to_string(),
            "box has not approved this machine yet"
        );
    }
}
