// the proj server as signaller: the control websocket `/ws/projects/{id}/peers` with presence, beacons, the roster
// and session offers, and per session a data leg `/peers/{session}` plus the direct quic upgrade under the noise session

use super::{NodeSeen, PeerError, RosterEntry, SessionOffer, SigEvent, SigLimits, Signaller};
use crate::cloud::{
    Account,
    dialer::shard_backoff,
    direct::{self, Cand, Params, Signals},
    driver::{self, PathHandle, WsError, WsPorts, ws_connect},
    path::{CarrierId, PathRole},
    rt,
};
use crate::crypto::{
    approvals::storable_name,
    trust::{PeerKey, PublicKeys},
};
use crate::proto::{
    Name,
    peer::{
        Beacon, NodeView, PeerErr, SessionId,
        ctl::{In, NodeInfo, Out, PeerOpen, PeerReady, RosterKey},
    },
};
use crate::sys::ipc::PairStream;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use crossbeam_channel::{Sender, bounded};
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, watch},
    time::{interval, interval_at, sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
    },
};

// the server drops a control connection after 45 s without a frame from the node
pub const PING_EVERY: Duration = Duration::from_secs(15);
const CTL_MIN: Duration = Duration::from_secs(1);
const CTL_MAX: Duration = Duration::from_secs(15);
const CTL_TICK: Duration = Duration::from_secs(1);
// a control socket that delivers nothing at all, pongs included, for this long is dead
const CTL_SILENT: Duration = Duration::from_secs(45);
const CTL_CONNECT: Duration = Duration::from_secs(10);
const CTL_TEXT_QUEUE: usize = 64;
const LEG_WAIT: Duration = Duration::from_secs(10);
const LEG_MIN: Duration = Duration::from_millis(500);
const LEG_MAX: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// wall-clock time of the last contact with the server, which keeps counting while the machine sleeps
pub(crate) type Heard = Arc<Mutex<Option<SystemTime>>>;

// a control websocket: `text_rx` ends when the socket closes or falls silent, and dropping `text_tx` closes it
pub(crate) struct CtlPorts {
    pub(crate) text_tx: mpsc::UnboundedSender<String>,
    pub(crate) text_rx: mpsc::Receiver<String>,
}

pub(crate) async fn ctl_connect(
    url: &str,
    bearer: &str,
    heard: Heard,
) -> Result<CtlPorts, WsError> {
    let mut req = url
        .into_client_request()
        .map_err(|e| WsError::Other(e.to_string()))?;
    let auth = HeaderValue::from_str(&format!("Bearer {bearer}"))
        .map_err(|_| WsError::Other("token contains invalid characters".into()))?;
    req.headers_mut().insert(AUTHORIZATION, auth);
    let connect = tokio_tungstenite::connect_async_with_config(req, None, true);
    match timeout(CTL_CONNECT, connect).await {
        Err(_) => Err(WsError::Timeout),
        Ok(Err(tungstenite::Error::Http(resp))) => Err(WsError::Status(resp.status().as_u16())),
        Ok(Err(e)) => Err(WsError::Other(e.to_string())),
        Ok(Ok((ws, _))) => Ok(ctl_ports(ws, heard, PING_EVERY, CTL_SILENT)),
    }
}

// a ping carries the time it was sent, so a pong read late, after a sleep, never counts as recent contact
fn ping_stamp(t: SystemTime) -> Vec<u8> {
    let ms = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX).to_be_bytes().to_vec()
}

fn pong_time(payload: &[u8]) -> Option<SystemTime> {
    let ms = u64::from_be_bytes(payload.try_into().ok()?);
    UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

fn ctl_ports<S>(ws: WebSocketStream<S>, heard: Heard, every: Duration, silent: Duration) -> CtlPorts
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::channel::<String>(CTL_TEXT_QUEUE);
    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    *lock(&heard) = Some(SystemTime::now());
    tokio::spawn(async move {
        let _done = done_tx;
        while let Ok(Some(Ok(m))) = timeout(silent, stream.next()).await {
            match m {
                Message::Text(t) => {
                    if !driver::oversized_signal(t.as_str()) {
                        let _ = in_tx.try_send(t.as_str().to_owned());
                    }
                }
                Message::Pong(p) => {
                    if let Some(at) = pong_time(&p) {
                        *lock(&heard) = Some(at);
                    }
                }
                Message::Close(_) => return,
                _ => {}
            }
        }
    });
    tokio::spawn(async move {
        let mut ping = interval_at(tokio::time::Instant::now() + every, every);
        loop {
            let m = tokio::select! {
                // the owner is done with the socket, and what it sent last is out
                t = out_rx.recv() => match t {
                    Some(t) => Message::text(t),
                    None => break,
                },
                _ = ping.tick() => Message::Ping(ping_stamp(SystemTime::now()).into()),
                _ = &mut done_rx => break,
            };
            if !matches!(timeout(silent, sink.send(m)).await, Ok(Ok(()))) {
                break;
            }
        }
        let _ = timeout(CTL_MIN, sink.close()).await;
    });
    CtlPorts {
        text_tx: out_tx,
        text_rx: in_rx,
    }
}

