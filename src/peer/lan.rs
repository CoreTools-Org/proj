// lan signalling: the host carries its guests' presence, beacons and session setup over their sync sessions,
// and splices a guest-to-guest session's segments opaquely; the sessions are noise end to end between the two
// guests, so the host never sees inside one. a guest reaches the host's own node through the host's listener

use super::{
    PAIR_MAX, PEER_MAX, PeerError, RosterEntry, SessionOffer, SigEvent, SigLimits, Signaller,
    splice::{self, LinkOut, SigOut, SpliceIn},
};
use crate::cloud::{direct::parse_session, path::PathRole};
use crate::crypto::trust::{PeerKey, hex};
use crate::net::conn::{CloseReason, Link, Out, Prio};
use crate::proto::{
    Msg, Name,
    hs::Role,
    peer::{Access, Beacon, NodeView, SPLICE_WINDOW, SessionId, Signal},
};
use crate::sys::ipc::PairStream;
use crossbeam_channel::{Sender, bounded};
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

// session opens one guest may ask for per window
pub const OPENS_PER_MIN: usize = 20;
const OPEN_WINDOW: Duration = Duration::from_secs(60);
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_TARGET: &str = "host-";
// how long the host may take to refuse the open that asks whether it still listens to this session
const PLACE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(3)
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| io::Error::other("system random source failed"))?;
    Ok(b)
}

fn machine_of(key: &PeerKey) -> String {
    key.fpr_hex()
}

// on a lan the ceiling alone decides, so the roster never lowers a role
fn lan_entry(v: &NodeView) -> RosterEntry {
    let key = PeerKey(v.key);
    RosterEntry {
        key,
        machine: machine_of(&key),
        name: v.name.clone(),
        role: Access::Owner,
        ephemeral: false,
        scoped: false,
    }
}

fn seen(v: &NodeView) -> super::NodeSeen {
    super::NodeSeen {
        machine: machine_of(&PeerKey(v.key)),
        view: v.clone(),
        age: None,
    }
}

pub fn own_view(key: &PeerKey, name: &Name, beacon: Option<Beacon>) -> NodeView {
    NodeView {
        key: key.0,
        name: name.clone(),
        os: super::session::this_os(),
        arch: super::session::this_arch(),
        access: Access::Editor,
        ephemeral: false,
        beacon,
        stale: false,
    }
}

// a session set up but not yet streamed: what the other end sent meanwhile waits here, within the window
#[derive(Default)]
struct Early {
    segs: Vec<Vec<u8>>,
    bytes: usize,
    credit: u64,
    cand: Option<String>,
}

impl Early {
    // false once the other end sent more than its window allows
    fn seg(&mut self, d: Vec<u8>) -> bool {
        self.bytes += d.len();
        self.segs.push(d);
        self.bytes <= SPLICE_WINDOW as usize
    }

    fn flush(self, s: &SpliceIn) {
        for d in self.segs {
            if !s.seg(d) {
                s.close();
                return;
            }
        }
        if self.credit > 0 {
            s.credit(u32::try_from(self.credit).unwrap_or(u32::MAX));
        }
        if let Some(c) = self.cand {
            s.cand(&c);
        }
    }
}

// ---- the guest side ----

struct Opened {
    offer: SessionOffer,
    early: Early,
}

#[derive(Default)]
struct GuestState {
    link: Option<Link>,
    host: Option<PeerKey>,
    events: Option<Sender<SigEvent>>,
    pending: HashMap<SessionId, Sender<Result<SessionOffer, PeerError>>>,
    opened: HashMap<SessionId, Opened>,
    splices: HashMap<SessionId, Arc<SpliceIn>>,
    // every machine heard of while this node runs; leaving the presence does not take a key off the roster
    known: HashMap<PeerKey, RosterEntry>,
    beacon: Option<Beacon>,
    joins: u64,
    stopped: bool,
}

struct GuestSide {
    me: PeerKey,
    name: Name,
    // where the host's listener takes this machine's sessions with the host's own node
    host_addr: Option<SocketAddr>,
    upgrade: bool,
    next: AtomicU64,
    st: Mutex<GuestState>,
}

// a lan guest's signaller: its sync session with the host carries everything
#[derive(Clone)]
pub struct LanSig {
    sh: Arc<GuestSide>,
}

impl LanSig {
    pub fn new(me: PeerKey, name: Name, host_addr: Option<SocketAddr>, upgrade: bool) -> Self {
        Self {
            sh: Arc::new(GuestSide {
                me,
                name,
                host_addr,
                upgrade,
                next: AtomicU64::new(1),
                st: Mutex::new(GuestState::default()),
            }),
        }
    }

    // a sync session with the host is up: it takes signals from now on and the host hears of this node if it runs
    pub fn attach(&self, link: Link) {
        link.accept_signals();
        let (events, beacon) = {
            let mut st = lock(&self.sh.st);
            if st.stopped {
                return;
            }
            st.link = Some(link.clone());
            st.joins += 1;
            st.host = Some(link.peer());
            (st.events.clone(), st.beacon.clone())
        };
        if let Some(tx) = events {
            self.sh.announce(&link, beacon);
            self.sh.hello(&tx);
        }
    }

    // the sync session ended: every session it carried ends with it
    pub fn detach(&self) {
        let (events, ended) = {
            let mut st = lock(&self.sh.st);
            if st.link.take().is_none() {
                return;
            }
            (st.events.clone(), self.sh.drop_all(&mut st))
        };
        if let Some(tx) = events {
            for id in ended {
                let _ = tx.send(SigEvent::Closed {
                    session: id,
                    reason: "the sync session with the host ended".into(),
                });
            }
            let _ = tx.send(SigEvent::Online(false));
        }
    }

    // a signal the host sent over the sync session
    pub fn deliver(&self, s: Signal) {
        self.sh.deliver(s);
    }
}

impl GuestSide {
    fn announce(&self, link: &Link, beacon: Option<Beacon>) {
        let view = own_view(&self.me, &self.name, beacon);
        let _ = link.send(Msg::Signal(Signal::Presence(vec![view])));
    }

    fn hello(&self, tx: &Sender<SigEvent>) {
        let _ = tx.send(SigEvent::Online(true));
        let _ = tx.send(SigEvent::Hello {
            machine: machine_of(&self.me),
            limits: SigLimits::default(),
        });
    }

    // ends what is pending, set up or streamed; the ids of the sessions the node knew
    fn drop_all(&self, st: &mut GuestState) -> Vec<String> {
        for (_, tx) in st.pending.drain() {
            let _ = tx.send(Err(PeerError::Offline(
                "the sync session with the host ended".into(),
            )));
        }
        let mut ids: Vec<String> = st.opened.drain().map(|(s, _)| hex(&s)).collect();
        for (s, sp) in st.splices.drain() {
            sp.close();
            ids.push(hex(&s));
        }
        ids
    }

