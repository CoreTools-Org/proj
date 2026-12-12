// the roster from the control websocket gates each guest's data leg before the engine sees it as admitted

use crate::cloud::{
    Account,
    direct::{self, Params, Signals},
    driver::{self, PathHandle, WsError, WsPorts, ws_connect},
    path::{CarrierId, PathRole},
    rt,
};
use crate::crypto::{
    noise::{Gate, Reject},
    trust::{Identity, PeerKey},
};
use crate::host::{
    Front,
    engine::{Admit, Attach},
};
use crate::net::conn::{CloseReason, Incoming, NetError, accept_stream};
use crate::proto::{
    Name, PROTO,
    hs::{HsHello, HsMode, Role},
};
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
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::sleep,
};

const CTL_MIN: Duration = Duration::from_secs(1);
const CTL_MAX: Duration = Duration::from_secs(15);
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

// the keys the server vouches for; also the host engine's admission check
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
}

fn member_name(raw: &str) -> Name {
    Name::new(raw).unwrap_or_else(|_| Name::new("guest").expect("static names are valid"))
}

impl Admit for Roster {
    fn admitted(&self, key: &PeerKey) -> Option<Attach> {
        let st = lock(&self.state);
        let m = st.members.get(key)?;
        Some(Attach {
            name: member_name(&m.name),
            read_only: m.role == MemberRole::Viewer || st.plan_read_only,
        })
    }
}