// the server names sessions by url-safe base64 of 16 random bytes
pub(crate) fn session_id(s: &str) -> Option<SessionId> {
    URL_SAFE_NO_PAD.decode(s).ok()?.try_into().ok()
}

fn name_for(raw: &str, key: &PeerKey) -> Name {
    match Name::new(raw) {
        Ok(n) => storable_name(&n, key),
        Err(_) => Name::new(&key.fpr_hex()).expect("hex digits are a valid name"),
    }
}

fn plain_name(raw: &str) -> Name {
    Name::new(raw).unwrap_or_else(|_| Name::new("unknown").expect("static names are valid"))
}

pub(crate) fn roster_entry(k: &RosterKey) -> Option<RosterEntry> {
    let key = PeerKey::from_b64(&k.key)?;
    Some(RosterEntry {
        key,
        machine: k.machine.clone(),
        name: name_for(&k.name, &key),
        role: k.role,
        ephemeral: k.ephemeral,
        scoped: k.scoped,
    })
}

pub(crate) fn node_seen(n: &NodeInfo) -> Option<NodeSeen> {
    let key = PeerKey::from_b64(&n.key_id)?;
    Some(NodeSeen {
        machine: n.machine.clone(),
        view: NodeView {
            key: key.0,
            name: name_for(&n.name, &key),
            os: plain_name(&n.os),
            arch: plain_name(&n.arch),
            access: n.role,
            ephemeral: n.ephemeral,
            beacon: n.beacon.clone(),
            stale: n.stale,
        },
        age: n.age_ms.map(Duration::from_millis),
    })
}

pub(crate) fn offer_of_peer(p: &PeerOpen) -> Option<SessionOffer> {
    let key = PeerKey::from_b64(&p.key)?;
    Some(SessionOffer {
        id: p.session.clone(),
        session: session_id(&p.session)?,
        secret: direct::parse_secret(&p.path_secret)?,
        stun: p.stun.clone(),
        peer: key,
        machine: p.from_machine.clone(),
        name: name_for(&p.name, &key),
        role: p.role,
        peer_keys: None,
    })
}

// the stated target keys must hash to the key id the server names, or the offer is unusable
pub(crate) fn offer_of_ready(r: &PeerReady) -> Option<SessionOffer> {
    let key = PeerKey::from_b64(&r.to_key_id)?;
    let keys = PublicKeys::from_export(&r.host_key).filter(|k| k.id() == key)?;
    Some(SessionOffer {
        id: r.session.clone(),
        session: session_id(&r.session)?,
        secret: direct::parse_secret(&r.path_secret)?,
        stun: r.stun.clone(),
        peer: key,
        machine: r.to_machine.clone(),
        name: name_for(&r.name, &key),
        role: r.role,
        peer_keys: Some(keys),
    })
}

fn open_error(code: &str, message: &str) -> PeerError {
    match code {
        "unknown" => PeerError::Unknown,
        "offline" => PeerError::Offline("that machine is not connected".into()),
        "busy" => PeerError::Refused(PeerErr::Busy),
        "rate" => PeerError::Refused(PeerErr::Limit),
        _ => PeerError::Offline(format!("the proj server refused the session: {message}")),
    }
}

fn status_message(s: u16) -> String {
    match s {
        401 => "not signed in; run `proj login`".into(),
        402 => "a paid plan is required for peer sessions".into(),
        403 | 404 => {
            "the project does not exist any more or is not shared with this account".into()
        }
        409 | 426 => {
            "this machine's registration is out of date; run `proj update` then `proj login`".into()
        }
        _ => format!("the proj server refused the peer channel (HTTP {s})"),
    }
}

fn bye_message(reason: &str) -> Option<&'static str> {
    match reason {
        "revoked" => Some("this machine was revoked; run `proj login`"),
        "plan" => Some("the plan for this project ended"),
        "deleted" => Some("the project was deleted"),
        "replaced" => {
            Some("another proj process of this machine took over the project's peer channel")
        }
        _ => None,
    }
}

#[derive(Debug)]
pub(crate) enum Act {
    Send(Out),
    Emit(SigEvent),
    // the answer to the open with this reference
    Ready(u64, Result<SessionOffer, PeerError>),
    Cand { session: String, text: String },
    // a session this node will never use: the server frees it
    Refuse(String),
    Hangup,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum After {
    Retry(Duration),
    Stop(String),
}

// the control channel without its io: what a frame, a tick or a lost connection means, against any clock
pub(crate) struct CtlCore {
    online: bool,
    last_out: Option<Instant>,
    backoff: Duration,
    shard: u32,
    ending: Option<After>,
}

impl CtlCore {
    pub(crate) fn new() -> Self {
        Self {
            online: false,
            last_out: None,
            backoff: CTL_MIN,
            shard: 0,
            ending: None,
        }
    }

    fn bump(&mut self) -> Duration {
        let d = self.backoff;
        self.backoff = (self.backoff * 2).min(CTL_MAX);
        d
    }

    pub(crate) fn connected(&mut self, now: Instant) -> Vec<Act> {
        self.online = true;
        self.last_out = Some(now);
        self.backoff = CTL_MIN;
        self.shard = 0;
        self.ending = None;
        vec![Act::Emit(SigEvent::Online(true))]
    }