    fn name_of(&self, st: &GuestState, key: &PeerKey) -> Name {
        st.known
            .get(key)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| Name::new(&key.fpr_hex()).expect("hex digits are a valid name"))
    }

    fn offer(
        &self,
        st: &GuestState,
        session: SessionId,
        secret: [u8; 32],
        peer: PeerKey,
    ) -> SessionOffer {
        SessionOffer {
            id: hex(&session),
            session,
            secret,
            stun: Vec::new(),
            peer,
            machine: machine_of(&peer),
            name: self.name_of(st, &peer),
            role: Access::Owner,
            peer_keys: None,
        }
    }

    fn deliver(&self, s: Signal) {
        let mut st = lock(&self.st);
        let events = st.events.clone();
        let emit = |ev: SigEvent| {
            if let Some(tx) = &events {
                let _ = tx.send(ev);
            }
        };
        match s {
            Signal::Presence(list) => {
                for v in &list {
                    let e = lan_entry(v);
                    st.known.insert(e.key, e);
                }
                let roster: Vec<RosterEntry> = st.known.values().cloned().collect();
                drop(st);
                emit(SigEvent::Roster(roster));
                emit(SigEvent::Presence(list.iter().map(seen).collect()));
            }
            Signal::Beacon(_) => {}
            Signal::Open {
                session,
                secret,
                from,
                to,
            } => {
                let (from, to) = (PeerKey(from), PeerKey(to));
                if from == self.me {
                    let offer = self.offer(&st, session, secret, to);
                    match st.pending.remove(&session) {
                        Some(tx) => {
                            st.opened.insert(
                                session,
                                Opened {
                                    offer: offer.clone(),
                                    early: Early::default(),
                                },
                            );
                            let _ = tx.send(Ok(offer));
                        }
                        None => {
                            let link = st.link.clone();
                            drop(st);
                            if let Some(l) = link {
                                let _ = l.send(Msg::Signal(Signal::Close { session }));
                            }
                        }
                    }
                } else if to == self.me {
                    let offer = self.offer(&st, session, secret, from);
                    st.opened.insert(
                        session,
                        Opened {
                            offer: offer.clone(),
                            early: Early::default(),
                        },
                    );
                    drop(st);
                    emit(SigEvent::Offer(offer));
                }
            }
            Signal::Cand { session, text } => {
                if let Some(sp) = st.splices.get(&session) {
                    sp.cand(&text);
                } else if let Some(o) = st.opened.get_mut(&session) {
                    o.early.cand = Some(text);
                }
            }
            Signal::Seg { session, seg } => {
                let breached = match st.splices.get(&session) {
                    Some(sp) => !sp.seg(seg.0),
                    None => st
                        .opened
                        .get_mut(&session)
                        .is_some_and(|o| !o.early.seg(seg.0)),
                };
                if breached {
                    st.opened.remove(&session);
                    if let Some(sp) = st.splices.remove(&session) {
                        sp.close();
                    }
                    let link = st.link.clone();
                    drop(st);
                    if let Some(l) = link {
                        let _ = l.send(Msg::Signal(Signal::Close { session }));
                    }
                    emit(SigEvent::Closed {
                        session: hex(&session),
                        reason: "the other machine sent past its window".into(),
                    });
                }
            }
            Signal::Credit { session, bytes } => {
                if let Some(sp) = st.splices.get(&session) {
                    sp.credit(bytes);
                } else if let Some(o) = st.opened.get_mut(&session) {
                    o.early.credit =
                        (o.early.credit + u64::from(bytes)).min(u64::from(SPLICE_WINDOW));
                }
            }
            Signal::Close { session } => {
                let pending = st.pending.remove(&session);
                let known = st.opened.remove(&session).is_some();
                let sp = st.splices.remove(&session);
                drop(st);
                if let Some(tx) = pending {
                    let _ = tx.send(Err(PeerError::Offline(
                        "the lan host refused the session or the other machine is not reachable"
                            .into(),
                    )));
                }
                if let Some(sp) = &sp {
                    sp.close();
                }
                if known || sp.is_some() {
                    emit(SigEvent::Closed {
                        session: hex(&session),
                        reason: "closed".into(),
                    });
                }
            }
        }
    }

    fn host_offer(&self, st: &GuestState, host: PeerKey) -> Result<SessionOffer, PeerError> {
        if self.host_addr.is_none() {
            return Err(PeerError::Offline(
                "the host's address is not known to this machine".into(),
            ));
        }
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        Ok(SessionOffer {
            id: format!("{HOST_TARGET}{n}"),
            session: [0; 16],
            secret: [0; 32],
            stun: Vec::new(),
            peer: host,
            machine: machine_of(&host),
            name: self.name_of(st, &host),
            role: Access::Owner,
            peer_keys: None,
        })
    }
}

impl Signaller for LanSig {
    fn start(&self, events: Sender<SigEvent>) -> io::Result<()> {
        let (link, roster) = {
            let mut st = lock(&self.sh.st);
            st.events = Some(events.clone());
            (
                st.link.clone(),
                st.known.values().cloned().collect::<Vec<_>>(),
            )
        };
        if let Some(l) = link {
            self.sh.announce(&l, None);
            self.sh.hello(&events);
        }
        if !roster.is_empty() {
            let _ = events.send(SigEvent::Roster(roster));
        }
        Ok(())
    }

    fn open(&self, to: &PeerKey, wait: Duration) -> Result<SessionOffer, PeerError> {
        if *to == self.sh.me {
            return Err(PeerError::Protocol(
                "a machine does not open a peer session with itself".into(),
            ));
        }
        let session: SessionId = random().map_err(|e| PeerError::Offline(e.to_string()))?;
        let (tx, rx) = bounded(1);
        let link = {
            let mut st = lock(&self.sh.st);
            if st.stopped {
                return Err(PeerError::Offline("the peer node stopped".into()));
            }
            if st.host == Some(*to) {
                return self.sh.host_offer(&st, *to);
            }
            let Some(link) = st.link.clone() else {
                return Err(PeerError::Offline("not connected to the lan host".into()));
            };
            st.pending.insert(session, tx);
            link
        };
        let ask = Signal::Open {
            session,
            secret: [0; 32],
            from: self.sh.me.0,
            to: to.0,
        };
        if link.send(Msg::Signal(ask)).is_err() {
            lock(&self.sh.st).pending.remove(&session);
            return Err(PeerError::Offline("not connected to the lan host".into()));
        }
        match rx.recv_timeout(wait) {
            Ok(r) => r,
            Err(_) => {
                lock(&self.sh.st).pending.remove(&session);
                Err(PeerError::Offline(
                    "the lan host did not set the session up".into(),
                ))
            }
        }
    }

