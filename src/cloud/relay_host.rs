// a guest attaches only when it is on the server's roster and approved on this machine; the server can drop or lower a key, never add or raise one

use crate::cloud::{
    Account,
    api::ApiError,
    direct::{self, Params, Signals},
    driver::{self, PathHandle, WsError, WsPorts, ws_connect},
    path::{CarrierId, PathRole},
    rt,
    session::{self, RegisterError, url_host},
};
use crate::crypto::{
    approvals::{Approvals, Standing},
    noise::{Gate, Reject},
    trust::{Identity, PeerKey},
};
use crate::host::{
    Front, RelayFront,
    engine::{Admit, Approve, Attach},
};
use crate::net::conn::{CloseReason, Incoming, NetError, accept_stream};
use crate::peer::server_sig::{CtlPorts, Heard, ctl_connect};
use crate::proto::{
    Name, PROTO,
    hs::{Ceiling, HsHello, HsMode, Role},
};
use crate::settings::Vouch;
use crate::sys::ipc::PairStream;
use crate::tui::{UiBus, UiCmd};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    net::Shutdown,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    sync::{mpsc, watch},
    time::sleep,
};

const CTL_MIN: Duration = Duration::from_secs(1);
const CTL_MAX: Duration = Duration::from_secs(15);
// this long without the control channel and every session is cut until a fresh roster arrives
pub const CTL_GRACE: Duration = Duration::from_secs(60);
const RENEW_TRIES: u32 = 5;
const RENEW_PAUSE: Duration = Duration::from_secs(2);
const GRACE_TICK: Duration = Duration::from_secs(1);
// path sessions alive or being opened at once, in all and per guest key; the engine itself admits fewer
const ACTIVE_MAX: usize = 64;
const PEER_MAX: usize = 8;
const INCOMING_QUEUE: usize = 16;

pub const HINT_OFFLINE: &str = "cloud connection lost: retrying";
const HINT_READ_ONLY: &str = "the plan is read-only: guests cannot write";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemberRole {
    Viewer,
    Editor,
    Owner,
}

impl MemberRole {
    // anything unrecognised is the least privileged role
    fn parse(s: &str) -> Self {
        match s {
            "owner" => Self::Owner,
            "editor" => Self::Editor,
            _ => Self::Viewer,
        }
    }