// admits one expected key, never pairs, and only while the roster still lists it
struct SessionGate {
    roster: Arc<Roster>,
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
        if hello.role == Role::Guest && *key == self.expect && self.roster.admitted(key).is_some() {
            Ok(())
        } else {
            Err(Reject::UnknownPeer)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GuestMsg {
    pub session: String,
    pub key: PeerKey,
    pub secret: [u8; 32],
    pub stun: Vec<String>,
    pub resume: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ctl {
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

pub(crate) fn parse_roster(v: &Value) -> Vec<(PeerKey, Member)> {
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

pub(crate) fn parse_ctl(text: &str) -> Ctl {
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
    pub bus: Arc<UiBus>,
    // asked to quit when the server ends hosting for good
    pub quit: Sender<UiCmd>,
}

struct Shared {
    account: Account,
    project_id: String,
    hello: HsHello,
    identity: Arc<Identity>,
    roster: Arc<Roster>,
    active: Mutex<HashMap<String, Active>>,
    // sessions holding a slot while their data leg connects, per guest key; locked after `active`
    opening: Mutex<HashMap<PeerKey, usize>>,
    next_gen: AtomicU64,
    incoming: Sender<Result<Incoming, NetError>>,
    revoke: Sender<PeerKey>,
    quit: Sender<UiCmd>,
    bus: Arc<UiBus>,
    fatal: Mutex<Option<String>>,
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
        let shared = Arc::new(Self {
            account: cfg.account,
            project_id: cfg.project_id,
            hello: HsHello {
                proto: PROTO,
                role: Role::Host,
                name: cfg.project,
            },
            identity: cfg.identity,
            roster: Arc::new(Roster::default()),
            active: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
            next_gen: AtomicU64::new(1),
            incoming: inc_tx,
            revoke: rev_tx,
            quit: cfg.quit,
            bus: cfg.bus,
            fatal: Mutex::new(None),
            stop,
            paths: Mutex::new(None),
        });
        (shared, inc_rx, rev_rx)
    }

    fn ws_path(&self, tail: &str) -> String {
        self.account
            .cfg()
            .ws_url(&format!("/ws/projects/{}/{tail}", self.project_id))
    }

    fn online(&self, on: bool) {
        self.bus.update(|s| {
            s.hints.retain(|h| *h != HINT_OFFLINE);
            if !on {
                s.hint(HINT_OFFLINE);
            }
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
        self.0.stop.send_replace(true);
        self.0.shutdown_where(|_| true);
    }

    // why hosting ended on the server's side, if it did
    pub fn fatal(&self) -> Option<String> {
        lock(&self.0.fatal).clone()
    }

    pub fn roster(&self) -> Arc<Roster> {
        self.0.roster.clone()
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
    let (shared, incoming, revoke) = Shared::new(cfg);
    rt::spawn(control(shared.clone()))?;
    let front = Front::Cloud {
        incoming,
        admit: shared.roster.clone(),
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
    let url = sh.ws_path("host");
    let mut stop = sh.stop.subscribe();
    let mut backoff = CTL_MIN;
    loop {
        if *stop.borrow() {
            return;
        }
        match ws_connect(&url, &sh.account.token).await {
            Ok(ports) => {
                backoff = CTL_MIN;
                sh.online(true);
                run_control(&sh, ports, &mut stop).await;
                if sh.is_fatal() || *stop.borrow() {
                    return;
                }
                sh.online(false);
            }
            Err(WsError::Status(s @ 401..=404)) => {
                sh.fail(status_message(&sh, s));
                return;
            }
            Err(_) => sh.online(false),
        }
        tokio::select! {
            () = sleep(backoff) => {}
            _ = stop.changed() => {}
        }
        backoff = (backoff * 2).min(CTL_MAX);
    }
}

async fn run_control(sh: &Arc<Shared>, ports: WsPorts, stop: &mut watch::Receiver<bool>) {
    // the link stays bound: dropping it would close the socket's writer
    let WsPorts {
        link: _link,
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
    if sh.roster.admitted(&g.key).is_none() {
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
        roster: sh.roster.clone(),
        expect: key,
    };
    let Ok((sess, _mode)) = accept_stream(app, &sh.identity, &sh.hello, &mut gate) else {
        return false;
    };
    // revoked between the gate and now: the engine never sees the session
    match sh.roster.admitted(&sess.link.peer()) {
        Some(attach) => sh
            .incoming
            .send(Ok(Incoming::Admitted(sess, attach)))
            .is_ok(),
        None => {
            sess.link.close(CloseReason::Revoked);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::conn::{Dial, dial_stream};
    use serde_json::json;

    fn key(n: u8) -> PeerKey {
        PeerKey([n; 32])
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
        }
    }

    #[test]
    fn roles_decide_read_only_and_unknown_roles_are_viewers() {
        let r = Roster::default();
        r.replace(vec![
            (key(1), member(MemberRole::Owner, "o")),
            (key(2), member(MemberRole::Editor, "e")),
            (key(3), member(MemberRole::Viewer, "v")),
        ]);
        assert!(!r.admitted(&key(1)).unwrap().read_only);
        assert!(!r.admitted(&key(2)).unwrap().read_only);
        assert!(r.admitted(&key(3)).unwrap().read_only);
        assert!(r.admitted(&key(9)).is_none());
        assert_eq!(MemberRole::parse("admin"), MemberRole::Viewer);
        assert_eq!(MemberRole::parse("editor"), MemberRole::Editor);
        assert_eq!(r.admitted(&key(2)).unwrap().name.as_str(), "e");
    }

    #[test]
    fn a_read_only_plan_makes_every_attach_read_only_until_lifted() {
        let r = Roster::default();
        r.replace(vec![(key(2), member(MemberRole::Editor, "e"))]);
        assert!(r.set_plan_read_only(true));
        assert!(!r.set_plan_read_only(true));
        assert!(r.admitted(&key(2)).unwrap().read_only);
        assert!(r.set_plan_read_only(false));
        assert!(!r.admitted(&key(2)).unwrap().read_only);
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
        let r = Roster::default();
        r.replace(vec![(key(1), member(MemberRole::Editor, ""))]);
        assert_eq!(r.admitted(&key(1)).unwrap().name.as_str(), "guest");
    }

    #[test]
    fn the_gate_refuses_pairing_strangers_and_hosts() {
        let roster = Arc::new(Roster::default());
        roster.replace(vec![
            (key(1), member(MemberRole::Editor, "a")),
            (key(2), member(MemberRole::Editor, "b")),
        ]);
        let mut gate = SessionGate {
            roster: roster.clone(),
            expect: key(1),
        };
        assert_eq!(gate.mode(HsMode::Pair), Err(Reject::PairingDisabled));
        assert_eq!(gate.mode(HsMode::Resume), Ok(()));
        let hello = guest_hello("g");
        assert_eq!(gate.peer(HsMode::Resume, &key(1), &hello), Ok(()));
        assert_eq!(
            gate.peer(HsMode::Resume, &key(2), &hello),
            Err(Reject::UnknownPeer)
        );
        assert_eq!(
            gate.peer(HsMode::Resume, &key(7), &hello),
            Err(Reject::UnknownPeer)
        );
        let host = HsHello {
            role: Role::Host,
            ..hello
        };
        assert_eq!(
            gate.peer(HsMode::Resume, &key(1), &host),
            Err(Reject::UnknownPeer)
        );
        roster.remove(&key(1));
        assert_eq!(
            gate.peer(HsMode::Resume, &key(1), &guest_hello("g")),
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

    type SharedParts = (
        Arc<Shared>,
        Receiver<Result<Incoming, NetError>>,
        Receiver<PeerKey>,
        Receiver<UiCmd>,
    );

    fn shared() -> SharedParts {
        let (bus, _wake) = UiBus::new(Role::Host);
        let (quit, quit_rx) = bounded(4);
        let cfg = RelayCfg {
            account: Account {
                url: "http://127.0.0.1:1".into(),
                machine_id: "m".into(),
                token: "pjm_t".into(),
                email: String::new(),
                user_id: String::new(),
            },
            project_id: "p1".into(),
            project: Name::new("proj").unwrap(),
            identity: Arc::new(Identity::generate().unwrap()),
            bus,
            quit,
        };
        let (sh, inc, rev) = Shared::new(cfg);
        (sh, inc, rev, quit_rx)
    }

    #[test]
    fn a_roster_guest_handshakes_and_arrives_admitted_with_its_rights() {
        let (sh, incoming, _rev, _quit) = shared();
        let guest = Identity::generate().unwrap();
        sh.roster
            .replace(vec![(guest.public, member(MemberRole::Viewer, "laptop"))]);
        let host_key = sh.identity.public;
        let (a, b) = crate::sys::ipc::pair().unwrap();
        let sh2 = sh.clone();
        let t = thread::spawn(move || handshake(&sh2, b, guest.public));
        let sess = dial_stream(a, &guest, Dial::Resume(host_key), &guest_hello("laptop")).unwrap();
        t.join().unwrap();
        match incoming.recv_timeout(Duration::from_secs(5)).unwrap() {
            Ok(Incoming::Admitted(host_side, attach)) => {
                assert!(attach.read_only);
                assert_eq!(attach.name.as_str(), "laptop");
                assert_eq!(host_side.link.peer(), guest.public);
            }
            _ => panic!("expected an admitted session"),
        }
        drop(sess);
    }

    #[test]
    fn a_key_outside_the_roster_is_refused_before_the_engine_sees_it() {
        let (sh, incoming, _rev, _quit) = shared();
        let stranger = Identity::generate().unwrap();
        let host_key = sh.identity.public;
        let (a, b) = crate::sys::ipc::pair().unwrap();
        let sh2 = sh.clone();
        let t = thread::spawn(move || handshake(&sh2, b, stranger.public));
        let r = dial_stream(a, &stranger, Dial::Resume(host_key), &guest_hello("x"));
        t.join().unwrap();
        assert!(r.is_err());
        assert!(incoming.try_recv().is_err());
    }

    #[test]
    fn revoking_a_key_reaches_the_engine_and_a_plan_flip_asks_for_re_attach() {
        let (sh, _inc, revoke, _quit) = shared();
        sh.roster
            .replace(vec![(key(1), member(MemberRole::Editor, "a"))]);
        sh.apply(Ctl::Revoke(key(1)));
        assert_eq!(revoke.try_recv().unwrap(), key(1));
        assert!(sh.roster.admitted(&key(1)).is_none());

        sh.roster.replace(vec![
            (key(2), member(MemberRole::Editor, "b")),
            (key(3), member(MemberRole::Editor, "c")),
        ]);
        sh.apply(Ctl::Roster(vec![(key(2), member(MemberRole::Editor, "b"))]));
        assert_eq!(revoke.try_recv().unwrap(), key(3));
        assert!(revoke.try_recv().is_err());

        sh.apply(Ctl::Plan { read_only: true });
        assert!(sh.roster.admitted(&key(2)).unwrap().read_only);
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

    #[test]
    fn a_failed_handshake_ends_its_session_and_frees_its_slot() {
        use std::io::Read;
        let (sh, incoming, _rev, _quit) = shared();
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
        let (sh, _inc, _rev, _quit) = shared();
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
        let (sh, _inc, _rev, quit) = shared();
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
    fn control_status_codes_have_distinct_messages() {
        let (sh, _inc, _rev, _quit) = shared();
        assert!(status_message(&sh, 401).contains("proj login"));
        assert!(status_message(&sh, 402).contains("/pricing"));
        assert!(status_message(&sh, 403).contains("another machine"));
        assert!(status_message(&sh, 404).contains("exist"));
    }
}