    fn stream(&self, offer: &SessionOffer, role: PathRole) -> io::Result<PairStream> {
        if offer.id.starts_with(HOST_TARGET) {
            let addr = self
                .sh
                .host_addr
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no host address"))?;
            return crate::net::conn::dial_peer(addr, DIAL_TIMEOUT);
        }
        let session = offer.session;
        // the session stays opened until its splice is in, so segments arriving meanwhile wait early
        let (secret, link) = {
            let st = lock(&self.sh.st);
            (
                st.opened.get(&session).map(|o| o.offer.secret),
                st.link.clone(),
            )
        };
        let (Some(secret), Some(link)) = (secret, link) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the session is not set up any more",
            ));
        };
        #[cfg(all(test, unix))]
        tests::setting_up();
        let weak = Arc::downgrade(&self.sh);
        let ended = Box::new(move || {
            if let Some(sh) = weak.upgrade() {
                lock(&sh.st).splices.remove(&session);
            }
        });
        let (app, sp) = splice::open(
            session,
            secret,
            role,
            Arc::new(LinkOut(link)),
            self.sh.upgrade,
            ended,
        )?;
        let mut st = lock(&self.sh.st);
        if st.stopped {
            sp.close();
            return Err(io::Error::other("the peer node stopped"));
        }
        let Some(opened) = st.opened.remove(&session) else {
            sp.close();
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the session is not set up any more",
            ));
        };
        st.splices.insert(session, sp.clone());
        // under the lock, so nothing delivered from now on overtakes what came early
        opened.early.flush(&sp);
        drop(st);
        Ok(app)
    }

    fn close(&self, session: &str) {
        let Some(sid) = parse_session(session) else {
            return;
        };
        let (link, sp) = {
            let mut st = lock(&self.sh.st);
            st.opened.remove(&sid);
            (st.link.clone(), st.splices.remove(&sid))
        };
        if let Some(sp) = sp {
            sp.close();
        }
        if let Some(l) = link {
            let _ = l.send(Msg::Signal(Signal::Close { session: sid }));
        }
    }

    fn beacon(&self, b: &Beacon) {
        let link = {
            let mut st = lock(&self.sh.st);
            st.beacon = Some(b.clone());
            st.link.clone()
        };
        if let Some(l) = link {
            let _ = l.try_send_ctl(Msg::Signal(Signal::Beacon(b.clone())));
        }
    }

    // the host takes this machine out of the presence it shows the others
    fn stop(&self) {
        let link = {
            let mut st = lock(&self.sh.st);
            st.stopped = true;
            st.events = None;
            self.sh.drop_all(&mut st);
            st.link.clone()
        };
        if let Some(l) = link {
            let _ = l.try_send_ctl(Msg::Signal(Signal::Presence(Vec::new())));
        }
    }

    fn answers_as(&self, offer: &SessionOffer) -> Role {
        if offer.id.starts_with(HOST_TARGET) {
            Role::Host
        } else {
            Role::Peer
        }
    }

    // every host refuses an open to itself, and hears only the one session it keeps for this machine
    fn holds_place(&self) -> Option<bool> {
        let session: SessionId = random().ok()?;
        let (tx, rx) = bounded(1);
        let (link, host, joins) = {
            let mut st = lock(&self.sh.st);
            let (link, host) = (st.link.clone()?, st.host?);
            st.pending.insert(session, tx);
            (link, host, st.joins)
        };
        let ask = Signal::Open {
            session,
            secret: [0; 32],
            from: self.sh.me.0,
            to: host.0,
        };
        let sent = link.send(Msg::Signal(ask)).is_ok();
        let answered = sent && rx.recv_timeout(PLACE_WAIT).is_ok();
        let mut st = lock(&self.sh.st);
        st.pending.remove(&session);
        (sent && st.link.is_some() && st.joins == joins).then_some(answered)
    }

    // a host that keeps every session of a machine needs to hear of the node again; an older one keeps the newest
    // alone, so the connection is made anew
    fn regain(&self) -> bool {
        let (link, beacon) = {
            let st = lock(&self.sh.st);
            (st.link.clone(), st.beacon.clone())
        };
        let Some(link) = link else { return false };
        self.sh.announce(&link, beacon);
        if (0..2).any(|_| self.holds_place() != Some(false)) {
            return false;
        }
        link.close(CloseReason::Local);
        true
    }

    fn joins(&self) -> u64 {
        lock(&self.sh.st).joins
    }
}

// ---- the host side ----

struct Member {
    gid: u64,
    link: Link,
    // the guest's node as it announced itself; None while it runs none
    view: Option<NodeView>,
    opens: VecDeque<Instant>,
}

struct Spliced {
    // the caller and the target
    a: PeerKey,
    b: PeerKey,
    // bytes sent a to b and b to a that the receiver has not credited yet
    unacked: [u64; 2],
    // this host's own end, when it is one of the two
    local: Option<Arc<SpliceIn>>,
    early: Early,
}

impl Spliced {
    fn involves(&self, k: &PeerKey) -> bool {
        self.a == *k || self.b == *k
    }

    fn other(&self, k: &PeerKey) -> Option<PeerKey> {
        if self.a == *k {
            Some(self.b)
        } else if self.b == *k {
            Some(self.a)
        } else {
            None
        }
    }
}

struct HostNode {
    events: Sender<SigEvent>,
    view: NodeView,
}

#[derive(Default)]
struct HubState {
    // the session of each guest machine that carries its node's signals
    members: HashMap<PeerKey, Member>,
    // the other sessions of those machines, newest last; one takes the place when it announces the node
    others: Vec<(PeerKey, Member)>,
    sessions: HashMap<SessionId, Spliced>,
    node: Option<HostNode>,
    known: HashMap<PeerKey, RosterEntry>,
}

struct HubShared {
    me: PeerKey,
    upgrade: bool,
    st: Mutex<HubState>,
    spliced: AtomicU64,
}

// what goes out of the hub once its lock is released
enum Outgoing {
    Ctl(Link, Signal),
    Bulk(Link, Signal),
    Local(Arc<SpliceIn>, Signal),
    Closed(Sender<SigEvent>, SessionId),
}

fn deliver(out: Vec<Outgoing>) {
    for s in out {
        match s {
            Outgoing::Ctl(l, sig) => {
                let _ = l.send(Msg::Signal(sig));
            }
            Outgoing::Bulk(l, sig) => {
                let _ = l.send_out(Out::Msg(Prio::Bulk, Msg::Signal(sig)));
            }
            Outgoing::Local(sp, sig) => match sig {
                Signal::Seg { seg, .. } => {
                    if !sp.seg(seg.0) {
                        sp.close();
                    }
                }
                Signal::Credit { bytes, .. } => sp.credit(bytes),
                Signal::Cand { text, .. } => sp.cand(&text),
                _ => sp.close(),
            },
            Outgoing::Closed(tx, session) => {
                let _ = tx.send(SigEvent::Closed {
                    session: hex(&session),
                    reason: "closed".into(),
                });
            }
        }
    }
}

// the lan host's switchboard for its guests' peer nodes
#[derive(Clone)]
pub struct LanHub {
    sh: Arc<HubShared>,
}

impl LanHub {
    pub fn new(me: PeerKey, upgrade: bool) -> Self {
        Self {
            sh: Arc::new(HubShared {
                me,
                upgrade,
                st: Mutex::new(HubState::default()),
                spliced: AtomicU64::new(0),
            }),
        }
    }

    // segment bytes carried between two guests so far
    pub fn spliced_bytes(&self) -> u64 {
        self.sh.spliced.load(Ordering::Relaxed)
    }

    // machines whose nodes announced themselves, the host's own included
    pub fn announced(&self) -> Vec<PeerKey> {
        let st = lock(&self.sh.st);
        st.node
            .iter()
            .map(|n| PeerKey(n.view.key))
            .chain(
                st.members
                    .iter()
                    .filter(|(_, m)| m.view.is_some())
                    .map(|(k, _)| *k),
            )
            .collect()
    }

    // a guest's sync session attached; it may signal from now on
    pub fn joined(&self, key: PeerKey, gid: u64, link: &Link) {
        link.accept_signals();
        let new = Member {
            gid,
            link: link.clone(),
            view: None,
            opens: VecDeque::new(),
        };
        let mut st = lock(&self.sh.st);
        if st.members.get(&key).is_some_and(|m| m.view.is_some()) {
            st.others.push((key, new));
        } else if let Some(old) = st.members.insert(key, new) {
            st.others.push((key, old));
        }
    }