    pub(crate) fn sent(&mut self, now: Instant) {
        self.last_out = Some(now);
    }

    // a ping whenever nothing else went out for `PING_EVERY`
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<Act> {
        match self.last_out {
            Some(t) if self.online && now.saturating_duration_since(t) >= PING_EVERY => {
                vec![Act::Send(Out::Ping)]
            }
            _ => Vec::new(),
        }
    }

    pub(crate) fn text(&mut self, t: &str) -> Vec<Act> {
        let Ok(m) = In::parse(t) else {
            return Vec::new();
        };
        match m {
            In::Hello {
                machine, limits, ..
            } => vec![Act::Emit(SigEvent::Hello {
                machine,
                limits: SigLimits {
                    peer_max: usize::try_from(limits.peer_max).unwrap_or(usize::MAX),
                    pair_max: usize::try_from(limits.pair_max).unwrap_or(usize::MAX),
                    stale_after: Duration::from_secs(limits.stale_after_s),
                },
            })],
            In::Roster { keys } => vec![Act::Emit(SigEvent::Roster(
                keys.iter().filter_map(roster_entry).collect(),
            ))],
            In::Presence { nodes } => vec![Act::Emit(SigEvent::Presence(
                nodes.iter().filter_map(node_seen).collect(),
            ))],
            In::Node { node } => node_seen(&node)
                .map(|s| Act::Emit(SigEvent::Upsert(s)))
                .into_iter()
                .collect(),
            In::Leave { machine } => vec![Act::Emit(SigEvent::Leave(machine))],
            In::Beacon {
                machine,
                beacon,
                stale,
            } => vec![Act::Emit(SigEvent::Beacon {
                machine,
                beacon,
                stale,
            })],
            In::Peer(p) => match offer_of_peer(&p) {
                Some(o) => vec![Act::Emit(SigEvent::Offer(o))],
                None => vec![Act::Refuse(p.session)],
            },
            In::PeerReady(r) => {
                let offer = offer_of_ready(&r).ok_or_else(|| {
                    PeerError::Protocol("the proj server sent an unusable session".into())
                });
                match (r.reference, offer) {
                    (Some(at), offer) => vec![Act::Ready(at, offer)],
                    (None, _) => vec![Act::Refuse(r.session)],
                }
            }
            In::Cand { session, text } => vec![Act::Cand { session, text }],
            In::Closed { session, reason } => vec![Act::Emit(SigEvent::Closed { session, reason })],
            In::Error {
                code,
                message,
                reference,
                session,
                ..
            } => match (reference, session) {
                (Some(at), _) => vec![Act::Ready(at, Err(open_error(&code, &message)))],
                (None, Some(session)) if code == "no_session" => {
                    vec![Act::Emit(SigEvent::Closed {
                        session,
                        reason: code,
                    })]
                }
                _ => Vec::new(),
            },
            In::Bye { reason } => {
                self.ending = Some(match bye_message(&reason) {
                    Some(why) => After::Stop(why.into()),
                    None => After::Retry(CTL_MIN),
                });
                vec![Act::Hangup]
            }
            In::SharedRotate { project } => vec![Act::Emit(SigEvent::SharedRotate(project))],
            In::Unknown => Vec::new(),
        }
    }

    pub(crate) fn closed(&mut self) -> (Vec<Act>, After) {
        let was = std::mem::replace(&mut self.online, false);
        let after = match self.ending.take() {
            Some(a) => a,
            None => After::Retry(self.bump()),
        };
        let acts = if was {
            vec![Act::Emit(SigEvent::Online(false))]
        } else {
            Vec::new()
        };
        (acts, after)
    }

    // 421: another instance holds the project, so retry soon; a refusal that cannot change stops the channel
    pub(crate) fn failed(&mut self, status: Option<u16>) -> After {
        match status {
            Some(421) => {
                let d = shard_backoff(self.shard);
                self.shard = self.shard.saturating_add(1);
                After::Retry(d)
            }
            Some(s @ (401..=404 | 409 | 426)) => After::Stop(status_message(s)),
            _ => After::Retry(self.bump()),
        }
    }
}

type CandTx = Arc<watch::Sender<Option<Cand>>>;

struct Shared {
    account: Account,
    project_id: String,
    out: Mutex<Option<mpsc::UnboundedSender<Out>>>,
    pending: Mutex<HashMap<u64, Sender<Result<SessionOffer, PeerError>>>>,
    next_ref: AtomicU64,
    cands: Mutex<HashMap<String, CandTx>>,
    events: Mutex<Option<crossbeam_channel::Sender<SigEvent>>>,
    stop: watch::Sender<bool>,
}

pub struct ServerSig {
    sh: Arc<Shared>,
}

impl ServerSig {
    pub fn new(account: Account, project_id: String) -> Self {
        let (stop, _) = watch::channel(false);
        Self {
            sh: Arc::new(Shared {
                account,
                project_id,
                out: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                next_ref: AtomicU64::new(1),
                cands: Mutex::new(HashMap::new()),
                events: Mutex::new(None),
                stop,
            }),
        }
    }
}

impl Shared {
    fn ws_path(&self, tail: &str) -> String {
        self.account
            .cfg()
            .ws_url(&format!("/ws/projects/{}/{tail}", self.project_id))
    }