    // owners and editors may both write; the ceiling an approval sets caps either
    pub fn ceiling(self) -> Ceiling {
        match self {
            Self::Viewer => Ceiling::Viewer,
            Self::Editor | Self::Owner => Ceiling::Editor,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub role: MemberRole,
    pub name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Diff {
    pub removed: Vec<PeerKey>,
    // keys still present whose role changed, so their sessions must re-attach with the new rights
    pub changed: Vec<PeerKey>,
}

#[derive(Default)]
struct RosterState {
    members: HashMap<PeerKey, Member>,
    plan_read_only: bool,
}

// the keys the server lists for the project, with their roles; one half of admission
#[derive(Default)]
pub struct Roster {
    state: Mutex<RosterState>,
}

impl Roster {
    pub fn replace(&self, next: Vec<(PeerKey, Member)>) -> Diff {
        let next: HashMap<PeerKey, Member> = next.into_iter().collect();
        let mut st = lock(&self.state);
        let removed = st
            .members
            .keys()
            .filter(|k| !next.contains_key(*k))
            .copied()
            .collect();
        let changed = next
            .iter()
            .filter(|(k, m)| st.members.get(*k).is_some_and(|old| old.role != m.role))
            .map(|(k, _)| *k)
            .collect();
        st.members = next;
        Diff { removed, changed }
    }

    pub fn remove(&self, key: &PeerKey) -> bool {
        lock(&self.state).members.remove(key).is_some()
    }

    // true when the flag changed
    pub fn set_plan_read_only(&self, on: bool) -> bool {
        std::mem::replace(&mut lock(&self.state).plan_read_only, on) != on
    }

    pub fn len(&self) -> usize {
        lock(&self.state).members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn keys(&self) -> Vec<PeerKey> {
        lock(&self.state).members.keys().copied().collect()
    }

    pub fn member(&self, key: &PeerKey) -> Option<(Member, bool)> {
        let st = lock(&self.state);
        st.members.get(key).map(|m| (m.clone(), st.plan_read_only))
    }
}

pub fn member_name(raw: &str) -> Name {
    Name::new(raw).unwrap_or_else(|_| Name::new("guest").expect("static names are valid"))
}

#[derive(Debug)]
pub enum Verdict {
    Denied,
    // off the roster, or the roster went stale while the control channel was gone
    Unlisted,
    Approved {
        attach: Attach,
        ceiling: Ceiling,
        // what the roster grants, before the ceiling
        role: Ceiling,
        plan_read_only: bool,
    },
    // on the roster but never approved here: the user is asked first
    Unknown {
        name: Name,
        role: Ceiling,
        plan_read_only: bool,
    },
}

// what a session that finished its handshake turns into
#[derive(Debug)]
pub enum Outcome {
    Refuse,
    Admit(Attach),
    Ask(Approve),
}

// relay admission: not denied, approved here by key for this relay project and on the roster; the role is the lower
// of roster and ceiling. an approval for another project or for the lan never admits, whatever roster the server sends
pub struct RelayAdmit {
    roster: Arc<Roster>,
    approvals: Arc<Approvals>,
    // this machine's own key: a guest with it is admitted at what the roster grants, without an approval
    own: Option<PeerKey>,
    stale: AtomicBool,
    // the front was stopped for good; a host that was handed it late must not attach it
    halted: AtomicBool,
    vouch: Vouch,
}

impl RelayAdmit {
    // `approvals` is the store as read in this relay project, see `Approvals::in_relay`
    pub fn new(roster: Arc<Roster>, approvals: Arc<Approvals>, vouch: Vouch) -> Self {
        Self {
            roster,
            approvals,
            own: None,
            stale: AtomicBool::new(false),
            halted: AtomicBool::new(false),
            vouch,
        }
    }

    pub fn with_own(mut self, key: PeerKey) -> Self {
        self.own = Some(key);
        self
    }

    pub fn is_own(&self, key: &PeerKey) -> bool {
        self.own == Some(*key)
    }

    pub fn halt(&self) {
        self.halted.store(true, Ordering::Release);
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(Ordering::Acquire)
    }

    pub fn approvals(&self) -> &Arc<Approvals> {
        &self.approvals
    }

    pub fn roster(&self) -> &Arc<Roster> {
        &self.roster
    }

    pub fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    fn set_stale(&self, on: bool) {
        self.stale.store(on, Ordering::Release);
    }

    // a vouch is a prompt instead of an approval
    pub fn vouch_asks(&self) -> bool {
        self.vouch == Vouch::Ask
    }

    pub fn verdict(&self, key: &PeerKey) -> Verdict {
        let standing = self.approvals.standing(key);
        if matches!(standing, Standing::Denied(_)) {
            return Verdict::Denied;
        }
        if self.is_stale() {
            return Verdict::Unlisted;
        }
        let Some((m, plan_read_only)) = self.roster.member(key) else {
            return Verdict::Unlisted;
        };
        let role = m.role.ceiling();
        let name = member_name(&m.name);
        let ceiling = match standing {
            Standing::Approved(a) => a.ceiling,
            Standing::Unknown if self.is_own(key) => Ceiling::Editor,
            Standing::Unknown | Standing::Denied(_) => {
                return Verdict::Unknown {
                    name,
                    role,
                    plan_read_only,
                };
            }
        };
        Verdict::Approved {
            attach: Attach {
                name,
                read_only: role.min(ceiling) == Ceiling::Viewer || plan_read_only,
            },
            ceiling,
            role,
            plan_read_only,
        }
    }

    // `verify`: the guest has no pinned key for this host and must be shown the code
    pub fn outcome(&self, key: &PeerKey, verify: bool) -> Outcome {
        match self.verdict(key) {
            Verdict::Denied | Verdict::Unlisted => Outcome::Refuse,
            Verdict::Unknown {
                name,
                role,
                plan_read_only,
            } => Outcome::Ask(Approve::Code {
                name,
                role,
                plan_read_only,
            }),
            Verdict::Approved {
                attach,
                ceiling,
                role,
                plan_read_only,
            } if verify => Outcome::Ask(Approve::Code {
                name: attach.name,
                role: role.min(ceiling),
                plan_read_only,
            }),
            Verdict::Approved {
                attach,
                ceiling,
                role,
                ..
            } if role > ceiling && !self.is_own(key) => Outcome::Ask(Approve::Raise {
                attach,
                from: ceiling,
                to: role,
            }),
            Verdict::Approved { attach, .. } => Outcome::Admit(attach),
        }
    }

    // a guest may vouch for another machine up to its own rights: editor or owner, and never above its own ceiling
    pub fn vouch_check(&self, from: &PeerKey, ceiling: Ceiling) -> Result<(), &'static str> {
        match self.verdict(from) {
            Verdict::Approved {
                ceiling: mine,
                role,
                ..
            } => {
                if ceiling > mine {
                    Err("a vouch was refused: it asked for more than the voucher's own ceiling")
                } else if role.min(mine) != Ceiling::Editor {
                    Err(
                        "a vouch was refused: only an editor or owner guest may vouch for a machine",
                    )
                } else {
                    Ok(())
                }
            }
            Verdict::Denied | Verdict::Unlisted | Verdict::Unknown { .. } => {
                Err("a vouch was refused: the voucher is not admitted here")
            }
        }
    }
}

impl Admit for RelayAdmit {
    fn admitted(&self, key: &PeerKey) -> Option<Attach> {
        match self.verdict(key) {
            Verdict::Approved { attach, .. } => Some(attach),
            Verdict::Denied | Verdict::Unlisted | Verdict::Unknown { .. } => None,
        }
    }
}

// admits one expected key, never pairs: a cheap check after message 1, before any slot changes hands
struct SessionGate {
    admit: Arc<RelayAdmit>,
    expect: PeerKey,
}

impl Gate for SessionGate {
    fn mode(&mut self, m: HsMode) -> Result<(), Reject> {
        match m {
            HsMode::Resume => Ok(()),
            HsMode::Pair => Err(Reject::PairingDisabled),
        }
    }

    fn peer(&mut self, _: HsMode, key: &PeerKey, hello: &HsHello) -> Result<(), Reject> {
        if hello.role != Role::Guest || *key != self.expect {
            return Err(Reject::UnknownPeer);
        }
        match self.admit.verdict(key) {
            Verdict::Denied => Err(Reject::Denied),
            Verdict::Unlisted => Err(Reject::UnknownPeer),
            Verdict::Approved { .. } | Verdict::Unknown { .. } => Ok(()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct GuestMsg {
    pub session: String,
    pub key: PeerKey,
    pub secret: [u8; 32],
    pub stun: Vec<String>,
    pub resume: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ctl {
    Hello,
    Roster(Vec<(PeerKey, Member)>),
    Guest(GuestMsg),
    Revoke(PeerKey),
    Plan { read_only: bool },
    Bye(String),
    Other,
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

pub fn parse_roster(v: &Value) -> Vec<(PeerKey, Member)> {
    let Some(keys) = v.get("keys").and_then(Value::as_array) else {
        return Vec::new();
    };
    keys.iter()
        .filter_map(|e| {
            let key = PeerKey::from_b64(str_of(e, "key")?)?;
            Some((
                key,
                Member {
                    role: MemberRole::parse(str_of(e, "role").unwrap_or("")),
                    name: str_of(e, "name").unwrap_or("guest").to_owned(),
                },
            ))
        })
        .collect()
}

pub fn parse_ctl(text: &str) -> Ctl {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Ctl::Other;
    };
    match str_of(&v, "t") {
        Some("hello") => Ctl::Hello,
        Some("roster") => Ctl::Roster(parse_roster(&v)),
        Some("guest") => {
            let parsed = (|| {
                Some(GuestMsg {
                    session: str_of(&v, "session")?.to_owned(),
                    key: PeerKey::from_b64(str_of(&v, "key")?)?,
                    secret: direct::parse_secret(str_of(&v, "path_secret")?)?,
                    stun: v
                        .get("stun")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|s| s.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    resume: v.get("resume").and_then(Value::as_bool).unwrap_or(false),
                })
            })();
            parsed.map_or(Ctl::Other, Ctl::Guest)
        }
        Some("revoke") => str_of(&v, "key")
            .and_then(PeerKey::from_b64)
            .map_or(Ctl::Other, Ctl::Revoke),
        Some("plan") => Ctl::Plan {
            read_only: v.get("read_only").and_then(Value::as_bool).unwrap_or(false),
        },
        Some("bye") => Ctl::Bye(str_of(&v, "reason").unwrap_or("").to_owned()),
        _ => Ctl::Other,
    }
}

type Leg = (mpsc::UnboundedSender<String>, mpsc::Receiver<String>);

struct Active {
    // tells a replaced session's cleanup apart from the one that replaced it
    generation: u64,
    key: PeerKey,
    // a clone of the app end; shutting it down ends the session from the host side
    app: PairStream,
    legs: mpsc::UnboundedSender<Leg>,
    handle: PathHandle,
}

pub struct RelayCfg {
    pub account: Account,
    pub project_id: String,
    pub project: Name,
    pub identity: Arc<Identity>,
    // the store as read in this relay project, see `host_approvals`; the host's peer node reads the same one
    pub approvals: Arc<Approvals>,
    pub vouch: Vouch,
    pub bus: Arc<UiBus>,
    // asked to quit when the server ends hosting for good
    pub quit: Sender<UiCmd>,
}

struct Shared {
    account: Account,
    // changes when the server removed the project and it was made again under the same name
    project_id: Mutex<String>,
    hello: HsHello,
    identity: Arc<Identity>,
    roster: Arc<Roster>,
    admit: Arc<RelayAdmit>,
    // set while the control channel is down
    offline_since: Mutex<Option<Instant>>,
    heard: Heard,
    active: Mutex<HashMap<String, Active>>,
    // sessions holding a slot while their data leg connects, per guest key; locked after `active`
    opening: Mutex<HashMap<PeerKey, usize>>,
    next_gen: AtomicU64,
    incoming: Sender<Result<Incoming, NetError>>,
    revoke: Sender<PeerKey>,
    quit: Sender<UiCmd>,
    bus: Arc<UiBus>,
    fatal: Mutex<Option<String>>,
    // the server gave the project to another host or revoked this machine, so it is not this host's to delete
    deposed: AtomicBool,
    // the first attempt at the control channel came back, connected or not
    tried: AtomicBool,
    stop: watch::Sender<bool>,
    paths: Mutex<Option<HostPathHook>>,
}

// told about every guest session's path, with the guest's key, so a front end can show its carrier
pub type HostPathHook = Arc<dyn Fn(PeerKey, PathHandle) + Send + Sync>;

impl Shared {
    fn new(
        cfg: RelayCfg,
    ) -> (
        Arc<Self>,
        Receiver<Result<Incoming, NetError>>,
        Receiver<PeerKey>,
    ) {
        let (inc_tx, inc_rx) = bounded(INCOMING_QUEUE);
        let (rev_tx, rev_rx) = unbounded();
        let (stop, _) = watch::channel(false);
        let roster = Arc::new(Roster::default());
        let admit = Arc::new(
            RelayAdmit::new(roster.clone(), cfg.approvals, cfg.vouch).with_own(cfg.identity.id()),
        );
        let shared = Arc::new(Self {
            account: cfg.account,
            project_id: Mutex::new(cfg.project_id),
            hello: HsHello {
                proto: PROTO,
                role: Role::Host,
                name: cfg.project,
                verify: false,
            },
            identity: cfg.identity,
            roster,
            admit,
            offline_since: Mutex::new(None),
            heard: Heard::default(),
            active: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
            next_gen: AtomicU64::new(1),
            incoming: inc_tx,
            revoke: rev_tx,
            quit: cfg.quit,
            bus: cfg.bus,
            fatal: Mutex::new(None),
            deposed: AtomicBool::new(false),
            tried: AtomicBool::new(false),
            stop,
            paths: Mutex::new(None),
        });
        (shared, inc_rx, rev_rx)
    }

    fn ws_path(&self, tail: &str) -> String {
        self.account
            .cfg()
            .ws_url(&format!("/ws/projects/{}/{tail}", lock(&self.project_id)))
    }

    fn serve(&self, id: Option<&str>) {
        let serves = id.map(|id| session::project_ref(&self.account.url, id));
        self.bus.update(|s| s.serves = serves);
    }

    fn online(&self, on: bool, now: Instant) {
        {
            let mut since = lock(&self.offline_since);
            if on {
                *since = None;
            } else if since.is_none() {
                *since = Some(now);
            }
        }
        self.bus.update(|s| {
            s.hints.retain(|h| *h != HINT_OFFLINE);
            if !on {
                s.hint(HINT_OFFLINE);
            }
        });
    }

    // fails closed: past the grace every session on every carrier is cut, and nothing attaches until a fresh roster; true when it cut
    fn grace(&self, now: Instant) -> bool {
        let since = *lock(&self.offline_since);
        let over = since.is_some_and(|t| now.saturating_duration_since(t) >= CTL_GRACE);
        if !over || self.admit.is_stale() {
            return false;
        }
        self.admit.set_stale(true);
        self.shutdown_where(|_| true);
        true
    }

    // a front that is gone leaves none of its own hints on a console that keeps running
    fn clear_hints(&self) {
        self.bus.update(|s| {
            s.hints
                .retain(|h| *h != HINT_OFFLINE && *h != HINT_READ_ONLY);
        });
    }

    fn plan_hint(&self, read_only: bool) {
        self.bus.update(|s| {
            s.hints.retain(|h| *h != HINT_READ_ONLY);
            if read_only {
                s.hint(HINT_READ_ONLY);
            }
        });
    }

    fn fail(&self, why: String) {
        *lock(&self.fatal) = Some(why);
        let _ = self.quit.try_send(UiCmd::Quit);
    }

    fn is_fatal(&self) -> bool {
        lock(&self.fatal).is_some()
    }

    fn shutdown_where(&self, pick: impl Fn(&Active) -> bool) {
        for a in lock(&self.active).values().filter(|a| pick(a)) {
            let _ = a.app.shutdown(Shutdown::Both);
        }
    }

    // a slot for a new session of `key`, held until it is in `active` or given up
    fn reserve(self: &Arc<Self>, key: PeerKey) -> Option<Opening> {
        let active = lock(&self.active);
        let mut opening = lock(&self.opening);
        let total = active.len() + opening.values().sum::<usize>();
        let mine = active.values().filter(|a| a.key == key).count()
            + opening.get(&key).copied().unwrap_or(0);
        if total >= ACTIVE_MAX || mine >= PEER_MAX {
            return None;
        }
        *opening.entry(key).or_default() += 1;
        Some(Opening {
            sh: self.clone(),
            key,
        })
    }

    // ends the session `id` from the host side unless a newer one took its place
    fn end_session(&self, id: &str, generation: u64) {
        let mut active = lock(&self.active);
        if active.get(id).is_some_and(|a| a.generation == generation)
            && let Some(a) = active.remove(id)
        {
            let _ = a.app.shutdown(Shutdown::Both);
        }
    }

    // a revoked key loses its live session and any one still handshaking, so it cannot attach afterwards
    fn drop_key(&self, key: &PeerKey) {
        let _ = self.revoke.send(*key);
        self.shutdown_where(|a| a.key == *key);
    }

    fn apply(&self, msg: Ctl) -> bool {
        match msg {
            Ctl::Hello | Ctl::Other => {}
            Ctl::Roster(list) => {
                let diff = self.roster.replace(list);
                self.admit.set_stale(false);
                for k in &diff.removed {
                    self.drop_key(k);
                }
                for k in &diff.changed {
                    self.shutdown_where(|a| a.key == *k);
                }
            }
            Ctl::Revoke(k) => {
                self.roster.remove(&k);
                self.drop_key(&k);
            }
            Ctl::Plan { read_only } => {
                if self.roster.set_plan_read_only(read_only) {
                    self.plan_hint(read_only);
                    // sessions re-attach through the roster, which now answers read-only
                    self.shutdown_where(|_| true);
                }
            }
            Ctl::Bye(reason) => {
                let why = match reason.as_str() {
                    "revoked" => Some("this machine was revoked; run `proj login`"),
                    "plan" => Some("the plan for this project ended"),
                    "deleted" => Some("the project was deleted"),
                    _ => None,
                };
                if reason == "revoked" {
                    self.deposed.store(true, Ordering::Release);
                }
                if let Some(w) = why {
                    self.fail(w.to_owned());
                }
                return false;
            }
            Ctl::Guest(_) => {}
        }
        true
    }
}

struct Opening {
    sh: Arc<Shared>,
    key: PeerKey,
}

impl Drop for Opening {
    fn drop(&mut self) {
        let mut opening = lock(&self.sh.opening);
        if let Some(n) = opening.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                opening.remove(&self.key);
            }
        }
    }
}

// the running relay host; `stop` ends the control connection and every guest session
#[derive(Clone)]
pub struct RelayHost(Arc<Shared>);

impl RelayHost {
    pub fn stop(&self) {
        self.0.admit.halt();
        self.0.stop.send_replace(true);
        self.0.shutdown_where(|_| true);
        self.0.clear_hints();
        self.0.serve(None);
    }

    // why hosting ended on the server's side, if it did
    pub fn fatal(&self) -> Option<String> {
        lock(&self.0.fatal).clone()
    }

    // the server gave the project to another host or revoked this machine: the project is not this host's to delete
    pub fn deposed(&self) -> bool {
        self.0.deposed.load(Ordering::Acquire)
    }

    // the control channel is up, or could not be reached and is being retried; a refusal is `fatal` instead
    pub fn tried(&self) -> bool {
        self.0.tried.load(Ordering::Acquire)
    }

    pub fn roster(&self) -> Arc<Roster> {
        self.0.roster.clone()
    }

    pub fn admit(&self) -> Arc<RelayAdmit> {
        self.0.admit.clone()
    }

    // reports the sessions already running and every one that starts later
    pub fn watch_paths(&self, hook: HostPathHook) {
        let live: Vec<(PeerKey, PathHandle)> = lock(&self.0.active)
            .values()
            .map(|a| (a.key, a.handle.clone()))
            .collect();
        *lock(&self.0.paths) = Some(hook.clone());
        for (k, h) in live {
            hook(k, h);
        }
    }
}

pub fn start(cfg: RelayCfg) -> io::Result<(Front, RelayHost)> {
    let (front, host) = start_front(cfg)?;
    Ok((Front::Cloud(front), host))
}

// the approvals of a relay project this account hosts under the name it chose: its sessions share them, no other
// project, server or owner does
pub fn host_approvals(approvals: &Approvals, acct: &Account, project: &str) -> Arc<Approvals> {
    approvals.in_relay(
        url_host(&acct.url),
        &format!("owner:{}", acct.user_id),
        project,
    )
}

// the relay side alone, for a lan host that goes online while it runs
pub fn start_front(cfg: RelayCfg) -> io::Result<(RelayFront, RelayHost)> {
    if cfg.approvals.scope().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a relay host reads approvals in its own project, never the lan's",
        ));
    }
    let (shared, incoming, revoke) = Shared::new(cfg);
    shared.serve(Some(&lock(&shared.project_id)));
    rt::spawn(control(shared.clone()))?;
    rt::spawn(grace_watch(shared.clone()))?;
    let front = RelayFront {
        incoming,
        relay: shared.admit.clone(),
        revoke,
    };
    Ok((front, RelayHost(shared)))
}

fn status_message(sh: &Shared, status: u16) -> String {
    match status {
        401 => "not signed in; run `proj login`".to_owned(),
        402 => format!(
            "a paid plan is required to host cloud projects; subscribe at {}",
            sh.account.cfg().pricing_url()
        ),
        403 => "this project is hosted by another machine".to_owned(),
        _ => "the project does not exist any more".to_owned(),
    }
}

async fn control(sh: Arc<Shared>) {
    let mut stop = sh.stop.subscribe();
    let mut backoff = CTL_MIN;
    let mut was_online = false;
    loop {
        if *stop.borrow() {
            return;
        }
        let url = sh.ws_path("host");
        match ctl_connect(&url, &sh.account.token, sh.heard.clone()).await {
            Ok(ports) => {
                was_online = true;
                backoff = CTL_MIN;
                sh.online(true, Instant::now());
                sh.tried.store(true, Ordering::Release);
                run_control(&sh, ports, &mut stop).await;
                if sh.is_fatal() || *stop.borrow() {
                    return;
                }
                sh.online(false, Instant::now());
            }
            Err(WsError::Status(404)) if was_online => {
                let (since, heard) = (*lock(&sh.offline_since), *lock(&sh.heard));
                if !reapable(since, heard, Instant::now(), SystemTime::now()) {
                    sh.fail("the project was deleted".to_owned());
                    return;
                }
                if !renew(&sh, &mut stop).await {
                    return;
                }
                backoff = CTL_MIN;
                continue;
            }
            Err(WsError::Status(s @ 401..=404)) => {
                if s == 403 {
                    sh.deposed.store(true, Ordering::Release);
                }
                sh.fail(status_message(&sh, s));
                return;
            }
            Err(_) => {
                sh.online(false, Instant::now());
                sh.tried.store(true, Ordering::Release);
            }
        }
        tokio::select! {
            () = sleep(backoff) => {}
            _ = stop.changed() => {}
        }
        backoff = (backoff * 2).min(CTL_MAX);
    }
}

// a project is reaped only after its host was gone for the whole grace, so a shorter absence that ends in a 404
// means the owner deleted it. the monotonic clock stands still while the machine sleeps, so the wall clock counts too
fn reapable(
    offline_since: Option<Instant>,
    heard: Option<SystemTime>,
    now: Instant,
    wall: SystemTime,
) -> bool {
    offline_since.is_some_and(|t| {
        let slept = heard
            .and_then(|h| wall.duration_since(h).ok())
            .unwrap_or_default();
        now.saturating_duration_since(t).max(slept) >= Duration::from_secs(session::REAP_SECS)
    })
}

// the project is gone after a long absence: the server reaped it or the owner deleted it, which a 404 does not tell
// apart. the same name is registered again, a few tries
async fn renew(sh: &Arc<Shared>, stop: &mut watch::Receiver<bool>) -> bool {
    let name = sh.hello.name.as_str().to_owned();
    let mut last = String::new();
    for attempt in 0..RENEW_TRIES {
        let (acct, name, old) = (
            sh.account.clone(),
            name.clone(),
            lock(&sh.project_id).clone(),
        );
        let made =
            tokio::task::spawn_blocking(move || session::renew_relay_project(&acct, &name, &old))
                .await;
        match made {
            Ok(Ok(p)) => {
                sh.serve(Some(&p.id));
                *lock(&sh.project_id) = p.id;
                let why = format!(
                    "relay project '{}' was removed or reaped while this host was offline; it was made again under the same name",
                    sh.hello.name.as_str()
                );
                sh.bus.update(|s| s.alert(why));
                return true;
            }
            Ok(Err(e)) if !transient(&e) => {
                sh.fail(format!(
                    "the relay project could not be registered again: {e}"
                ));
                return false;
            }
            Ok(Err(e)) => last = e.to_string(),
            Err(e) => last = e.to_string(),
        }
        tokio::select! {
            () = sleep(RENEW_PAUSE * (attempt + 1)) => {}
            _ = stop.changed() => {}
        }
        if *stop.borrow() {
            return false;
        }
    }
    sh.fail(format!(
        "the server removed the relay project and registering it again failed: {last}"
    ));
    false
}

fn transient(e: &RegisterError) -> bool {
    matches!(
        e,
        RegisterError::Api(ApiError::Transport(_))
            | RegisterError::Api(ApiError::Status {
                status: 500..=599,
                ..
            })
    )
}

async fn grace_watch(sh: Arc<Shared>) {
    let mut stop = sh.stop.subscribe();
    loop {
        tokio::select! {
            () = sleep(GRACE_TICK) => {}
            _ = stop.changed() => {}
        }
        if *stop.borrow() {
            return;
        }
        sh.grace(Instant::now());
    }
}

async fn run_control(sh: &Arc<Shared>, ports: CtlPorts, stop: &mut watch::Receiver<bool>) {
    // the sender stays bound for as long as the socket is read
    let CtlPorts {
        text_tx: _text_tx,
        mut text_rx,
    } = ports;
    loop {
        tokio::select! {
            t = text_rx.recv() => match t {
                Some(t) => match parse_ctl(&t) {
                    Ctl::Guest(g) => {
                        let sh = sh.clone();
                        tokio::spawn(open_leg(sh, g));
                    }
                    msg => {
                        if !sh.apply(msg) {
                            return;
                        }
                    }
                },
                None => return,
            },
            _ = stop.changed() => return,
        }
    }
}

// keeps the signalling of one session pointed at its newest data leg
async fn keep_host(
    handle: PathHandle,
    mut legs: mpsc::UnboundedReceiver<Leg>,
    in_tx: watch::Sender<Option<direct::Cand>>,
    mut out_rx: mpsc::Receiver<String>,
) {
    let mut cur: Option<Leg> = None;
    loop {
        tokio::select! {
            l = legs.recv() => match l {
                Some(l) => cur = Some(l),
                None => return,
            },
            () = async {
                match cur.as_mut() {
                    Some((tx, rx)) => direct::pump(tx, rx, &mut out_rx, &in_tx).await,
                    None => std::future::pending::<()>().await,
                }
            } => cur = None,
            () = direct::ended(&handle) => return,
        }
    }
}

async fn open_leg(sh: Arc<Shared>, g: GuestMsg) {
    if matches!(
        sh.admit.verdict(&g.key),
        Verdict::Denied | Verdict::Unlisted
    ) {
        return;
    }
    let Some(session) = direct::parse_session(&g.session) else {
        return;
    };
    let resumes = g.resume
        && lock(&sh.active)
            .get(&g.session)
            .is_some_and(|a| a.key == g.key);
    // a new session holds its slot from before the connect, so connects in flight count against the caps
    let slot = if resumes {
        None
    } else {
        match sh.reserve(g.key) {
            Some(s) => Some(s),
            None => return,
        }
    };
    let Ok(ports) = ws_connect(
        &sh.ws_path(&format!("host/{}", g.session)),
        &sh.account.token,
    )
    .await
    else {
        return;
    };
    let WsPorts {
        link,
        text_tx,
        text_rx,
    } = ports;

    if resumes {
        let found = lock(&sh.active)
            .get(&g.session)
            .filter(|a| a.key == g.key)
            .map(|a| (a.handle.clone(), a.legs.clone()));
        if let Some((handle, legs)) = found
            && handle.attach(CarrierId::Relay, link)
        {
            let _ = legs.send((text_tx, text_rx));
        }
        return;
    }

    let Ok((app, drv)) = crate::sys::ipc::pair() else {
        return;
    };
    let Ok(app_ctl) = app.try_clone() else {
        return;
    };
    let (handle, carriers) = driver::channel();
    if driver::spawn_session(drv, carriers, PathRole::Host).is_err() {
        return;
    }
    handle.attach(CarrierId::Relay, link);
    let (legs_tx, legs_rx) = mpsc::unbounded_channel();
    let _ = legs_tx.send((text_tx, text_rx));
    let (in_tx, in_rx) = watch::channel(None);
    let (out_tx, out_rx) = mpsc::channel(direct::OUT_QUEUE);
    tokio::spawn(keep_host(handle.clone(), legs_rx, in_tx, out_rx));
    let params = Params {
        role: PathRole::Host,
        session,
        secret: g.secret,
        stun: g.stun,
    };
    tokio::spawn(direct::run(
        params,
        handle.clone(),
        Signals {
            tx: out_tx,
            rx: in_rx,
        },
    ));

    let generation = sh.next_gen.fetch_add(1, Ordering::Relaxed);
    let replaced = lock(&sh.active).insert(
        g.session.clone(),
        Active {
            generation,
            key: g.key,
            app: app_ctl,
            legs: legs_tx,
            handle: handle.clone(),
        },
    );
    drop(slot);
    if let Some(old) = replaced {
        let _ = old.app.shutdown(Shutdown::Both);
    }
    let hook = lock(&sh.paths).clone();
    if let Some(hook) = hook {
        hook(g.key, handle.clone());
    }
    let (cleanup, id) = (sh.clone(), g.session.clone());
    tokio::spawn(async move {
        direct::ended(&handle).await;
        let mut active = lock(&cleanup.active);
        if active.get(&id).is_some_and(|a| a.generation == generation) {
            active.remove(&id);
        }
    });

    let (hs, key, id) = (sh.clone(), g.key, g.session.clone());
    let spawned = thread::Builder::new()
        .name("proj-relay-hs".into())
        .spawn(move || handshake_or_end(&hs, app, key, &id, generation));
    if spawned.is_err() {
        sh.end_session(&g.session, generation);
    }
}

// a session whose handshake fails or times out is ended, which frees its slot and its app end
fn handshake_or_end(sh: &Shared, app: PairStream, key: PeerKey, id: &str, generation: u64) {
    if !handshake(sh, app, key) {
        sh.end_session(id, generation);
    }
}

// runs on its own thread because the noise handshake blocks; false when the session did not reach the engine
fn handshake(sh: &Shared, app: PairStream, key: PeerKey) -> bool {
    let mut gate = SessionGate {
        admit: sh.admit.clone(),
        expect: key,
    };
    let Ok((sess, _mode)) = accept_stream(app, &sh.identity, &sh.hello, &mut gate) else {
        return false;
    };
    // decided again now that message 3 opened: a deny or a roster change since the gate holds
    let inc = match sh.admit.outcome(&sess.link.peer(), sess.hello.verify) {
        Outcome::Refuse => {
            sess.link.close(CloseReason::Revoked);
            return false;
        }
        Outcome::Admit(attach) => Incoming::Admitted(sess, attach),
        Outcome::Ask(ask) => Incoming::Approval(sess, ask),
    };
    sh.incoming.send(Ok(inc)).is_ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::cloud::dialer::{CloudDialer, Pins};
    use crate::crypto::approvals::{Approval, Via};
    use crate::crypto::trust::{PublicKeys, hex, test_keys};
    use crate::net::conn::{Dial, In, dial_stream};
    #[cfg(unix)]
    use crate::net::conn::{Dialer, Session};
    use crate::proto::{Msg, hs::PairStep};
    use serde_json::json;
    use std::io::Read;

    fn key(n: u8) -> PeerKey {
        PeerKey([n; 32])
    }

    // a real key id, which an approval needs
    fn pk(n: u8) -> PeerKey {
        test_keys(n).id()
    }

    fn member(role: MemberRole, name: &str) -> Member {
        Member {
            role,
            name: name.into(),
        }
    }

    fn guest_hello(n: &str) -> HsHello {
        HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: Name::new(n).unwrap(),
            verify: false,
        }
    }

    pub(crate) struct TmpDir(pub(crate) std::path::PathBuf);

    impl TmpDir {
        pub(crate) fn new() -> Self {
            let mut r = [0u8; 8];
            getrandom::fill(&mut r).unwrap();
            let d = std::env::temp_dir().join(format!("proj-relay-{}", hex(&r)));
            crate::sys::private::create_new_dir(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn approval_of(public: &PublicKeys, ceiling: Ceiling, via: Via) -> Approval {
        Approval {
            key: public.id(),
            public: public.clone(),
            ceiling,
            name: Name::new("approved").unwrap(),
            added_unix: 1,
            via,
        }
    }

    fn approve(a: &Approvals, n: u8, ceiling: Ceiling) {
        a.approve(approval_of(&test_keys(n), ceiling, Via::Sas))
            .unwrap();
    }

    const SERVER: &str = "proj.test";
    const PROJECT: &str = "web";
    const OWNER: &str = "owner:u1";

    fn relay_admit(vouch: Vouch) -> (TmpDir, Arc<Roster>, RelayAdmit) {
        let t = TmpDir::new();
        let approvals = Approvals::load(&t.0)
            .unwrap()
            .in_relay(SERVER, OWNER, PROJECT);
        let roster = Arc::new(Roster::default());
        let ra = RelayAdmit::new(roster.clone(), approvals, vouch);
        (t, roster, ra)
    }

    #[test]
    fn roles_decide_read_only_and_unknown_roles_are_viewers() {
        let (_t, r, ra) = relay_admit(Vouch::Auto);
        for n in [1, 2, 3] {
            approve(ra.approvals(), n, Ceiling::Editor);
        }
        r.replace(vec![
            (pk(1), member(MemberRole::Owner, "o")),
            (pk(2), member(MemberRole::Editor, "e")),
            (pk(3), member(MemberRole::Viewer, "v")),
        ]);
        assert!(!ra.admitted(&pk(1)).unwrap().read_only);
        assert!(!ra.admitted(&pk(2)).unwrap().read_only);
        assert!(ra.admitted(&pk(3)).unwrap().read_only);
        assert!(ra.admitted(&pk(9)).is_none());
        assert_eq!(MemberRole::parse("admin"), MemberRole::Viewer);
        assert_eq!(MemberRole::parse("editor"), MemberRole::Editor);
        assert_eq!(ra.admitted(&pk(2)).unwrap().name.as_str(), "e");
    }

    #[test]
    fn a_read_only_plan_makes_every_attach_read_only_until_lifted() {
        let (_t, r, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 2, Ceiling::Editor);
        r.replace(vec![(pk(2), member(MemberRole::Editor, "e"))]);
        assert!(r.set_plan_read_only(true));
        assert!(!r.set_plan_read_only(true));
        assert!(ra.admitted(&pk(2)).unwrap().read_only);
        assert!(r.set_plan_read_only(false));
        assert!(!ra.admitted(&pk(2)).unwrap().read_only);
    }

    #[test]
    fn replacing_the_roster_reports_removed_and_re_roled_keys() {
        let r = Roster::default();
        r.replace(vec![
            (key(1), member(MemberRole::Editor, "a")),
            (key(2), member(MemberRole::Editor, "b")),
            (key(3), member(MemberRole::Viewer, "c")),
        ]);
        let d = r.replace(vec![
            (key(1), member(MemberRole::Viewer, "a")),
            (key(2), member(MemberRole::Editor, "renamed")),
            (key(4), member(MemberRole::Editor, "d")),
        ]);
        assert_eq!(d.removed, vec![key(3)]);
        assert_eq!(d.changed, vec![key(1)]);
        assert_eq!(r.len(), 3);
        assert!(r.remove(&key(4)));
        assert!(!r.remove(&key(4)));
    }

    #[test]
    fn an_unusable_member_name_falls_back_to_guest() {
        let (_t, r, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 1, Ceiling::Editor);
        r.replace(vec![(pk(1), member(MemberRole::Editor, ""))]);
        assert_eq!(ra.admitted(&pk(1)).unwrap().name.as_str(), "guest");
    }

    #[test]
    fn the_roster_alone_admits_nobody_and_approval_alone_admits_nobody() {
        let (_t, r, ra) = relay_admit(Vouch::Auto);
        r.replace(vec![(pk(1), member(MemberRole::Owner, "laptop"))]);
        assert!(ra.admitted(&pk(1)).is_none(), "a roster key was admitted");
        match ra.outcome(&pk(1), false) {
            Outcome::Ask(Approve::Code { name, role, .. }) => {
                assert_eq!(name.as_str(), "laptop");
                assert_eq!(role, Ceiling::Editor);
            }
            other => panic!("{other:?}"),
        }
        approve(ra.approvals(), 2, Ceiling::Editor);
        assert!(ra.admitted(&pk(2)).is_none(), "an approval off the roster");
        assert!(matches!(ra.outcome(&pk(2), false), Outcome::Refuse));

        approve(ra.approvals(), 1, Ceiling::Editor);
        assert!(!ra.admitted(&pk(1)).unwrap().read_only);
        assert!(matches!(ra.outcome(&pk(1), false), Outcome::Admit(_)));
        // a guest without a pinned host key is always shown the code, even when approved
        assert!(matches!(
            ra.outcome(&pk(1), true),
            Outcome::Ask(Approve::Code {
                role: Ceiling::Editor,
                ..
            })
        ));
    }

    #[test]
    fn a_ceiling_clamps_the_roster_role_and_a_higher_role_asks_to_raise() {
        let (_t, r, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 1, Ceiling::Viewer);
        r.replace(vec![(pk(1), member(MemberRole::Editor, "laptop"))]);
        assert!(ra.admitted(&pk(1)).unwrap().read_only);
        match ra.outcome(&pk(1), false) {
            Outcome::Ask(Approve::Raise { attach, from, to }) => {
                assert!(
                    attach.read_only,
                    "the session runs at the ceiling meanwhile"
                );
                assert_eq!((from, to), (Ceiling::Viewer, Ceiling::Editor));
            }
            other => panic!("{other:?}"),
        }
        // the server lowering a role is taken at once
        r.replace(vec![(pk(1), member(MemberRole::Viewer, "laptop"))]);
        approve(ra.approvals(), 1, Ceiling::Editor);
        assert!(ra.admitted(&pk(1)).unwrap().read_only);
        assert!(matches!(ra.outcome(&pk(1), false), Outcome::Admit(_)));
        // asked to show the code, the role offered never exceeds the ceiling
        approve(ra.approvals(), 1, Ceiling::Viewer);
        r.replace(vec![(pk(1), member(MemberRole::Owner, "laptop"))]);
        assert!(matches!(
            ra.outcome(&pk(1), true),
            Outcome::Ask(Approve::Code {
                role: Ceiling::Viewer,
                ..
            })
        ));
    }

    #[test]
    fn a_deny_wins_over_roster_and_approval_and_survives_a_restart() {
        let (t, r, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 1, Ceiling::Editor);
        r.replace(vec![(pk(1), member(MemberRole::Editor, "laptop"))]);
        assert!(ra.admitted(&pk(1)).is_some());
        ra.approvals()
            .deny(&pk(1), Name::new("laptop").unwrap(), 5)
            .unwrap();
        assert!(matches!(ra.verdict(&pk(1)), Verdict::Denied));
        assert!(matches!(ra.outcome(&pk(1), true), Outcome::Refuse));

        let again = RelayAdmit::new(
            r.clone(),
            Approvals::load(&t.0)
                .unwrap()
                .in_relay(SERVER, OWNER, PROJECT),
            Vouch::Auto,
        );
        assert!(matches!(again.verdict(&pk(1)), Verdict::Denied));
        assert!(again.admitted(&pk(1)).is_none());
        let mut gate = SessionGate {
            admit: Arc::new(again),
            expect: pk(1),
        };
        assert_eq!(
            gate.peer(HsMode::Resume, &pk(1), &guest_hello("g")),
            Err(Reject::Denied)
        );
        // approving again is refused until the deny is lifted
        assert_eq!(
            ra.approvals()
                .approve(approval_of(&test_keys(1), Ceiling::Editor, Via::Sas))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn a_deny_written_by_another_process_is_seen_without_a_restart() {
        let (t, r, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 1, Ceiling::Editor);
        r.replace(vec![(pk(1), member(MemberRole::Editor, "laptop"))]);
        assert!(ra.admitted(&pk(1)).is_some());
        let other = Approvals::load(&t.0).unwrap();
        other.deny(&pk(1), Name::new("laptop").unwrap(), 9).unwrap();
        assert!(matches!(ra.verdict(&pk(1)), Verdict::Denied));
        other.allow("laptop").unwrap();
        assert!(
            matches!(ra.verdict(&pk(1)), Verdict::Unknown { .. }),
            "a lifted deny needs a fresh approval"
        );
    }

    #[test]
    fn an_approval_for_another_project_or_the_lan_never_admits() {
        let (t, r, ra) = relay_admit(Vouch::Auto);
        let lan = Approvals::load(&t.0).unwrap();
        lan.in_relay(SERVER, OWNER, "other")
            .approve(approval_of(&test_keys(1), Ceiling::Editor, Via::Local))
            .unwrap();
        lan.approve(approval_of(&test_keys(2), Ceiling::Editor, Via::Sas))
            .unwrap();
        r.replace(vec![
            (pk(1), member(MemberRole::Editor, "planted")),
            (pk(2), member(MemberRole::Editor, "lan box")),
        ]);
        for k in [pk(1), pk(2)] {
            assert!(ra.admitted(&k).is_none());
            assert!(matches!(ra.verdict(&k), Verdict::Unknown { .. }));
            assert!(matches!(
                ra.outcome(&k, false),
                Outcome::Ask(Approve::Code { .. })
            ));
            assert!(ra.vouch_check(&k, Ceiling::Viewer).is_err());
        }
        approve(ra.approvals(), 1, Ceiling::Editor);
        assert!(ra.admitted(&pk(1)).is_some());
        // a later session of the same relay project, with a new id, still admits it
        let next = RelayAdmit::new(r.clone(), lan.in_relay(SERVER, OWNER, PROJECT), Vouch::Auto);
        assert!(next.admitted(&pk(1)).is_some());
        assert_eq!(lan.ceiling(&pk(1)), None);
    }

    #[test]
    fn vouches_are_taken_from_editors_up_to_their_own_ceiling() {
        let (_t, r, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 1, Ceiling::Editor);
        approve(ra.approvals(), 2, Ceiling::Editor);
        approve(ra.approvals(), 3, Ceiling::Viewer);
        r.replace(vec![
            (pk(1), member(MemberRole::Editor, "editor")),
            (pk(2), member(MemberRole::Viewer, "viewer")),
            (pk(3), member(MemberRole::Owner, "capped")),
            (pk(4), member(MemberRole::Owner, "stranger")),
        ]);
        assert_eq!(ra.vouch_check(&pk(1), Ceiling::Editor), Ok(()));
        assert_eq!(ra.vouch_check(&pk(1), Ceiling::Viewer), Ok(()));
        assert!(
            ra.vouch_check(&pk(2), Ceiling::Viewer)
                .unwrap_err()
                .contains("editor or owner")
        );
        assert!(
            ra.vouch_check(&pk(3), Ceiling::Editor)
                .unwrap_err()
                .contains("own ceiling")
        );
        assert!(ra.vouch_check(&pk(3), Ceiling::Viewer).is_err());
        assert!(
            ra.vouch_check(&pk(4), Ceiling::Viewer)
                .unwrap_err()
                .contains("not admitted")
        );
        assert!(!ra.vouch_asks());
        let (_t2, _r2, asking) = relay_admit(Vouch::Ask);
        assert!(asking.vouch_asks());
    }

    #[test]
    fn the_gate_refuses_pairing_strangers_and_hosts() {
        let (_t, roster, ra) = relay_admit(Vouch::Auto);
        approve(ra.approvals(), 1, Ceiling::Editor);
        roster.replace(vec![
            (pk(1), member(MemberRole::Editor, "a")),
            (pk(2), member(MemberRole::Editor, "b")),
        ]);
        let admit = Arc::new(ra);
        let mut gate = SessionGate {
            admit: admit.clone(),
            expect: pk(1),
        };
        assert_eq!(gate.mode(HsMode::Pair), Err(Reject::PairingDisabled));
        assert_eq!(gate.mode(HsMode::Resume), Ok(()));
        let hello = guest_hello("g");
        assert_eq!(gate.peer(HsMode::Resume, &pk(1), &hello), Ok(()));
        assert_eq!(
            gate.peer(HsMode::Resume, &pk(2), &hello),
            Err(Reject::UnknownPeer)
        );
        assert_eq!(
            gate.peer(HsMode::Resume, &pk(7), &hello),
            Err(Reject::UnknownPeer)
        );
        let host = HsHello {
            role: Role::Host,
            ..hello
        };
        assert_eq!(
            gate.peer(HsMode::Resume, &pk(1), &host),
            Err(Reject::UnknownPeer)
        );
        // a roster key not yet approved passes the cheap check: its user is asked after message 3
        let mut first = SessionGate {
            admit: admit.clone(),
            expect: pk(2),
        };
        assert_eq!(
            first.peer(HsMode::Resume, &pk(2), &guest_hello("b")),
            Ok(())
        );
        roster.remove(&pk(1));
        assert_eq!(
            gate.peer(HsMode::Resume, &pk(1), &guest_hello("g")),
            Err(Reject::UnknownPeer)
        );
    }

    #[test]
    fn control_messages_parse() {
        let k = key(4).to_b64();
        let secret = key(5).to_b64();
        let roster = json!({"t":"roster","keys":[
            {"key": k, "role": "viewer", "name": "laptop"},
            {"key": "garbage", "role": "owner", "name": "x"},
            {"key": key(6).to_b64()},
        ]})
        .to_string();
        match parse_ctl(&roster) {
            Ctl::Roster(list) => {
                assert_eq!(list.len(), 2);
                assert_eq!(list[0], (key(4), member(MemberRole::Viewer, "laptop")));
                assert_eq!(list[1].1.role, MemberRole::Viewer);
                assert_eq!(list[1].1.name, "guest");
            }
            other => panic!("{other:?}"),
        }
        let guest = json!({"t":"guest","session":"s-1","key":k,"name":"laptop","user":"a@b.c",
            "role":"editor","path_secret":secret,"stun":["stun.example:3478"],"resume":true})
        .to_string();
        assert_eq!(
            parse_ctl(&guest),
            Ctl::Guest(GuestMsg {
                session: "s-1".into(),
                key: key(4),
                secret: [5; 32],
                stun: vec!["stun.example:3478".into()],
                resume: true,
            })
        );
        let bare = json!({"t":"guest","session":"s-2","key":k,"path_secret":secret}).to_string();
        match parse_ctl(&bare) {
            Ctl::Guest(g) => assert!(!g.resume && g.stun.is_empty()),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse_ctl(&json!({"t":"guest","session":"s","key":k}).to_string()),
            Ctl::Other
        );
        assert_eq!(
            parse_ctl(&json!({"t":"revoke","key":k}).to_string()),
            Ctl::Revoke(key(4))
        );
        assert_eq!(parse_ctl(r#"{"t":"revoke","key":"x"}"#), Ctl::Other);
        assert_eq!(
            parse_ctl(r#"{"t":"plan","read_only":true}"#),
            Ctl::Plan { read_only: true }
        );
        assert_eq!(
            parse_ctl(r#"{"t":"bye","reason":"plan"}"#),
            Ctl::Bye("plan".into())
        );
        assert_eq!(parse_ctl(r#"{"t":"hello","project":"p"}"#), Ctl::Hello);
        assert_eq!(parse_ctl("nope"), Ctl::Other);
    }

    #[test]
    fn a_relay_host_refuses_to_read_approvals_as_the_lan() {
        let (bus, _wake) = UiBus::new(Role::Host);
        let (quit, _quit_rx) = bounded(4);
        let t = TmpDir::new();
        let acct = Account {
            url: "https://proj.sh".into(),
            machine_id: "m".into(),
            token: "pjm_t".into(),
            email: String::new(),
            user_id: "u1".into(),
        };
        let store = Approvals::load(&t.0).unwrap();
        let scoped = host_approvals(&store, &acct, "web");
        assert_eq!(
            scoped.scope(),
            store.in_relay("proj.sh", "owner:u1", "web").scope()
        );
        assert_ne!(
            scoped.scope(),
            host_approvals(
                &store,
                &Account {
                    user_id: "u2".into(),
                    ..acct.clone()
                },
                "web"
            )
            .scope()
        );
        let cfg = RelayCfg {
            account: acct,
            project_id: "p1".into(),
            project: Name::new("web").unwrap(),
            identity: Arc::new(Identity::generate().unwrap()),
            approvals: store.lan(),
            vouch: Vouch::Auto,
            bus,
            quit,
        };
        assert_eq!(
            start_front(cfg).err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
    }

    type SharedParts = (
        Arc<Shared>,
        Receiver<Result<Incoming, NetError>>,
        Receiver<PeerKey>,
        Receiver<UiCmd>,
        TmpDir,
    );

    fn shared() -> SharedParts {
        shared_on(Account {
            url: "http://127.0.0.1:1".into(),
            machine_id: "m".into(),
            token: "pjm_t".into(),
            email: String::new(),
            user_id: String::new(),
        })
    }

    fn shared_on(account: Account) -> SharedParts {
        let (bus, _wake) = UiBus::new(Role::Host);
        let (quit, quit_rx) = bounded(4);
        let t = TmpDir::new();
        let cfg = RelayCfg {
            account,
            project_id: "p1".into(),
            project: Name::new("proj").unwrap(),
            identity: Arc::new(Identity::generate().unwrap()),
            approvals: Approvals::load(&t.0)
                .unwrap()
                .in_relay(SERVER, OWNER, PROJECT),
            vouch: Vouch::Auto,
            bus,
            quit,
        };
        let (sh, inc, rev) = Shared::new(cfg);
        (sh, inc, rev, quit_rx, t)
    }

    // runs the host side of one relay session against a guest dialing with `verify`
    fn dial_relay(
        sh: &Arc<Shared>,
        guest: &Identity,
        verify: bool,
    ) -> (Result<crate::net::conn::Session, NetError>, bool) {
        let host_key = sh.identity.public.clone();
        let (a, b) = crate::sys::ipc::pair().unwrap();
        let sh2 = sh.clone();
        let gk = guest.id();
        let t = thread::spawn(move || handshake(&sh2, b, gk));
        let hello = HsHello {
            verify,
            ..guest_hello("laptop")
        };
        let r = dial_stream(a, guest, Dial::Resume(host_key), &hello);
        (r, t.join().unwrap())
    }

    #[test]
    fn a_roster_guest_handshakes_and_arrives_admitted_with_its_rights() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let guest = Identity::generate().unwrap();
        sh.admit
            .approvals()
            .approve(approval_of(&guest.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        sh.roster
            .replace(vec![(guest.id(), member(MemberRole::Viewer, "laptop"))]);
        let (sess, reached) = dial_relay(&sh, &guest, false);
        assert!(reached);
        match incoming.recv_timeout(Duration::from_secs(5)).unwrap() {
            Ok(Incoming::Admitted(host_side, attach)) => {
                assert!(attach.read_only);
                assert_eq!(attach.name.as_str(), "laptop");
                assert_eq!(host_side.link.peer(), guest.id());
                assert_eq!(host_side.link.peer_keys(), &guest.public);
            }
            _ => panic!("expected an admitted session"),
        }
        drop(sess);
    }

    #[test]
    fn this_machines_own_key_is_admitted_without_a_code_and_never_above_the_roster() {
        let (sh, incoming, _rev, _quit, t) = shared();
        let own = sh.identity.clone();
        for (role, plan, read_only) in [
            (MemberRole::Owner, false, false),
            (MemberRole::Editor, false, false),
            (MemberRole::Viewer, false, true),
            (MemberRole::Owner, true, true),
        ] {
            sh.roster.replace(vec![(own.id(), member(role, "me"))]);
            sh.roster.set_plan_read_only(plan);
            let (sess, reached) = dial_relay(&sh, &own, false);
            assert!(reached && sess.unwrap().own);
            match incoming.recv_timeout(Duration::from_secs(5)).unwrap() {
                Ok(Incoming::Admitted(h, who)) => {
                    assert!(h.own);
                    assert_eq!(who.read_only, read_only, "{role:?}, read-only plan: {plan}");
                }
                _ => panic!("the own key was asked about or refused"),
            }
        }
        sh.roster.set_plan_read_only(false);
        assert!(sh.admit.approvals().approved().is_empty());
        let stored = t.0.join(crate::crypto::approvals::APPROVED_FILE);
        assert!(!stored.exists(), "nothing was written");

        // an older proj asks for the code, and is still shown one
        let (sess, _) = dial_relay(&sh, &own, true);
        assert!(sess.is_ok());
        assert!(matches!(
            incoming.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(Incoming::Approval(_, Approve::Code { .. }))
        ));

        // another machine under the same name is asked about, and one off the roster is refused
        let other = Identity::generate().unwrap();
        sh.roster
            .replace(vec![(other.id(), member(MemberRole::Owner, "me"))]);
        let (sess, _) = dial_relay(&sh, &other, false);
        assert!(!sess.unwrap().own);
        assert!(matches!(
            incoming.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(Incoming::Approval(_, Approve::Code { .. }))
        ));
        let (_, reached) = dial_relay(&sh, &own, false);
        assert!(!reached, "off the roster the own key is refused too");
    }

    #[test]
    fn an_approval_of_this_machines_own_key_is_the_ceiling_it_joins_with() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let own = sh.identity.clone();
        // as `accept viewer` left it when an older proj still asked
        let allow = |c| {
            let a = approval_of(&own.public, c, Via::Sas);
            sh.admit.approvals().approve(a).unwrap();
        };
        for (ceiling, role, read_only) in [
            (Ceiling::Viewer, MemberRole::Owner, true),
            (Ceiling::Viewer, MemberRole::Viewer, true),
            (Ceiling::Editor, MemberRole::Viewer, true),
            (Ceiling::Editor, MemberRole::Editor, false),
        ] {
            allow(ceiling);
            sh.roster.replace(vec![(own.id(), member(role, "me"))]);
            let (sess, _) = dial_relay(&sh, &own, false);
            assert!(sess.unwrap().own);
            match incoming.recv_timeout(Duration::from_secs(5)).unwrap() {
                Ok(Incoming::Admitted(_, who)) => {
                    assert_eq!(who.read_only, read_only, "{ceiling:?} {role:?}");
                }
                _ => panic!("the own key was asked about"),
            }
        }
        allow(Ceiling::Viewer);
        sh.roster
            .replace(vec![(own.id(), member(MemberRole::Owner, "me"))]);
        assert!(
            sh.admit.vouch_check(&own.id(), Ceiling::Viewer).is_err(),
            "a viewer vouches for nobody"
        );
    }

    // a server that leads every join of any project to `sh`, once its host is online
    #[cfg(unix)]
    async fn lead_to(
        sh: Arc<Shared>,
        online: Arc<AtomicBool>,
        key: Arc<Mutex<String>>,
        l: tokio::net::TcpListener,
    ) {
        use futures_util::SinkExt;
        use tokio::io::AsyncWriteExt;
        let mut open = Vec::new();
        while let Ok((mut s, _)) = l.accept().await {
            let mut head = [0u8; 256];
            let n = s.peek(&mut head).await.unwrap();
            let shown = lock(&key).clone();
            let mut answer = json!({"mode": "relay", "host_key": shown, "host_machine": "m1"});
            if String::from_utf8_lossy(&head[..n]).starts_with("GET /v1/") {
                answer["role"] = "owner".into();
                let body = answer.to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                s.write_all((head + &body).as_bytes()).await.unwrap();
                continue;
            }
            answer["t"] = "ready".into();
            answer["session"] = "s".into();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            ws.send(json!({"t": "wait"}).to_string().into())
                .await
                .unwrap();
            while !online.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(5)).await;
            }
            ws.send(answer.to_string().into()).await.unwrap();
            let ports = driver::ws_ports(ws);
            let (app, drv) = crate::sys::ipc::pair().unwrap();
            let (handle, carriers) = driver::channel();
            driver::spawn_session(drv, carriers, PathRole::Host).unwrap();
            handle.attach(CarrierId::Relay, ports.link);
            open.push((handle, ports.text_tx, ports.text_rx));
            let sh = sh.clone();
            thread::spawn(move || handshake(&sh, app, sh.identity.id()));
        }
    }

    // a relay host of this very machine behind that server, with the record of its session on this device
    #[cfg(unix)]
    struct OwnHost {
        sh: Arc<Shared>,
        incoming: Receiver<Result<Incoming, NetError>>,
        account: Account,
        online: Arc<AtomicBool>,
        shown_key: Arc<Mutex<String>>,
        dirs: crate::config::Dirs,
        home: std::path::PathBuf,
        pins: TmpDir,
        _record: crate::ctl::CtlServer,
        _rest: (Receiver<PeerKey>, Receiver<UiCmd>, TmpDir),
    }

    #[cfg(unix)]
    impl OwnHost {
        fn new() -> Self {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.set_nonblocking(true).unwrap();
            let account = Account {
                url: format!("http://{}", l.local_addr().unwrap()),
                machine_id: "m".into(),
                token: "pjm_t".into(),
                email: String::new(),
                user_id: "u1".into(),
            };
            let (sh, incoming, rev, quit, t) = shared_on(account.clone());
            sh.roster
                .replace(vec![(sh.identity.id(), member(MemberRole::Owner, "me"))]);
            let online = Arc::new(AtomicBool::new(true));
            let shown_key = Arc::new(Mutex::new(sh.identity.public.export()));
            let (served, up, key) = (sh.clone(), online.clone(), shown_key.clone());
            rt::block_on(async move {
                let l = tokio::net::TcpListener::from_std(l).unwrap();
                tokio::spawn(lead_to(served, up, key, l));
            })
            .unwrap();

            let mut r = [0u8; 4];
            getrandom::fill(&mut r).unwrap();
            let home = std::env::temp_dir().join(format!("pr{}", hex(&r)));
            crate::sys::private::create_new_dir(&home).unwrap();
            let dirs = crate::config::Dirs::under(&home);
            dirs.ensure().unwrap();
            sh.bus.update(|s| {
                s.root = Some(home.join("a"));
                s.project = Some(sh.hello.name.clone());
            });
            let shown = sh.bus.clone();
            let record = crate::ctl::serve(
                &dirs.ctl_socket("host", "a").unwrap(),
                crate::ctl::Handler::text(move |_| crate::tui::report(&shown.read())),
            )
            .unwrap();
            Self {
                sh,
                incoming,
                account,
                online,
                shown_key,
                dirs,
                home,
                pins: TmpDir::new(),
                _record: record,
                _rest: (rev, quit, t),
            }
        }

        fn dialer(&self, project: &str) -> CloudDialer {
            CloudDialer::new(self.account.clone(), project.into(), "x".into())
                .with_pins(Pins::new(&self.pins.0))
                .with_dirs(self.dirs.clone())
        }

        fn dial(&self, d: &CloudDialer) -> Result<Session, NetError> {
            d.dial(&self.sh.identity, Dial::Pair, &guest_hello("me"))
        }

        // whether the host was made to ask for the code by the session that just came in
        fn asked(&self) -> bool {
            match self.incoming.recv_timeout(Duration::from_secs(10)).unwrap() {
                Ok(Incoming::Approval(_, Approve::Code { .. })) => true,
                Ok(Incoming::Admitted(..)) => false,
                _ => panic!("refused"),
            }
        }

        fn nobody_came(&self) -> bool {
            self.incoming
                .recv_timeout(Duration::from_millis(300))
                .is_err()
        }

        // the host comes online first and its record a moment after, both while a dial waits for it
        fn comes_online_then_says_so(&self) {
            self.online.store(false, Ordering::SeqCst);
            self.sh.serve(None);
            let (online, sh) = (self.online.clone(), self.sh.clone());
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                online.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(500));
                sh.serve(Some("p1"));
            });
        }
    }

    #[cfg(unix)]
    impl Drop for OwnHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[cfg(unix)]
    #[test]
    fn another_projects_first_join_led_to_one_hosted_here_meets_the_code() {
        let h = OwnHost::new();
        let join = |project: &str| {
            let d = h.dialer(project);
            let s = h.dial(&d).unwrap_or_else(|e| panic!("{e:?}"));
            (s, d.verifying(), h.asked())
        };

        // p1 is hosted here, and someone else's p9 is not: only its code tells that the server led it to p1
        h.sh.serve(Some("p1"));
        let (s, verifying, asked) = join("p9");
        assert!(!s.own && verifying && asked, "p9 came to p1 without a code");
        let (s, verifying, asked) = join("p1");
        assert!(s.own && !verifying && !asked, "p1 is this machine's own");
        // the host goes offline, comes back for another project, then for p1
        for (serves, own) in [(None, false), (Some("p2"), false), (Some("p1"), true)] {
            h.sh.serve(serves);
            let (s, verifying, asked) = join("p1");
            assert_eq!((s.own, verifying, asked), (own, !own, !own), "{serves:?}");
        }
        assert!(
            !h.pins.0.join("cloud-pins").exists(),
            "nothing is pinned before a code is compared"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_first_join_gives_a_host_that_just_came_online_time_to_say_what_it_serves() {
        let h = OwnHost::new();
        let d = h.dialer("p1");
        h.comes_online_then_says_so();
        let s = h.dial(&d).unwrap();
        assert!(s.own && !d.verifying());
        assert!(!h.asked(), "neither side is shown a code");
    }

    #[cfg(unix)]
    #[test]
    fn a_session_that_was_up_waits_for_its_own_host_and_takes_no_other() {
        let h = OwnHost::new();
        h.sh.serve(Some("p1"));
        let d = h.dialer("p1");
        assert!(h.dial(&d).unwrap().own && !h.asked());

        // the host restarts and is online before its record says so
        h.comes_online_then_says_so();
        assert!(h.dial(&d).unwrap().own && !h.asked());

        // the record stays away, or names another project of this device: not yet, each time, and no code
        for serves in [None, None, Some("p2")] {
            h.sh.serve(serves);
            let r = h.dial(&d);
            assert!(
                matches!(&r, Err(NetError::Io(e)) if e.kind() == io::ErrorKind::NotFound),
                "{serves:?}"
            );
            assert!(!d.verifying() && h.nobody_came());
        }
        // led to a host that proves this machine's keys but goes by another name than the one that serves p1
        h.sh.serve(Some("p1"));
        let name = h.sh.hello.name.clone();
        h.sh.bus.update(|s| s.project = Name::new("api").ok());
        assert!(matches!(h.dial(&d), Err(NetError::Handshake(_))));
        assert!(!h.asked() && !d.verifying());
        h.sh.bus.update(|s| s.project = Some(name));
        // and another machine never stands in for this one
        let own = std::mem::replace(&mut *lock(&h.shown_key), test_keys(7).export());
        assert!(matches!(h.dial(&d), Err(NetError::KeyMismatch)));
        *lock(&h.shown_key) = own;
        assert!(h.dial(&d).unwrap().own && !h.asked(), "p1 is back");
    }

    #[cfg(unix)]
    #[test]
    fn a_redial_hears_once_that_its_host_came_back_on_this_device() {
        let h = OwnHost::new();
        h.sh.serve(Some("p1"));
        let d = h.dialer("p1");
        let socket = |project: &str| {
            let name = session::project_ref(&h.account.url, project);
            let at = crate::peer::seat::host_socket(&h.dirs, &name);
            crate::ctl::serve(&at, crate::ctl::Handler::text(|_| String::new())).unwrap()
        };
        let first = socket("p1");
        assert!(!d.host_came(), "this host was never proven");
        assert!(h.dial(&d).unwrap().own);
        assert!(!d.host_came(), "it is the one the session is with");
        drop(first);
        assert!(!d.host_came());
        let _other = socket("p2");
        assert!(!d.host_came());
        let again = socket("p1");
        assert!(d.host_came() && !d.host_came(), "once, not at every look");
        // replaced between two looks, so none of them saw it gone
        drop(again);
        let _next = socket("p1");
        assert!(d.host_came() && !d.host_came());
    }

    #[test]
    fn a_relay_front_is_named_in_the_record_before_anyone_can_be_told_it_is_ready() {
        let (bus, _wake) = UiBus::new(Role::Host);
        let (quit, _quit_rx) = bounded(4);
        let t = TmpDir::new();
        let account = Account {
            url: "http://127.0.0.1:1".into(),
            machine_id: "m".into(),
            token: "pjm_t".into(),
            email: String::new(),
            user_id: "u1".into(),
        };
        let (_front, relay) = start_front(RelayCfg {
            approvals: host_approvals(&Approvals::load(&t.0).unwrap(), &account, "web"),
            account,
            project_id: "p1".into(),
            project: Name::new("web").unwrap(),
            identity: Arc::new(Identity::generate().unwrap()),
            vouch: Vouch::Auto,
            bus: bus.clone(),
            quit,
        })
        .unwrap();
        let record = || crate::tui::report(&bus.read());
        assert!(record().contains(" serves=127.0.0.1:1/p1"), "{}", record());
        relay.stop();
        assert!(!record().contains(" serves="));
    }

    #[test]
    fn an_approved_roster_key_dialing_as_a_peer_is_refused_before_the_engine() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let guest = Identity::generate().unwrap();
        sh.admit
            .approvals()
            .approve(approval_of(&guest.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        sh.roster
            .replace(vec![(guest.id(), member(MemberRole::Editor, "laptop"))]);
        let host_key = sh.identity.public.clone();
        let (a, b) = crate::sys::ipc::pair().unwrap();
        let sh2 = sh.clone();
        let gk = guest.id();
        let t = thread::spawn(move || handshake(&sh2, b, gk));
        let hello = HsHello {
            role: Role::Peer,
            ..guest_hello("laptop")
        };
        let r = dial_stream(a, &guest, Dial::Resume(host_key), &hello);
        assert!(!t.join().unwrap());
        assert!(r.is_err());
        assert!(incoming.try_recv().is_err());
    }

    #[test]
    fn a_roster_key_never_approved_here_is_held_for_approval_not_admitted() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let guest = Identity::generate().unwrap();
        sh.roster
            .replace(vec![(guest.id(), member(MemberRole::Editor, "laptop"))]);
        let (sess, reached) = dial_relay(&sh, &guest, false);
        assert!(reached);
        let g = sess.unwrap();
        match incoming.recv_timeout(Duration::from_secs(5)).unwrap() {
            Ok(Incoming::Approval(h, Approve::Code { name, role, .. })) => {
                assert_eq!(name.as_str(), "laptop");
                assert_eq!(role, Ceiling::Editor);
                assert_eq!(h.sas, g.sas, "both ends show the same code");
                assert!(h.sas.is_some());
            }
            _ => panic!("expected an approval"),
        }

        // once approved, the next dial attaches without a prompt
        sh.admit
            .approvals()
            .approve(approval_of(&guest.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        let (again, _) = dial_relay(&sh, &guest, false);
        assert!(again.is_ok());
        assert!(matches!(
            incoming.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(Incoming::Admitted(_, _))
        ));
    }

    #[test]
    fn a_denied_key_is_refused_by_the_handshake_and_never_reaches_the_engine() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let guest = Identity::generate().unwrap();
        sh.admit
            .approvals()
            .approve(approval_of(&guest.public, Ceiling::Editor, Via::Sas))
            .unwrap();
        sh.roster
            .replace(vec![(guest.id(), member(MemberRole::Editor, "laptop"))]);
        sh.admit
            .approvals()
            .deny(&guest.id(), Name::new("laptop").unwrap(), 3)
            .unwrap();
        let (r, reached) = dial_relay(&sh, &guest, false);
        assert!(!reached);
        assert!(matches!(r, Err(NetError::Rejected(Reject::Denied))));
        assert!(incoming.try_recv().is_err());
    }

    #[test]
    fn a_key_outside_the_roster_is_refused_before_the_engine_sees_it() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let stranger = Identity::generate().unwrap();
        let host_key = sh.identity.public.clone();
        let (a, b) = crate::sys::ipc::pair().unwrap();
        let sh2 = sh.clone();
        let sk = stranger.id();
        let t = thread::spawn(move || handshake(&sh2, b, sk));
        let r = dial_stream(a, &stranger, Dial::Resume(host_key), &guest_hello("x"));
        t.join().unwrap();
        assert!(r.is_err());
        assert!(incoming.try_recv().is_err());
    }

    #[test]
    fn revoking_a_key_reaches_the_engine_and_a_plan_flip_asks_for_re_attach() {
        let (sh, _inc, revoke, _quit, _t) = shared();
        sh.roster
            .replace(vec![(key(1), member(MemberRole::Editor, "a"))]);
        sh.apply(Ctl::Revoke(key(1)));
        assert_eq!(revoke.try_recv().unwrap(), key(1));
        assert!(sh.roster.member(&key(1)).is_none());

        approve(sh.admit.approvals(), 2, Ceiling::Editor);
        sh.roster.replace(vec![
            (pk(2), member(MemberRole::Editor, "b")),
            (pk(3), member(MemberRole::Editor, "c")),
        ]);
        sh.apply(Ctl::Roster(vec![(pk(2), member(MemberRole::Editor, "b"))]));
        assert_eq!(revoke.try_recv().unwrap(), pk(3));
        assert!(revoke.try_recv().is_err());

        sh.apply(Ctl::Plan { read_only: true });
        assert!(sh.admit.admitted(&pk(2)).unwrap().read_only);
    }

    fn active(sh: &Shared, id: &str, generation: u64, k: PeerKey, app: PairStream) {
        let (handle, _carriers) = driver::channel();
        let (legs, _legs_rx) = mpsc::unbounded_channel();
        lock(&sh.active).insert(
            id.into(),
            Active {
                generation,
                key: k,
                app,
                legs,
                handle,
            },
        );
    }

    fn ended(peer: &mut PairStream) -> bool {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        matches!(peer.read(&mut [0u8; 16]), Ok(0))
    }

    #[test]
    fn a_roster_removal_drops_the_live_session_of_that_key_only() {
        let (sh, _inc, revoke, _quit, _t) = shared();
        approve(sh.admit.approvals(), 1, Ceiling::Editor);
        approve(sh.admit.approvals(), 2, Ceiling::Editor);
        sh.apply(Ctl::Roster(vec![
            (pk(1), member(MemberRole::Editor, "a")),
            (pk(2), member(MemberRole::Editor, "b")),
        ]));
        let (app1, mut peer1) = crate::sys::ipc::pair().unwrap();
        let (app2, mut peer2) = crate::sys::ipc::pair().unwrap();
        peer2
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        active(&sh, "s1", 1, pk(1), app1);
        active(&sh, "s2", 2, pk(2), app2);
        sh.apply(Ctl::Roster(vec![(pk(2), member(MemberRole::Editor, "b"))]));
        assert_eq!(revoke.try_recv().unwrap(), pk(1));
        assert!(ended(&mut peer1), "the removed key kept its session");
        assert!(
            peer2.read(&mut [0u8; 4]).is_err(),
            "the listed key lost its session"
        );
        assert!(sh.admit.admitted(&pk(1)).is_none());
        assert!(sh.admit.admitted(&pk(2)).is_some());
    }

    #[test]
    fn past_the_grace_every_session_is_cut_until_a_fresh_roster_arrives() {
        let (sh, _inc, _rev, _quit, _t) = shared();
        approve(sh.admit.approvals(), 1, Ceiling::Editor);
        sh.apply(Ctl::Roster(vec![(pk(1), member(MemberRole::Editor, "a"))]));
        let (relay_app, mut relay_peer) = crate::sys::ipc::pair().unwrap();
        let (direct_app, mut direct_peer) = crate::sys::ipc::pair().unwrap();
        active(&sh, "relay", 1, pk(1), relay_app);
        active(&sh, "direct", 2, pk(1), direct_app);
        lock(&sh.active)
            .get("direct")
            .unwrap()
            .handle
            .attach(CarrierId::Direct, crate::cloud::driver::Link::open().0);

        let t0 = Instant::now();
        assert!(!sh.grace(t0 + CTL_GRACE * 2), "online: nothing to cut");
        sh.online(false, t0);
        sh.online(false, t0 + Duration::from_secs(30));
        assert!(!sh.grace(t0 + CTL_GRACE - Duration::from_secs(1)));
        assert!(sh.admit.admitted(&pk(1)).is_some(), "still in the grace");
        assert!(sh.grace(t0 + CTL_GRACE));
        assert!(sh.admit.is_stale());
        assert!(ended(&mut relay_peer) && ended(&mut direct_peer));
        assert!(matches!(sh.admit.verdict(&pk(1)), Verdict::Unlisted));
        assert!(!sh.grace(t0 + CTL_GRACE * 2), "cut once");

        // reconnecting is not enough, nor is any other message: only a roster clears it
        sh.online(true, t0 + CTL_GRACE * 3);
        sh.apply(Ctl::Hello);
        sh.apply(Ctl::Plan { read_only: false });
        assert!(sh.admit.is_stale());
        assert!(sh.admit.admitted(&pk(1)).is_none());
        sh.apply(Ctl::Roster(vec![(pk(1), member(MemberRole::Editor, "a"))]));
        assert!(!sh.admit.is_stale());
        assert!(sh.admit.admitted(&pk(1)).is_some());
        assert!(!sh.grace(t0 + CTL_GRACE * 4), "back online");
    }

    #[test]
    fn a_failed_handshake_ends_its_session_and_frees_its_slot() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        sh.roster
            .replace(vec![(key(1), member(MemberRole::Editor, "a"))]);
        let (app, mut guest) = crate::sys::ipc::pair().unwrap();
        // macos refuses socket options once the socket is shut down
        guest
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        active(&sh, "s1", 7, key(1), app.try_clone().unwrap());
        // the guest goes away mid-handshake
        guest.shutdown(Shutdown::Write).unwrap();
        let sh2 = sh.clone();
        thread::spawn(move || handshake_or_end(&sh2, app, key(1), "s1", 7))
            .join()
            .unwrap();
        assert!(
            lock(&sh.active).is_empty(),
            "the session still holds its slot"
        );
        assert_eq!(
            guest.read(&mut [0u8; 16]).unwrap(),
            0,
            "the app end was left open"
        );
        assert!(incoming.try_recv().is_err());

        // a newer session under the same id is left alone
        let (app, _peer) = crate::sys::ipc::pair().unwrap();
        active(&sh, "s1", 8, key(1), app);
        sh.end_session("s1", 7);
        assert!(lock(&sh.active).contains_key("s1"));
        sh.end_session("s1", 8);
        assert!(lock(&sh.active).is_empty());
    }

    #[test]
    fn session_slots_are_capped_per_key_and_in_all_while_still_connecting() {
        let (sh, _inc, _rev, _quit, _t) = shared();
        let mine: Vec<Opening> = (0..PEER_MAX)
            .map(|_| sh.reserve(key(1)).expect("a slot"))
            .collect();
        assert!(
            sh.reserve(key(1)).is_none(),
            "one key cannot take more than its share"
        );
        let other = sh.reserve(key(2)).expect("another key still gets a slot");
        drop(mine);
        assert!(lock(&sh.opening).get(&key(1)).is_none());

        let mut pairs = Vec::new();
        for i in 0..PEER_MAX {
            let (app, peer) = crate::sys::ipc::pair().unwrap();
            active(&sh, &format!("a{i}"), i as u64, key(3), app);
            pairs.push(peer);
        }
        assert!(
            sh.reserve(key(3)).is_none(),
            "running sessions count against the key"
        );

        let mut held = vec![other];
        let mut n = 10u8;
        while let Some(o) = sh.reserve(key(n)) {
            held.push(o);
            n += 1;
        }
        assert_eq!(
            held.len() + PEER_MAX,
            ACTIVE_MAX,
            "connecting and running sessions share one cap"
        );
        held.pop();
        assert!(sh.reserve(key(99)).is_some());
    }

    #[test]
    fn the_server_ending_the_project_stops_the_host_with_a_reason() {
        let (sh, _inc, _rev, quit, _t) = shared();
        assert!(!sh.apply(Ctl::Bye("shutdown".into())));
        assert!(!sh.is_fatal());
        assert!(!sh.apply(Ctl::Bye("deleted".into())));
        assert!(sh.is_fatal());
        assert!(matches!(quit.try_recv(), Ok(UiCmd::Quit)));
        assert_eq!(
            RelayHost(sh).fatal().as_deref(),
            Some("the project was deleted")
        );
    }

    #[test]
    fn a_host_the_server_revoked_or_replaced_never_owns_the_project_again() {
        let (sh, _inc, _rev, _quit, _t) = shared();
        assert!(!sh.apply(Ctl::Bye("deleted".into())));
        assert!(!RelayHost(sh.clone()).deposed());
        assert!(!sh.apply(Ctl::Bye("revoked".into())));
        assert!(RelayHost(sh).deposed());
    }

    #[test]
    fn a_stopped_front_is_marked_so_a_late_host_refuses_it() {
        let (sh, _inc, _rev, _quit, _t) = shared();
        assert!(!sh.admit.is_halted());
        RelayHost(sh.clone()).stop();
        assert!(sh.admit.is_halted());
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn only_an_absence_of_the_whole_grace_can_have_been_a_reap() {
        let t0 = Instant::now();
        let w0 = SystemTime::now();
        let grace = Duration::from_secs(session::REAP_SECS);
        let gone = |after: Duration| reapable(Some(t0), Some(w0), t0 + after, w0 + after);
        assert!(!reapable(None, Some(w0), t0, w0 + grace));
        assert!(!gone(Duration::from_secs(60)));
        assert!(!gone(grace - Duration::from_secs(1)));
        assert!(gone(grace));
        assert!(gone(grace * 2));
    }

    #[test]
    fn a_sleep_the_monotonic_clock_missed_still_counts_as_absence() {
        let t0 = Instant::now();
        let w0 = SystemTime::now();
        let grace = Duration::from_secs(session::REAP_SECS);
        let woke = t0 + Duration::from_secs(3);
        assert!(reapable(Some(t0), Some(w0), woke, w0 + grace * 4));
        assert!(!reapable(Some(t0), Some(w0), woke, w0 + grace / 2));
        assert!(!reapable(Some(t0), Some(w0), woke, w0 - grace * 4));
        assert!(!reapable(Some(t0), None, woke, w0 + grace * 4));
        assert!(reapable(Some(t0), Some(w0), t0 + grace, w0 - grace));
    }

    #[test]
    fn a_project_the_server_removed_is_registered_again_and_hosting_goes_on_under_its_new_id() {
        let made = r#"{"id":"rn2","name":"proj","mode":"relay","role":"owner"}"#.to_owned();
        let (url, t) = session::tests::stub(vec![(200, "[]".into()), (201, made)]);
        let (sh, _inc, _rev, quit, _d) = shared_on(session::tests::account(&url));
        let (_stop_tx, mut stop) = watch::channel(false);
        assert!(block_on(renew(&sh, &mut stop)));
        assert_eq!(*lock(&sh.project_id), "rn2");
        assert!(sh.ws_path("host").contains("/ws/projects/rn2/host"));
        assert!(!sh.is_fatal() && quit.try_recv().is_err());
        assert!(t.join().unwrap()[1].starts_with("POST /v1/projects"));
    }

    #[test]
    fn a_name_taken_in_the_meantime_ends_hosting_with_the_reason() {
        let taken = r#"[{"id":"rt9","name":"proj","mode":"relay","role":"owner"}]"#.to_owned();
        let (url, t) = session::tests::stub(vec![(200, taken)]);
        let (sh, _inc, _rev, quit, _d) = shared_on(session::tests::account(&url));
        let (_stop_tx, mut stop) = watch::channel(false);
        assert!(!block_on(renew(&sh, &mut stop)));
        assert_eq!(*lock(&sh.project_id), "p1");
        assert!(
            RelayHost(sh)
                .fatal()
                .is_some_and(|m| m.contains("exists again")),
        );
        assert!(matches!(quit.try_recv(), Ok(UiCmd::Quit)));
        assert_eq!(t.join().unwrap().len(), 1);
    }

    #[test]
    fn control_status_codes_have_distinct_messages() {
        let (sh, _inc, _rev, _quit, _t) = shared();
        assert!(status_message(&sh, 401).contains("proj login"));
        assert!(status_message(&sh, 402).contains("/pricing"));
        assert!(status_message(&sh, 403).contains("another machine"));
        assert!(status_message(&sh, 404).contains("exist"));
    }

    #[test]
    fn an_approval_held_by_the_host_tells_the_guest_it_is_prompting() {
        let (sh, incoming, _rev, _quit, _t) = shared();
        let guest = Identity::generate().unwrap();
        sh.roster
            .replace(vec![(guest.id(), member(MemberRole::Editor, "laptop"))]);
        let (sess, _) = dial_relay(&sh, &guest, true);
        let g = sess.unwrap();
        let Ok(Incoming::Approval(h, _)) = incoming.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected an approval");
        };
        assert!(h.hello.verify, "the host sees the guest asked for the code");
        h.link.send(Msg::Pair(PairStep::Verify)).unwrap();
        assert!(matches!(
            g.inbox.recv_timeout(Duration::from_secs(5)),
            Ok(In::Msg(Msg::Pair(PairStep::Verify)))
        ));
    }
}