    // a guest's sync session ended: its sessions end and the others hear it left
    pub fn left(&self, key: PeerKey, gid: u64) {
        let mut out = Vec::new();
        {
            let mut st = lock(&self.sh.st);
            if st.members.get(&key).is_none_or(|m| m.gid != gid) {
                st.others.retain(|(_, m)| m.gid != gid);
                return;
            }
            self.sh.drop_member(&mut st, &key, &mut out);
            if let Some(i) = st.others.iter().rposition(|(k, _)| *k == key) {
                let (_, next) = st.others.remove(i);
                st.members.insert(key, next);
            }
            self.sh.fan_out(&st);
        }
        deliver(out);
    }

    // a signal a guest sent; Err means the guest broke the protocol and its sync session should end
    pub fn on_signal(&self, from: PeerKey, gid: u64, s: Signal) -> Result<(), &'static str> {
        let mut out = Vec::new();
        let r = {
            let mut st = lock(&self.sh.st);
            if st.members.get(&from).is_none_or(|m| m.gid != gid) {
                let runs = matches!(&s, Signal::Presence(l) if !l.is_empty());
                let at = st.others.iter().position(|(_, m)| m.gid == gid);
                let Some(i) = at.filter(|_| runs) else {
                    return Ok(());
                };
                let (_, next) = st.others.remove(i);
                self.sh
                    .end_sessions(&mut st, |x| x.involves(&from), &from, &mut out);
                if let Some(mut old) = st.members.insert(from, next) {
                    old.view = None;
                    st.others.push((from, old));
                }
            }
            self.sh.signal(&mut st, from, s, &mut out)
        };
        deliver(out);
        r
    }

    // the signaller of the host's own node
    pub fn host_sig(&self, name: Name) -> HostSig {
        HostSig {
            hub: self.clone(),
            name,
        }
    }
}

impl HubShared {
    fn drop_member(&self, st: &mut HubState, key: &PeerKey, out: &mut Vec<Outgoing>) {
        if st.members.remove(key).is_none() {
            return;
        }
        self.end_sessions(st, |s| s.involves(key), key, out);
    }

    // ends the matching sessions; the ends other than `gone` hear of it
    fn end_sessions(
        &self,
        st: &mut HubState,
        pick: impl Fn(&Spliced) -> bool,
        gone: &PeerKey,
        out: &mut Vec<Outgoing>,
    ) {
        let ids: Vec<SessionId> = st
            .sessions
            .iter()
            .filter(|(_, s)| pick(s))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(s) = st.sessions.remove(&id) {
                for end in [s.a, s.b] {
                    if end != *gone {
                        self.tell_closed(st, &s, &end, id, out);
                    }
                }
            }
        }
    }

    fn tell_closed(
        &self,
        st: &HubState,
        s: &Spliced,
        end: &PeerKey,
        session: SessionId,
        out: &mut Vec<Outgoing>,
    ) {
        if *end == self.me {
            if let Some(sp) = &s.local {
                out.push(Outgoing::Local(sp.clone(), Signal::Close { session }));
            }
            if let Some(n) = &st.node {
                out.push(Outgoing::Closed(n.events.clone(), session));
            }
        } else if let Some(m) = st.members.get(end) {
            out.push(Outgoing::Ctl(m.link.clone(), Signal::Close { session }));
        }
    }

    fn views(&self, st: &HubState) -> Vec<NodeView> {
        st.node
            .iter()
            .map(|n| n.view.clone())
            .chain(st.members.values().filter_map(|m| m.view.clone()))
            .collect()
    }

    // presence is advisory: a guest whose control queue is full hears the next one
    fn fan_out(&self, st: &HubState) {
        let views = self.views(st);
        for m in st.members.values().filter(|m| m.view.is_some()) {
            let _ = m
                .link
                .try_send_ctl(Msg::Signal(Signal::Presence(views.clone())));
        }
        if let Some(n) = &st.node {
            let roster: Vec<RosterEntry> = st.known.values().cloned().collect();
            let _ = n.events.send(SigEvent::Roster(roster));
            let _ = n
                .events
                .send(SigEvent::Presence(views.iter().map(seen).collect()));
        }
    }

    fn signal(
        &self,
        st: &mut HubState,
        from: PeerKey,
        s: Signal,
        out: &mut Vec<Outgoing>,
    ) -> Result<(), &'static str> {
        match s {
            Signal::Presence(list) => self.presence(st, from, list, out),
            Signal::Beacon(b) => {
                if let Some(v) = st.members.get_mut(&from).and_then(|m| m.view.as_mut()) {
                    v.beacon = Some(b);
                    self.fan_out(st);
                }
                Ok(())
            }
            Signal::Open {
                session,
                from: who,
                to,
                ..
            } => {
                if who != from.0 {
                    return Err("a session opened on behalf of another machine");
                }
                self.open(st, from, session, PeerKey(to), out);
                Ok(())
            }
            Signal::Cand { session, text } => {
                self.relay(st, from, session, Signal::Cand { session, text }, out)
            }
            Signal::Seg { session, seg } => self.seg(st, from, session, seg, out),
            Signal::Credit { session, bytes } => {
                let Some(s) = st.sessions.get_mut(&session) else {
                    return Ok(());
                };
                let Some(_) = s.other(&from) else {
                    return Err("a credit for a session the guest is not part of");
                };
                let back = &mut s.unacked[usize::from(s.a == from)];
                *back = back.saturating_sub(u64::from(bytes));
                self.relay(st, from, session, Signal::Credit { session, bytes }, out)
            }
            Signal::Close { session } => {
                match st.sessions.get(&session).map(|s| s.involves(&from)) {
                    None => Ok(()),
                    Some(false) => Err("a close for a session the guest is not part of"),
                    Some(true) => {
                        if let Some(s) = st.sessions.remove(&session)
                            && let Some(o) = s.other(&from)
                        {
                            self.tell_closed(st, &s, &o, session, out);
                        }
                        Ok(())
                    }
                }
            }
        }
    }

    // a guest announces only its own node, or that it runs none any more
    fn presence(
        &self,
        st: &mut HubState,
        from: PeerKey,
        list: Vec<NodeView>,
        out: &mut Vec<Outgoing>,
    ) -> Result<(), &'static str> {
        // a mount beside the host on its own machine, where the host's node is the one node
        if from == self.me && st.node.is_some() {
            return Ok(());
        }
        let view = match list.as_slice() {
            [] => None,
            [v] if v.key == from.0 => {
                let mut v = v.clone();
                v.access = Access::Editor;
                v.ephemeral = false;
                v.stale = false;
                Some(v)
            }
            _ => return Err("a guest announces only its own node"),
        };
        if let Some(v) = &view {
            let e = lan_entry(v);
            st.known.insert(e.key, e);
        } else {
            self.end_sessions(st, |s| s.involves(&from), &from, out);
        }
        if let Some(m) = st.members.get_mut(&from) {
            m.view = view;
        }
        self.fan_out(st);
        Ok(())
    }

    // a refused open hears a close; the limits are the server's: opens per minute, sessions per key and pair
    fn open(
        &self,
        st: &mut HubState,
        from: PeerKey,
        session: SessionId,
        to: PeerKey,
        out: &mut Vec<Outgoing>,
    ) {
        let now = Instant::now();
        let Some(m) = st.members.get_mut(&from) else {
            return;
        };
        let caller_link = m.link.clone();
        while m
            .opens
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= OPEN_WINDOW)
        {
            m.opens.pop_front();
        }
        let rated = m.opens.len() >= OPENS_PER_MIN;
        if !rated {
            m.opens.push_back(now);
        }
        let caller_node = m.view.is_some();
        let target = st.members.get(&to).filter(|t| t.view.is_some());
        let of = |k: &PeerKey| st.sessions.values().filter(|s| s.involves(k)).count();
        let pair = st
            .sessions
            .values()
            .filter(|s| s.a == from && s.b == to)
            .count();
        let refused = rated
            || !caller_node
            || to == self.me
            || target.is_none()
            || st.sessions.contains_key(&session)
            || of(&from) >= PEER_MAX
            || of(&to) >= PEER_MAX
            || pair >= PAIR_MAX;
        let (Some(target), false) = (target, refused) else {
            out.push(Outgoing::Ctl(caller_link, Signal::Close { session }));
            return;
        };
        let Ok(secret) = random::<32>() else {
            out.push(Outgoing::Ctl(caller_link, Signal::Close { session }));
            return;
        };
        let open = Signal::Open {
            session,
            secret,
            from: from.0,
            to: to.0,
        };
        out.push(Outgoing::Ctl(target.link.clone(), open.clone()));
        out.push(Outgoing::Ctl(caller_link, open));
        st.sessions.insert(
            session,
            Spliced {
                a: from,
                b: to,
                unacked: [0; 2],
                local: None,
                early: Early::default(),
            },
        );
    }

    fn relay(
        &self,
        st: &mut HubState,
        from: PeerKey,
        session: SessionId,
        sig: Signal,
        out: &mut Vec<Outgoing>,
    ) -> Result<(), &'static str> {
        let Some(s) = st.sessions.get_mut(&session) else {
            return Ok(());
        };
        let Some(to) = s.other(&from) else {
            return Err("a signal for a session the guest is not part of");
        };
        if to == self.me {
            match (&s.local, sig) {
                (Some(sp), sig) => out.push(Outgoing::Local(sp.clone(), sig)),
                (None, Signal::Credit { bytes, .. }) => {
                    s.early.credit =
                        (s.early.credit + u64::from(bytes)).min(u64::from(SPLICE_WINDOW));
                }
                (None, Signal::Cand { text, .. }) => s.early.cand = Some(text),
                (None, _) => {}
            }
            return Ok(());
        }
        if let Some(m) = st.members.get(&to) {
            out.push(Outgoing::Ctl(m.link.clone(), sig));
        }
        Ok(())
    }

    // segments go on opaquely within the window; one past it ends the session, not the guest
    fn seg(
        &self,
        st: &mut HubState,
        from: PeerKey,
        session: SessionId,
        seg: crate::proto::Bytes,
        out: &mut Vec<Outgoing>,
    ) -> Result<(), &'static str> {
        let Some(s) = st.sessions.get_mut(&session) else {
            return Ok(());
        };
        let Some(to) = s.other(&from) else {
            return Err("a segment for a session the guest is not part of");
        };
        let dir = usize::from(s.b == from);
        let len = seg.0.len() as u64;
        if s.unacked[dir] + len > u64::from(SPLICE_WINDOW) {
            if let Some(s) = st.sessions.remove(&session) {
                self.tell_closed(st, &s, &from, session, out);
                self.tell_closed(st, &s, &to, session, out);
            }
            return Ok(());
        }
        s.unacked[dir] += len;
        if to == self.me {
            match &s.local {
                Some(sp) => out.push(Outgoing::Local(sp.clone(), Signal::Seg { session, seg })),
                None => {
                    s.early.seg(seg.0);
                }
            }
            return Ok(());
        }
        let Some(m) = st.members.get(&to) else {
            return Ok(());
        };
        self.spliced.fetch_add(len, Ordering::Relaxed);
        out.push(Outgoing::Bulk(m.link.clone(), Signal::Seg { session, seg }));
        Ok(())
    }

    // the host's own end credited what a guest sent it
    fn local_credit(&self, session: SessionId, bytes: u32) {
        let mut st = lock(&self.st);
        if let Some(s) = st.sessions.get_mut(&session) {
            let from_guest = usize::from(s.a == self.me);
            let u = &mut s.unacked[from_guest];
            *u = u.saturating_sub(u64::from(bytes));
        }
    }
}