    fn emit(&self, ev: SigEvent) {
        if let Some(tx) = lock(&self.events).as_ref() {
            let _ = tx.send(ev);
        }
    }

    fn send(&self, o: Out) -> bool {
        lock(&self.out)
            .as_ref()
            .is_some_and(|tx| tx.send(o).is_ok())
    }

    fn fail_pending(&self) {
        for (_, tx) in lock(&self.pending).drain() {
            let _ = tx.send(Err(PeerError::Offline(
                "the connection to the proj server closed".into(),
            )));
        }
    }

    // true when the connection must end
    fn apply(
        &self,
        core: &mut CtlCore,
        text_tx: &mpsc::UnboundedSender<String>,
        acts: Vec<Act>,
    ) -> bool {
        let mut hang = false;
        for a in acts {
            match a {
                Act::Send(o) => {
                    if let Ok(t) = o.text()
                        && text_tx.send(t).is_ok()
                    {
                        core.sent(Instant::now());
                    }
                }
                Act::Emit(ev) => self.emit(ev),
                Act::Ready(at, res) => match lock(&self.pending).remove(&at) {
                    Some(tx) => {
                        let _ = tx.send(res);
                    }
                    None => {
                        if let Ok(o) = res
                            && let Ok(t) = (Out::Close { session: o.id }).text()
                            && text_tx.send(t).is_ok()
                        {
                            core.sent(Instant::now());
                        }
                    }
                },
                Act::Cand { session, text } => {
                    let tx = lock(&self.cands).get(&session).cloned();
                    if let (Some(tx), Some(c)) = (tx, direct::parse_cand(&text)) {
                        tx.send_replace(Some(c));
                    }
                }
                Act::Refuse(session) => {
                    if let Ok(t) = (Out::Close { session }).text()
                        && text_tx.send(t).is_ok()
                    {
                        core.sent(Instant::now());
                    }
                }
                Act::Hangup => hang = true,
            }
        }
        hang
    }

    async fn run_conn(
        &self,
        core: &mut CtlCore,
        ports: CtlPorts,
        stop: &mut watch::Receiver<bool>,
    ) -> After {
        let CtlPorts {
            text_tx,
            mut text_rx,
        } = ports;
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        *lock(&self.out) = Some(out_tx);
        let acts = core.connected(Instant::now());
        let mut hang = self.apply(core, &text_tx, acts);
        let mut tick = interval(CTL_TICK);
        while !hang {
            tokio::select! {
                t = text_rx.recv() => match t {
                    Some(t) => {
                        let acts = core.text(&t);
                        hang = self.apply(core, &text_tx, acts);
                    }
                    None => break,
                },
                o = out_rx.recv() => {
                    if let Some(o) = o {
                        hang = self.apply(core, &text_tx, vec![Act::Send(o)]);
                    }
                },
                _ = tick.tick() => {
                    let acts = core.tick(Instant::now());
                    hang = self.apply(core, &text_tx, acts);
                },
                _ = stop.changed() => break,
            }
        }
        *lock(&self.out) = None;
        self.fail_pending();
        let (acts, after) = core.closed();
        self.apply(core, &text_tx, acts);
        after
    }

    async fn control(self: Arc<Self>) {
        let url = self.ws_path("peers");
        let mut stop = self.stop.subscribe();
        let mut core = CtlCore::new();
        loop {
            if *stop.borrow() {
                break;
            }
            let after = match ctl_connect(&url, &self.account.token, Heard::default()).await {
                Ok(ports) => self.run_conn(&mut core, ports, &mut stop).await,
                Err(WsError::Status(s)) => core.failed(Some(s)),
                Err(_) => core.failed(None),
            };
            if *stop.borrow() {
                break;
            }
            match after {
                After::Stop(why) => {
                    self.emit(SigEvent::Fatal(why));
                    break;
                }
                After::Retry(d) => {
                    tokio::select! {
                        () = sleep(d) => {}
                        _ = stop.changed() => {}
                    }
                }
            }
        }
        *lock(&self.out) = None;
        self.fail_pending();
    }

    async fn path(self: Arc<Self>, offer: SessionOffer, role: PathRole) -> io::Result<PairStream> {
        let url = self.ws_path(&format!("peers/{}", offer.id));
        let token = self.account.token.clone();
        let ports = timeout(LEG_WAIT, connect_leg(&url, &token))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "the data leg did not connect")
            })??;
        let WsPorts {
            link,
            text_tx,
            text_rx,
        } = ports;
        let (app, drv) = crate::sys::ipc::pair()?;
        let (handle, carriers) = driver::channel();
        driver::spawn_session(drv, carriers, role)?;
        handle.attach(CarrierId::Relay, link);
        let (in_tx, in_rx) = watch::channel(None);
        let in_tx = Arc::new(in_tx);
        lock(&self.cands).insert(offer.id.clone(), in_tx.clone());
        let (out_tx, out_rx) = mpsc::channel(direct::OUT_QUEUE);
        tokio::spawn(keep_leg(
            url,
            token,
            handle.clone(),
            (text_tx, text_rx),
            in_tx,
            out_rx,
        ));
        let params = Params {
            role,
            session: offer.session,
            secret: offer.secret,
            stun: offer.stun.clone(),
        };
        tokio::spawn(direct::run(
            params,
            handle.clone(),
            Signals {
                tx: out_tx,
                rx: in_rx,
            },
        ));
        let (sh, id) = (self.clone(), offer.id);
        tokio::spawn(async move {
            direct::ended(&handle).await;
            lock(&sh.cands).remove(&id);
        });
        Ok(app)
    }
}