// the host's own end of a session with a guest: credits pass the hub's books before they go out
struct HubOut {
    hub: Weak<HubShared>,
    session: SessionId,
    link: Link,
}

impl SigOut for HubOut {
    fn bulk(&self, s: Signal) -> Result<(), Option<Signal>> {
        LinkOut(self.link.clone()).bulk(s)
    }

    fn ctl(&self, s: Signal) -> bool {
        if let (Signal::Credit { bytes, .. }, Some(hub)) = (&s, self.hub.upgrade()) {
            hub.local_credit(self.session, *bytes);
        }
        if let (Signal::Close { session }, Some(hub)) = (&s, self.hub.upgrade()) {
            lock(&hub.st).sessions.remove(session);
        }
        self.link.send(Msg::Signal(s)).is_ok()
    }
}

// the lan host's own node signalled through its hub: it opens sessions to guests over their sync sessions and
// takes theirs at its listener
pub struct HostSig {
    hub: LanHub,
    name: Name,
}

impl Signaller for HostSig {
    fn start(&self, events: Sender<SigEvent>) -> io::Result<()> {
        let sh = &self.hub.sh;
        let _ = events.send(SigEvent::Online(true));
        let _ = events.send(SigEvent::Hello {
            machine: machine_of(&sh.me),
            limits: SigLimits::default(),
        });
        let mut st = lock(&sh.st);
        st.node = Some(HostNode {
            events,
            view: own_view(&sh.me, &self.name, None),
        });
        sh.fan_out(&st);
        Ok(())
    }

    fn open(&self, to: &PeerKey, _wait: Duration) -> Result<SessionOffer, PeerError> {
        let sh = &self.hub.sh;
        let session: SessionId = random().map_err(|e| PeerError::Offline(e.to_string()))?;
        let secret: [u8; 32] = random().map_err(|e| PeerError::Offline(e.to_string()))?;
        let mut st = lock(&sh.st);
        let Some(m) = st.members.get(to).filter(|m| m.view.is_some()) else {
            return Err(PeerError::Offline(
                "that machine runs no peer node on this host now".into(),
            ));
        };
        let link = m.link.clone();
        let name = m
            .view
            .as_ref()
            .map(|v| v.name.clone())
            .expect("filtered on a view");
        let of = st.sessions.values().filter(|s| s.involves(to)).count();
        let pair = st
            .sessions
            .values()
            .filter(|s| s.a == sh.me && s.b == *to)
            .count();
        if of >= PEER_MAX || pair >= PAIR_MAX {
            return Err(PeerError::Refused(crate::proto::peer::PeerErr::Busy));
        }
        st.sessions.insert(
            session,
            Spliced {
                a: sh.me,
                b: *to,
                unacked: [0; 2],
                local: None,
                early: Early::default(),
            },
        );
        drop(st);
        let open = Signal::Open {
            session,
            secret,
            from: sh.me.0,
            to: to.0,
        };
        if link.send(Msg::Signal(open)).is_err() {
            lock(&sh.st).sessions.remove(&session);
            return Err(PeerError::Offline("that machine just left".into()));
        }
        Ok(SessionOffer {
            id: hex(&session),
            session,
            secret,
            stun: Vec::new(),
            peer: *to,
            machine: machine_of(to),
            name,
            role: Access::Owner,
            peer_keys: None,
        })
    }