async fn connect_leg(url: &str, token: &str) -> io::Result<WsPorts> {
    let mut n = 0;
    loop {
        match ws_connect(url, token).await {
            Ok(p) => return Ok(p),
            Err(WsError::Status(421)) => {
                sleep(shard_backoff(n)).await;
                n += 1;
            }
            Err(e) => return Err(io::Error::other(e.to_string())),
        }
    }
}

type Leg = (mpsc::UnboundedSender<String>, mpsc::Receiver<String>);

// candidates go out on the data leg, come in on it or the control channel; a dropped leg is reopened
async fn keep_leg(
    url: String,
    token: String,
    handle: PathHandle,
    first: Leg,
    in_tx: CandTx,
    mut out_rx: mpsc::Receiver<String>,
) {
    let mut leg = Some(first);
    let mut backoff = LEG_MIN;
    loop {
        if let Some((tx, mut rx)) = leg.take() {
            tokio::select! {
                () = direct::pump(&tx, &mut rx, &mut out_rx, &in_tx) => {}
                () = direct::ended(&handle) => return,
            }
        }
        loop {
            tokio::select! {
                () = sleep(backoff) => {}
                () = direct::ended(&handle) => return,
            }
            match ws_connect(&url, &token).await {
                Ok(WsPorts {
                    link,
                    text_tx,
                    text_rx,
                }) => {
                    if !handle.attach(CarrierId::Relay, link) {
                        return;
                    }
                    leg = Some((text_tx, text_rx));
                    backoff = LEG_MIN;
                    break;
                }
                Err(WsError::Status(401..=404)) => return,
                Err(_) => backoff = (backoff * 2).min(LEG_MAX),
            }
        }
    }
}

impl Signaller for ServerSig {
    fn start(&self, events: crossbeam_channel::Sender<SigEvent>) -> io::Result<()> {
        *lock(&self.sh.events) = Some(events);
        rt::spawn(self.sh.clone().control())?;
        Ok(())
    }

    fn open(&self, to: &PeerKey, wait: Duration) -> Result<SessionOffer, PeerError> {
        let at = self.sh.next_ref.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = bounded(1);
        lock(&self.sh.pending).insert(at, tx);
        if !self.sh.send(Out::open(at, to)) {
            lock(&self.sh.pending).remove(&at);
            return Err(PeerError::Offline(
                "not connected to the proj server".into(),
            ));
        }
        match rx.recv_timeout(wait) {
            Ok(r) => r,
            Err(_) => {
                lock(&self.sh.pending).remove(&at);
                Err(PeerError::Offline(
                    "the proj server did not set the session up".into(),
                ))
            }
        }
    }

    fn stream(&self, offer: &SessionOffer, role: PathRole) -> io::Result<PairStream> {
        rt::block_on(self.sh.clone().path(offer.clone(), role))?
    }

    fn close(&self, session: &str) {
        lock(&self.sh.cands).remove(session);
        self.sh.send(Out::Close {
            session: session.to_owned(),
        });
    }

    fn beacon(&self, b: &Beacon) {
        self.sh.send(Out::Beacon(b.clone()));
    }

    fn stop(&self) {
        self.sh.stop.send_replace(true);
        self.sh.fail_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::trust::Identity;
    use crate::proto::peer::Access;
    use serde_json::json;

    fn key(n: u8) -> String {
        PeerKey([n; 32]).to_b64()
    }

    fn sid(n: u8) -> String {
        URL_SAFE_NO_PAD.encode([n; 16])
    }

    fn secret() -> String {
        PeerKey([7; 32]).to_b64()
    }

    fn one(acts: Vec<Act>) -> Act {
        assert_eq!(acts.len(), 1, "{acts:?}");
        acts.into_iter().next().unwrap()
    }

    fn emitted(acts: Vec<Act>) -> SigEvent {
        match one(acts) {
            Act::Emit(ev) => ev,
            a => panic!("expected an event, got {a:?}"),
        }
    }

    fn beacon_json() -> serde_json::Value {
        json!({
            "seq": 3, "cpus": 4, "load1_milli": 100, "cpu_free_milli": 3500, "mem_total": 8u64 << 30,
            "mem_avail": 2u64 << 30, "jobs_running": 1, "jobs_max": 4, "exec_mode": "ask", "pty": true,
            "version": "0.4.0",
        })
    }

    fn node_json(machine: &str, n: u8, beacon: serde_json::Value) -> serde_json::Value {
        json!({
            "machine": machine, "name": "box", "key_id": key(n), "os": "linux", "arch": "x86_64",
            "role": "editor", "ephemeral": true, "scoped": false, "since": "2026-12-14T10:00:00Z",
            "beacon": beacon, "stale": false, "age_ms": 2000,
        })
    }

    // the server batches beacons into presence lists, so each list replaces the last and refreshes its ages
    #[test]
    fn a_presence_list_replaces_the_machines_and_their_beacons_without_beacon_frames() {
        let mut c = CtlCore::new();
        let t0 = Instant::now();
        let _ = c.connected(t0);
        let mut at = |nodes: serde_json::Value| {
            let frame = json!({"t": "presence", "nodes": nodes});
            match emitted(c.text(&frame.to_string())) {
                SigEvent::Presence(p) => p,
                ev => panic!("{ev:?}"),
            }
        };
        let mut old = node_json("m3", 3, beacon_json());
        old["age_ms"] = json!(60_000);
        let mut seen = crate::peer::Presence::default();
        seen.replace(at(json!([node_json("m2", 2, beacon_json()), old])), t0);
        let stale_after = Duration::from_secs(45);
        let list = seen.list(t0, Some("m1"), stale_after);
        assert_eq!(
            list.iter().map(|n| n.machine.as_str()).collect::<Vec<_>>(),
            ["m2", "m3"]
        );
        assert!(list[1].view.stale, "a beacon a minute old is stale");

        let mut fresh = beacon_json();
        fresh["seq"] = json!(9);
        let mut m3 = node_json("m3", 3, fresh);
        m3["age_ms"] = json!(0);
        let t1 = t0 + Duration::from_secs(5);
        seen.replace(
            at(json!([m3, node_json("m4", 4, serde_json::Value::Null)])),
            t1,
        );
        let list = seen.list(t1, Some("m1"), stale_after);
        assert_eq!(
            list.iter().map(|n| n.machine.as_str()).collect::<Vec<_>>(),
            ["m3", "m4"],
            "a machine missing from the list is gone"
        );
        let m3 = &list[0];
        assert_eq!(m3.view.beacon.as_ref().map(|b| b.seq), Some(9));
        assert!(
            !m3.view.stale,
            "the list's own beacon and age make it fresh"
        );
        assert_eq!(m3.age, Some(Duration::ZERO));
        assert!(list[1].view.beacon.is_none());
    }

    #[test]
    fn every_server_frame_turns_into_its_event() {
        let mut c = CtlCore::new();
        let t0 = Instant::now();
        assert!(matches!(emitted(c.connected(t0)), SigEvent::Online(true)));

        let hello = json!({"t": "hello", "project": "p", "machine": "m1", "limits": {
            "signal_max": 4096, "peer_max": 8, "pair_max": 2, "opens_per_minute": 20, "beacon_every_s": 5,
            "stale_after_s": 45, "pending_s": 30, "idle_s": 45}});
        match emitted(c.text(&hello.to_string())) {
            SigEvent::Hello { machine, limits } => {
                assert_eq!(machine, "m1");
                assert_eq!(limits.peer_max, 8);
                assert_eq!(limits.pair_max, 2);
                assert_eq!(limits.stale_after, Duration::from_secs(45));
            }
            ev => panic!("{ev:?}"),
        }

        let roster = json!({"t": "roster", "keys": [
            {"key": key(1), "machine": "m1", "name": "laptop", "role": "owner", "ephemeral": false, "scoped": false},
            {"key": "not a key", "machine": "m9", "name": "x", "role": "editor", "ephemeral": false, "scoped": false},
            {"key": key(2), "machine": "m2", "name": "box", "role": "viewer", "ephemeral": true, "scoped": true},
        ]});
        match emitted(c.text(&roster.to_string())) {
            SigEvent::Roster(r) => {
                assert_eq!(r.len(), 2, "an unusable key is skipped");
                assert_eq!(r[0].key, PeerKey([1; 32]));
                assert_eq!(r[0].role, Access::Owner);
                assert!(r[1].ephemeral && r[1].scoped);
                assert_eq!(r[1].name.as_str(), "box");
            }
            ev => panic!("{ev:?}"),
        }

        let presence = json!({"t": "presence", "nodes": [node_json("m2", 2, beacon_json()), node_json("m3", 3, serde_json::Value::Null)]});
        match emitted(c.text(&presence.to_string())) {
            SigEvent::Presence(p) => {
                assert_eq!(p.len(), 2);
                assert_eq!(p[0].machine, "m2");
                assert_eq!(p[0].age, Some(Duration::from_millis(2000)));
                assert_eq!(p[0].view.beacon.as_ref().unwrap().seq, 3);
                assert!(p[0].view.ephemeral);
                assert!(p[1].view.beacon.is_none());
            }
            ev => panic!("{ev:?}"),
        }
        let node = json!({"t": "node", "node": node_json("m4", 4, serde_json::Value::Null)});
        assert!(
            matches!(emitted(c.text(&node.to_string())), SigEvent::Upsert(s) if s.machine == "m4")
        );
        let leave = json!({"t": "leave", "machine": "m4"});
        assert!(matches!(emitted(c.text(&leave.to_string())), SigEvent::Leave(m) if m == "m4"));
        let beacon =
            json!({"t": "beacon", "machine": "m2", "beacon": beacon_json(), "stale": true});
        assert!(matches!(
            emitted(c.text(&beacon.to_string())),
            SigEvent::Beacon { machine, stale: true, .. } if machine == "m2"
        ));

        let peer = json!({"t": "peer", "session": sid(5), "from_machine": "m2", "key": key(2), "name": "box",
            "role": "editor", "path_secret": secret(), "stun": ["stun.test:3478"]});
        match emitted(c.text(&peer.to_string())) {
            SigEvent::Offer(o) => {
                assert_eq!(o.session, [5; 16]);
                assert_eq!(o.secret, [7; 32]);
                assert_eq!(o.peer, PeerKey([2; 32]));
                assert_eq!(o.machine, "m2");
                assert_eq!(o.role, Access::Editor);
                assert_eq!(o.stun, ["stun.test:3478"]);
                assert!(o.peer_keys.is_none());
            }
            ev => panic!("{ev:?}"),
        }
        let bad_peer = json!({"t": "peer", "session": "short", "from_machine": "m2", "key": key(2), "name": "box",
            "role": "editor", "path_secret": secret(), "stun": []});
        assert!(matches!(one(c.text(&bad_peer.to_string())), Act::Refuse(s) if s == "short"));

        let target = Identity::generate().unwrap();
        let ready = |reference: serde_json::Value, host_key: String| {
            json!({"t": "peer_ready", "session": sid(6), "ref": reference, "to_machine": "m3",
                "to_key_id": target.id().to_b64(), "name": "server", "role": "owner", "host_key": host_key,
                "path_secret": secret(), "stun": []})
            .to_string()
        };
        match one(c.text(&ready(json!(9), target.public.export()))) {
            Act::Ready(9, Ok(o)) => {
                assert_eq!(o.peer, target.id());
                assert_eq!(o.peer_keys.as_ref(), Some(&target.public));
                assert_eq!(o.role, Access::Owner);
            }
            a => panic!("{a:?}"),
        }
        let other = Identity::generate().unwrap();
        assert!(
            matches!(
                one(c.text(&ready(json!(10), other.public.export()))),
                Act::Ready(10, Err(PeerError::Protocol(_)))
            ),
            "keys that do not hash to the named key id are refused"
        );
        assert!(matches!(
            one(c.text(&ready(serde_json::Value::Null, target.public.export()))),
            Act::Refuse(s) if s == sid(6)
        ));

        let cand = json!({"t": "cand", "session": sid(6), "text": "{\"t\":\"cand\"}"});
        assert!(
            matches!(one(c.text(&cand.to_string())), Act::Cand { session, .. } if session == sid(6))
        );
        let closed = json!({"t": "closed", "session": sid(6), "reason": "expired"});
        assert!(matches!(
            emitted(c.text(&closed.to_string())),
            SigEvent::Closed { session, reason } if session == sid(6) && reason == "expired"
        ));

        let errors = [
            ("unknown", "error"),
            ("offline", "offline"),
            ("busy", "error"),
            ("rate", "error"),
            ("internal", "offline"),
        ];
        for (code, want) in errors {
            let e =
                json!({"t": "error", "code": code, "message": "m", "ref": 4, "to_key_id": key(2)});
            match one(c.text(&e.to_string())) {
                Act::Ready(4, Err(err)) => assert_eq!(err.code(), want, "{code}"),
                a => panic!("{a:?}"),
            }
        }
        let gone = json!({"t": "error", "code": "no_session", "message": "no such session", "session": sid(6)});
        assert!(matches!(
            emitted(c.text(&gone.to_string())),
            SigEvent::Closed { .. }
        ));
        let beacon_err = json!({"t": "error", "code": "invalid", "message": "malformed beacon"});
        assert!(c.text(&beacon_err.to_string()).is_empty());

        let rotate = json!({"t": "shared_rotate", "project": "p"});
        assert!(
            matches!(emitted(c.text(&rotate.to_string())), SigEvent::SharedRotate(p) if p == "p")
        );
        assert!(c.text(r#"{"t":"future","x":1}"#).is_empty());
        assert!(c.text("not json").is_empty());
        assert!(
            c.text(&format!(
                r#"{{"t":"cand","session":"s","text":"{}"}}"#,
                "c".repeat(5000)
            ))
            .is_empty()
        );
    }

    #[test]
    fn a_bye_ends_the_connection_and_decides_what_follows() {
        let t0 = Instant::now();
        let mut c = CtlCore::new();
        c.connected(t0);
        assert!(matches!(
            one(c.text(r#"{"t":"bye","reason":"replaced"}"#)),
            Act::Hangup
        ));
        let (acts, after) = c.closed();
        assert!(matches!(emitted(acts), SigEvent::Online(false)));
        assert!(matches!(after, After::Stop(why) if why.contains("took over")));

        for reason in ["revoked", "plan", "deleted"] {
            c.connected(t0);
            c.text(&json!({"t": "bye", "reason": reason}).to_string());
            assert!(matches!(c.closed().1, After::Stop(_)), "{reason}");
        }
        for reason in ["idle", "shutdown"] {
            c.connected(t0);
            c.text(&json!({"t": "bye", "reason": reason}).to_string());
            assert_eq!(c.closed().1, After::Retry(CTL_MIN), "{reason}");
        }
    }

    #[test]
    fn a_ping_goes_out_after_fifteen_seconds_without_a_frame() {
        let t0 = Instant::now();
        let mut c = CtlCore::new();
        assert!(
            c.tick(t0 + PING_EVERY * 4).is_empty(),
            "offline nodes do not ping"
        );
        c.connected(t0);
        assert!(c.tick(t0 + Duration::from_secs(14)).is_empty());
        assert!(matches!(one(c.tick(t0 + PING_EVERY)), Act::Send(Out::Ping)));
        c.sent(t0 + PING_EVERY);
        // a beacon or any other frame counts as traffic too
        c.sent(t0 + Duration::from_secs(20));
        assert!(c.tick(t0 + Duration::from_secs(34)).is_empty());
        assert!(matches!(
            one(c.tick(t0 + Duration::from_secs(35))),
            Act::Send(Out::Ping)
        ));
        // the server's idle cut is 45 s, so the ping cadence always leaves room for two misses
        assert!(PING_EVERY * 3 <= Duration::from_secs(45));
        c.closed();
        assert!(c.tick(t0 + Duration::from_secs(90)).is_empty());
    }

    #[test]
    fn another_instance_is_retried_soon_and_failures_back_off() {
        let mut c = CtlCore::new();
        assert_eq!(c.failed(Some(421)), After::Retry(shard_backoff(0)));
        assert_eq!(c.failed(Some(421)), After::Retry(shard_backoff(1)));
        assert_eq!(c.failed(Some(421)), After::Retry(shard_backoff(2)));
        let waits: Vec<After> = (0..6).map(|_| c.failed(None)).collect();
        let secs = [1, 2, 4, 8, 15, 15];
        for (w, s) in waits.iter().zip(secs) {
            assert_eq!(*w, After::Retry(Duration::from_secs(s)));
        }
        assert_eq!(c.failed(Some(500)), After::Retry(CTL_MAX));
        c.connected(Instant::now());
        assert_eq!(
            c.failed(Some(421)),
            After::Retry(shard_backoff(0)),
            "a connection resets the shard tries"
        );
        let (_, after) = c.closed();
        assert_eq!(after, After::Retry(CTL_MIN), "and the backoff");
        for s in [401, 402, 403, 404, 409, 426] {
            assert!(matches!(c.failed(Some(s)), After::Stop(_)), "{s}");
        }
        assert_eq!(c.failed(None), After::Retry(Duration::from_secs(2)));
    }

    #[test]
    fn session_ids_are_the_servers_url_safe_base64() {
        assert_eq!(session_id(&sid(3)), Some([3; 16]));
        assert_eq!(session_id(&URL_SAFE_NO_PAD.encode([1u8; 15])), None);
        assert_eq!(session_id("!!"), None);
    }

    async fn socket_pair(
        silent: Duration,
    ) -> (CtlPorts, Heard, WebSocketStream<tokio::io::DuplexStream>) {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (near, far) = tokio::io::duplex(4096);
        let near = WebSocketStream::from_raw_socket(near, Role::Client, None).await;
        let far = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
        let heard = Heard::default();
        let ports = ctl_ports(near, heard.clone(), silent / 4, silent);
        (ports, heard, far)
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn a_control_socket_that_answers_nothing_is_given_up() {
        run(async {
            let (mut ports, _heard, far) = socket_pair(Duration::from_millis(400)).await;
            let closed = timeout(Duration::from_secs(5), ports.text_rx.recv()).await;
            assert_eq!(closed.expect("the silent socket is dropped"), None);
            drop(far);
        });
    }

    #[test]
    fn a_control_socket_that_only_pongs_stays_up() {
        run(async {
            let (mut ports, heard, mut far) = socket_pair(Duration::from_millis(400)).await;
            let start = *lock(&heard);
            // reading is what makes the far end answer pings
            let server = tokio::spawn(async move { while far.next().await.is_some() {} });
            let open = timeout(Duration::from_millis(1200), ports.text_rx.recv()).await;
            assert!(open.is_err(), "pongs keep the socket alive");
            assert!(*lock(&heard) > start);
            server.abort();
        });
    }

    #[test]
    fn letting_go_of_a_control_socket_sends_what_was_queued_and_closes_it() {
        run(async {
            let (ports, _heard, mut far) = socket_pair(Duration::from_secs(60)).await;
            ports.text_tx.send("last".into()).unwrap();
            drop(ports);
            let mut next = async || timeout(Duration::from_secs(5), far.next()).await.unwrap();
            assert!(matches!(next().await, Some(Ok(Message::Text(t))) if t.as_str() == "last"));
            assert!(matches!(next().await, Some(Ok(Message::Close(_)))));
        });
    }

    #[test]
    fn a_pong_counts_from_when_its_ping_was_sent() {
        let sent = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
        assert_eq!(pong_time(&ping_stamp(sent)), Some(sent));
        assert_eq!(pong_time(b""), None);
    }
}