    fn stream(&self, offer: &SessionOffer, role: PathRole) -> io::Result<PairStream> {
        let sh = &self.hub.sh;
        let session = offer.session;
        let link = {
            let st = lock(&sh.st);
            let s = st.sessions.get(&session).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "the session is not set up any more",
                )
            })?;
            let guest = s
                .other(&sh.me)
                .ok_or_else(|| io::Error::other("not this host's session"))?;
            st.members
                .get(&guest)
                .map(|m| m.link.clone())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "that machine left"))?
        };
        let weak = Arc::downgrade(sh);
        let out = Arc::new(HubOut {
            hub: weak.clone(),
            session,
            link,
        });
        let ended = Box::new(move || {
            if let Some(sh) = weak.upgrade() {
                lock(&sh.st).sessions.remove(&session);
            }
        });
        let (app, sp) = splice::open(session, offer.secret, role, out, sh.upgrade, ended)?;
        let mut st = lock(&sh.st);
        match st.sessions.get_mut(&session) {
            Some(s) => {
                s.local = Some(sp.clone());
                // under the lock, so a segment relayed from now on cannot overtake the early ones
                std::mem::take(&mut s.early).flush(&sp);
            }
            None => {
                sp.close();
                return Err(io::Error::new(io::ErrorKind::NotFound, "the session ended"));
            }
        }
        drop(st);
        Ok(app)
    }

    fn close(&self, session: &str) {
        let sh = &self.hub.sh;
        let Some(sid) = parse_session(session) else {
            return;
        };
        let mut out = Vec::new();
        {
            let mut st = lock(&sh.st);
            if let Some(s) = st.sessions.remove(&sid) {
                if let Some(sp) = &s.local {
                    sp.close();
                }
                if let Some(g) = s.other(&sh.me) {
                    sh.tell_closed(&st, &s, &g, sid, &mut out);
                }
            }
        }
        deliver(out);
    }

    fn beacon(&self, b: &Beacon) {
        let sh = &self.hub.sh;
        let mut st = lock(&sh.st);
        if let Some(n) = st.node.as_mut() {
            n.view.beacon = Some(b.clone());
        }
        sh.fan_out(&st);
    }

    fn stop(&self) {
        let sh = &self.hub.sh;
        let mut out = Vec::new();
        {
            let mut st = lock(&sh.st);
            st.node = None;
            let me = sh.me;
            let ids: Vec<SessionId> = st
                .sessions
                .iter()
                .filter(|(_, s)| s.involves(&me))
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                if let Some(s) = st.sessions.remove(&id) {
                    if let Some(sp) = &s.local {
                        sp.close();
                    }
                    if let Some(g) = s.other(&me) {
                        sh.tell_closed(&st, &s, &g, id, &mut out);
                    }
                }
            }
            sh.fan_out(&st);
        }
        deliver(out);
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::crypto::{
        approvals::{Approvals, Via},
        trust::Identity,
    };
    use crate::exec::policy::{Mode, NoRoster};
    use crate::host::engine::{
        Attach, Engine,
        tests::{Tmp, started},
    };
    use crate::net::conn::{CloseReason, In, Session, tests::pair_between};
    use crate::peer::{
        JobOut, Node, NodeCfg, PeerError, PeerVerify, SignalCfg, Verifier,
        live::tests::{Dir, dir, eventually, policy, services},
        services::Services,
        session::tests::quick,
    };
    use crate::proto::{
        Hello, PROTO, RelPath,
        hs::Ceiling,
        peer::{Cmd, Cwd, JobEvent, Limits, SpawnReq},
    };
    use crossbeam_channel::Receiver;
    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::thread::{self, JoinHandle};

    thread_local! {
        static SETTING_UP: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    // runs in `stream` between reading the session and putting its splice in
    pub(super) fn setting_up() {
        if let Some(f) = SETTING_UP.with(|h| h.borrow_mut().take()) {
            f();
        }
    }

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    // an engine serving as a lan host, with its hub
    pub(crate) struct Lan {
        engine: Option<Engine>,
        hub: LanHub,
        id: Identity,
        _tmp: Tmp,
    }

    impl Lan {
        pub(crate) fn new() -> Lan {
            let (tmp, engine) = started(|_| {});
            let id = Identity::generate().unwrap();
            let hub = LanHub::new(id.id(), false);
            let _ = engine.core().lan.set(hub.clone());
            Lan {
                engine: Some(engine),
                hub,
                id,
                _tmp: tmp,
            }
        }

        // a host whose sessions carry no signalling, as a relay host's do
        fn without_hub() -> Lan {
            let (tmp, engine) = started(|_| {});
            let id = Identity::generate().unwrap();
            Lan {
                engine: Some(engine),
                hub: LanHub::new(id.id(), false),
                id,
                _tmp: tmp,
            }
        }

        fn engine(&self) -> &Engine {
            self.engine.as_ref().unwrap()
        }

        // a guest's sync session up to its welcome, as a guest has it when it installs the session
        fn session(&self, guest: &Identity, who: &str) -> Session {
            let (g, h) = pair_between(&self.id, guest);
            self.engine()
                .attach(
                    h,
                    Attach {
                        name: name(who),
                        read_only: false,
                    },
                )
                .unwrap();
            g.link
                .send(Msg::Hello(Hello {
                    proto: PROTO,
                    build: name("test"),
                    have: None,
                }))
                .unwrap();
            loop {
                match g.inbox.recv_timeout(Duration::from_secs(10)).unwrap() {
                    In::Msg(Msg::Welcome(_)) => return g,
                    In::Closed(r) => panic!("closed before the welcome: {r:?}"),
                    _ => {}
                }
            }
        }
    }

    impl Drop for Lan {
        fn drop(&mut self) {
            if let Some(e) = self.engine.take() {
                let _ = e.stop();
            }
        }
    }

    // a guest: its sync session to the lan host and the signaller over it, fed as its event loop feeds it
    pub(crate) struct Guest {
        pub(crate) id: Arc<Identity>,
        lan: LanSig,
        link: Link,
        events: Receiver<SigEvent>,
        pump: Option<JoinHandle<()>>,
    }

    impl Guest {
        pub(crate) fn join(host: &Lan, who: &str) -> Guest {
            let id = Arc::new(Identity::generate().unwrap());
            let g = host.session(&id, who);
            let lan = LanSig::new(id.id(), name(who), None, false);
            // started before it attaches, as a guest's node is, so no presence comes before anyone hears it
            let (tx, events) = crossbeam_channel::unbounded();
            lan.start(tx).unwrap();
            lan.attach(g.link.clone());
            let (l, inbox) = (lan.clone(), g.inbox);
            let pump = thread::spawn(move || {
                for m in inbox.iter() {
                    match m {
                        In::Msg(Msg::Signal(s)) => l.deliver(s),
                        In::Closed(_) => break,
                        _ => {}
                    }
                }
                l.detach();
            });
            Guest {
                id,
                lan,
                link: g.link,
                events,
                pump: Some(pump),
            }
        }

        pub(crate) fn key(&self) -> PeerKey {
            self.id.id()
        }

        fn events(&self) -> Receiver<SigEvent> {
            self.events.clone()
        }
    }

    impl Drop for Guest {
        fn drop(&mut self) {
            self.link.close(CloseReason::Local);
            if let Some(p) = self.pump.take() {
                let _ = p.join();
            }
        }
    }

    fn offers(rx: &Receiver<SigEvent>, wait: Duration) -> Vec<SessionOffer> {
        let until = Instant::now() + wait;
        let mut v = Vec::new();
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(SigEvent::Offer(o)) => v.push(o),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        v
    }

    fn presence_of(rx: &Receiver<SigEvent>, keys: &[PeerKey], with_beacon: Option<PeerKey>) {
        let until = Instant::now() + live_wait();
        loop {
            let left = until
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for the presence");
            if let Ok(SigEvent::Presence(list)) = rx.recv_timeout(left) {
                let has = |k: &PeerKey| list.iter().any(|n| n.view.key == k.0);
                let beacon = with_beacon.is_none_or(|b| {
                    list.iter()
                        .any(|n| n.view.key == b.0 && n.view.beacon.is_some())
                });
                if keys.iter().all(has) && list.len() == keys.len() && beacon {
                    return;
                }
            }
        }
    }

    fn live_wait() -> Duration {
        Duration::from_secs(10)
    }

    fn beacon() -> Beacon {
        Beacon {
            seq: 1,
            cpus: 4,
            load1_milli: 100,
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

    #[test]
    fn the_host_fans_out_presence_and_beacons_and_routes_an_open_to_its_target_only() {
        let host = Lan::new();
        let (a, b, c) = (
            Guest::join(&host, "a"),
            Guest::join(&host, "b"),
            Guest::join(&host, "c"),
        );
        let (ra, rb, rc) = (a.events(), b.events(), c.events());
        let all = [a.key(), b.key(), c.key()];
        presence_of(&ra, &all, None);
        presence_of(&rc, &all, None);
        eventually("the hub to list all three", || {
            host.hub.announced().len() == 3
        });

        a.lan.beacon(&beacon());
        presence_of(&rb, &all, Some(a.key()));

        let offer = a.lan.open(&b.key(), live_wait()).unwrap();
        assert_eq!(offer.peer, b.key());
        let got = offers(&rb, Duration::from_secs(2));
        assert_eq!(got.len(), 1, "the target hears the open");
        assert_eq!(got[0].peer, a.key());
        assert_eq!(got[0].session, offer.session);
        assert_eq!(
            got[0].secret, offer.secret,
            "both ends share the path secret"
        );
        assert_ne!(offer.secret, [0; 32], "the host chose the secret");
        assert!(
            offers(&rc, Duration::from_millis(300)).is_empty(),
            "nobody else does"
        );
        assert!(offers(&ra, Duration::from_millis(100)).is_empty());

        // a guest that leaves takes its sessions and its presence with it
        a.lan.close(&offer.id);
        drop(c);
        presence_of(&ra, &[a.key(), b.key()], None);
    }

    fn beside(host: &Lan, g: &Guest) -> (LanSig, Session) {
        let s = host.session(&g.id, "again");
        let lan = LanSig::new(g.key(), name("again"), None, false);
        lan.attach(s.link.clone());
        (lan, s)
    }

    #[test]
    fn a_second_session_of_a_machine_leaves_its_node_and_takes_it_over_when_it_ends() {
        let host = Lan::new();
        let (a, b) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        let rb = b.events();
        presence_of(&rb, &[a.key(), b.key()], None);
        let (second, s2) = beside(&host, &a);

        // the first one's node is still the one the others reach
        a.lan.beacon(&beacon());
        presence_of(&rb, &[a.key(), b.key()], Some(a.key()));
        let offer = a.lan.open(&b.key(), live_wait()).unwrap();
        a.lan.close(&offer.id);

        let key = a.key();
        drop(a);
        presence_of(&rb, &[b.key()], None);
        let (tx, _rx) = crossbeam_channel::unbounded();
        second.start(tx).unwrap();
        presence_of(&rb, &[key, b.key()], None);
        drop(s2);
    }

    #[test]
    fn a_session_whose_node_starts_later_takes_the_machines_place_once() {
        let host = Lan::new();
        let b = Guest::join(&host, "b");
        eventually("the other guest's node", || {
            host.hub.announced() == [b.key()]
        });
        let id = Arc::new(Identity::generate().unwrap());
        let (s1, s2) = (host.session(&id, "one"), host.session(&id, "two"));
        let one = LanSig::new(id.id(), name("one"), None, false);
        one.attach(s1.link.clone());
        assert_eq!(
            host.hub.announced(),
            [b.key()],
            "a node that does not run is not told of"
        );
        let (tx, _rx) = crossbeam_channel::unbounded();
        one.start(tx).unwrap();
        eventually("the first session's node", || {
            host.hub.announced().contains(&id.id())
        });
        drop(s2);
        thread::sleep(Duration::from_millis(200));
        assert!(host.hub.announced().contains(&id.id()));
    }

    #[test]
    fn a_mount_beside_the_host_never_stands_for_the_hosts_own_node() {
        let host = Lan::new();
        let (tx, _rx) = crossbeam_channel::unbounded();
        host.hub.host_sig(name("host")).start(tx).unwrap();
        let s = host.session(&host.id, "mount");
        let own = own_view(&host.id.id(), &name("mount"), None);
        s.link
            .send(Msg::Signal(Signal::Presence(vec![own])))
            .unwrap();
        let b = Guest::join(&host, "b");
        presence_of(&b.events(), &[host.id.id(), b.key()], None);
        assert_eq!(host.hub.announced().len(), 2);
    }

    #[test]
    fn opens_are_limited_per_minute_per_guest_and_per_pair() {
        let host = Lan::new();
        let (a, b) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        eventually("both announced", || host.hub.announced().len() == 2);
        let first = a.lan.open(&b.key(), live_wait()).unwrap();
        let second = a.lan.open(&b.key(), live_wait()).unwrap();
        assert!(
            matches!(
                a.lan.open(&b.key(), live_wait()),
                Err(PeerError::Offline(_))
            ),
            "two sessions per pair"
        );
        a.lan.close(&first.id);
        a.lan.close(&second.id);
        for _ in 0..OPENS_PER_MIN - 3 {
            let o = a.lan.open(&b.key(), live_wait()).unwrap();
            a.lan.close(&o.id);
        }
        assert!(
            matches!(
                a.lan.open(&b.key(), live_wait()),
                Err(PeerError::Offline(_))
            ),
            "the opens of a minute are spent"
        );
        assert!(
            b.lan.open(&a.key(), live_wait()).is_ok(),
            "another guest keeps its own budget"
        );
        assert!(
            matches!(
                a.lan.open(&a.key(), live_wait()),
                Err(PeerError::Protocol(_))
            ),
            "a guest never opens to itself"
        );
    }

    #[test]
    fn a_guest_announcing_another_machine_loses_its_sync_session() {
        let host = Lan::new();
        let a = Guest::join(&host, "a");
        let forged = own_view(&PeerKey([9; 32]), &name("x"), None);
        a.link
            .send(Msg::Signal(Signal::Presence(vec![forged])))
            .unwrap();
        eventually("the host to drop the session", || a.link.is_closed());
    }

    #[test]
    fn a_host_without_lan_signalling_ends_a_session_that_sends_signals() {
        let host = Lan::without_hub();
        let id = Identity::generate().unwrap();
        let g = host.session(&id, "relay-guest");
        g.link.accept_signals();
        g.link
            .send(Msg::Signal(Signal::Presence(vec![own_view(
                &id.id(),
                &name("relay-guest"),
                None,
            )])))
            .unwrap();
        let until = Instant::now() + live_wait();
        loop {
            match g
                .inbox
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(In::Closed(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        assert!(g.link.is_closed());
    }

    struct Yes;

    impl Verifier for Yes {
        fn verify(&self, _: PeerVerify) -> Option<Ceiling> {
            Some(Ceiling::Editor)
        }
    }

    // a guest's node with real services under an allow-all policy
    pub(crate) struct Peer {
        pub(crate) node: Arc<Node>,
        pub(crate) svc: Arc<Services>,
        pub(crate) approvals: Arc<Approvals>,
        _dir: Dir,
    }

    impl Peer {
        pub(crate) fn start(g: &Guest, tag: &str) -> Peer {
            let d = dir(tag);
            policy(&d.0.join("config"), Mode::AllowAll);
            let approvals = Arc::new(Approvals::load(&d.0).unwrap());
            let svc = services(
                &d,
                g.key(),
                Transport::Lan,
                Arc::new(NoPrompt),
                approvals.clone(),
                Arc::new(NoRoster),
            );
            let node = Arc::new(
                Node::start(NodeCfg {
                    project_id: "lan-test".into(),
                    transport: Transport::Lan,
                    signal: SignalCfg::With(Arc::new(g.lan.clone())),
                    name: name(tag),
                    identity: g.id.clone(),
                    approvals: approvals.clone(),
                    services: svc.clone(),
                    verifier: Arc::new(Yes),
                    timeouts: quick(),
                    relay_host: None,
                })
                .unwrap(),
            );
            Peer {
                node,
                svc,
                approvals,
                _dir: d,
            }
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.node.stop();
            self.svc.shutdown();
        }
    }

    struct NoPrompt;

    impl crate::peer::Prompter for NoPrompt {
        fn interactive(&self) -> bool {
            false
        }
        fn ask(&self, _: crate::peer::ExecAsk) -> crate::exec::policy::Reply {
            crate::exec::policy::Reply::Timeout
        }
    }

    fn echo(word: &str) -> SpawnReq {
        SpawnReq {
            cmd: Cmd::Argv(vec!["echo".into(), word.into()]),
            cwd: Cwd::Project(RelPath::root()),
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: Limits::default(),
            label: None,
            nonce: [7; 16],
        }
    }

    use crate::peer::types::Transport;
    use crate::proto::peer::Beacon;

    #[test]
    fn a_guest_runs_echo_on_another_guest_through_the_hosts_splice() {
        let host = Lan::new();
        let (ga, gb) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        let (a, b) = (Peer::start(&ga, "a"), Peer::start(&gb, "b"));
        eventually("both nodes know each other", || {
            a.node.roster().iter().any(|e| e.key == gb.key())
                && b.node.roster().iter().any(|e| e.key == ga.key())
        });
        let c = a.node.connect(&gb.key()).unwrap();
        for (store, k) in [(&a.approvals, gb.key()), (&b.approvals, ga.key())] {
            assert!(matches!(
                store.standing(&k),
                crate::crypto::approvals::Standing::Approved(ap) if ap.via == Via::Sas
            ));
        }
        let s = c.spawn(echo("spliced")).unwrap();
        let mut out = Vec::new();
        let mut exit = None;
        for item in c.attach(s.job, 0, 1 << 20, false).unwrap() {
            match item.unwrap() {
                JobOut::Data { data, .. } => out.extend_from_slice(&data),
                JobOut::Event(JobEvent::Exited { exit: e, .. }) => exit = Some(e),
                _ => {}
            }
        }
        assert_eq!(out, b"spliced\n");
        assert_eq!(exit.and_then(|e| e.code), Some(0));
        assert!(
            host.hub.spliced_bytes() > 0,
            "the session ran through the host"
        );
    }

    #[test]
    fn segments_reaching_the_target_while_it_sets_its_splice_up_are_kept() {
        let host = Lan::new();
        let (a, b) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        let (ra, rb) = (a.events(), b.events());
        let all = [a.key(), b.key()];
        presence_of(&ra, &all, None);
        presence_of(&rb, &all, None);
        let offer = a.lan.open(&b.key(), live_wait()).unwrap();
        let theirs = offers(&rb, Duration::from_secs(2)).pop().unwrap();
        let (caller, target, hub) = (a.lan.clone(), b.lan.clone(), host.hub.clone());
        let session = theirs.session;
        let (tx, rx) = bounded(1);
        let before = hub.spliced_bytes();
        let held = move || {
            lock(&target.sh.st)
                .opened
                .get(&session)
                .map_or(0, |o| o.early.bytes)
        };
        SETTING_UP.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let app = caller.stream(&offer, PathRole::Guest).unwrap();
                // the caller's opening crosses the hub and reaches the target before its splice is in
                eventually("the caller's first segment", || {
                    hub.spliced_bytes() > before
                });
                let until = Instant::now() + Duration::from_secs(2);
                while held() == 0 && Instant::now() < until {
                    thread::sleep(Duration::from_millis(10));
                }
                tx.send(app).unwrap();
            }));
        });
        let theirs_app = b.lan.stream(&theirs, PathRole::Host).unwrap();
        let app = rx.recv().unwrap();
        (&app).write_all(b"ping").unwrap();
        theirs_app
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut got = [0u8; 4];
        (&theirs_app).read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
    }

    #[test]
    fn a_session_the_other_guest_gives_up_ends_this_guests_stream_at_once() {
        let host = Lan::new();
        let (a, b) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        let (ra, rb) = (a.events(), b.events());
        let all = [a.key(), b.key()];
        presence_of(&ra, &all, None);
        presence_of(&rb, &all, None);
        let offer = a.lan.open(&b.key(), live_wait()).unwrap();
        let theirs = offers(&rb, Duration::from_secs(2)).pop().unwrap();
        let app = a.lan.stream(&offer, PathRole::Guest).unwrap();
        let theirs_app = b.lan.stream(&theirs, PathRole::Host).unwrap();
        (&theirs_app).write_all(b"verify").unwrap();
        app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = [0u8; 6];
        (&app).read_exact(&mut got).unwrap();
        assert_eq!(&got, b"verify");
        // the target refuses while its own end is still open, as a node in a code compare does; the path would
        // otherwise wait for a carrier long past any handshake timeout
        b.lan.close(&theirs.id);
        let mut rest = Vec::new();
        let r = (&app).read_to_end(&mut rest);
        assert!(r.is_ok(), "the caller's stream did not end: {r:?}");
        drop(theirs_app);
    }

    #[test]
    fn a_guest_approved_as_viewer_is_refused_exec_on_a_lan() {
        let host = Lan::new();
        let (ga, gb) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        let (a, b) = (Peer::start(&ga, "va"), Peer::start(&gb, "vb"));
        a.approvals
            .approve(crate::cloud::relay_host::tests::approval_of(
                &gb.id.public,
                Ceiling::Editor,
                Via::Sas,
            ))
            .unwrap();
        b.approvals
            .approve(crate::cloud::relay_host::tests::approval_of(
                &ga.id.public,
                Ceiling::Viewer,
                Via::Sas,
            ))
            .unwrap();
        eventually("both nodes know each other", || {
            a.node.roster().iter().any(|e| e.key == gb.key())
                && b.node.roster().iter().any(|e| e.key == ga.key())
        });
        let c = a.node.connect(&gb.key()).unwrap();
        assert!(c.inventory().is_ok(), "a viewer still reads the inventory");
        assert!(matches!(c.spawn(echo("no")), Err(PeerError::Viewer)));
    }
}
