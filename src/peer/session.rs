// one end-to-end peer session: a noise v3 handshake over the stream a signaller provides, then framed `Msg` traffic
// in which only `Msg::Peer` carries the peer protocol, after an optional code compare and the hello exchange

use super::{CallerInfo, Handler, PeerError, PeerVerify, Timeouts, Tx, Verifier};
use crate::crypto::{
    approvals::{Approvals, Standing},
    noise::{self, Established, Gate, HsError, Opener, Reject, Sealer},
    trust::{Identity, PeerKey, PublicKeys},
};
use crate::net::conn::CloseReason;
use crate::proto::{
    Bye, CHUNK_MAX, INFLIGHT_MAX, Msg, Name, PROTO, ReqId,
    frame::{Decoder, Encoder, Frame, NOISE_MAX},
    hs::{Ceiling, HsHello, HsMode, PairStep, Role},
    peer::{Caps, PEER_PROTO, PeerMsg, PeerOp},
};
use crate::sys::ipc::PairStream;
use crossbeam_channel::{
    Receiver, RecvTimeoutError, Select, Sender, after, bounded, never, select,
};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CTL_CAP: usize = 1_024;
const BULK_CAP: usize = 256;
const INBOX_CAP: usize = 1_024;
const BATCH_BYTES: usize = 256 << 10;
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
// requests of one session a target runs at once; the rest queue behind them
const WORKERS: usize = 4;
// a worker past the first that waited this long for a request leaves
const WORKER_IDLE: Duration = Duration::from_secs(30);
// how long a target waits for a caller to decline a code compare before it asks its own user
pub(crate) const PROMPT_GRACE: Duration = Duration::from_secs(2);
pub const MSG_ENDED: &str = "the other machine ended the handshake: it refused this machine, or it runs an older proj (then run `proj update` there)";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) enum Out {
    Msg(Msg),
    Chunk {
        id: ReqId,
        off: u64,
        last: bool,
        data: Vec<u8>,
    },
}

pub(crate) enum Inbound {
    Msg(Msg),
    Chunk {
        id: ReqId,
        off: u64,
        last: bool,
        data: Vec<u8>,
    },
    Closed(CloseReason),
}

struct Flags {
    closed: AtomicBool,
    reason: Mutex<Option<CloseReason>>,
    ctl: Sender<Out>,
    stop: Sender<()>,
}

impl Flags {
    fn close(&self, why: CloseReason, say_bye: bool) {
        let first = !self.closed.swap(true, Ordering::AcqRel);
        let why = lock(&self.reason).get_or_insert(why).clone();
        if first && say_bye {
            let bye = match why {
                CloseReason::Local => Some(Bye::Shutdown),
                CloseReason::Revoked => Some(Bye::Revoked),
                CloseReason::Protocol(_) => Some(Bye::Limit),
                CloseReason::Eof | CloseReason::Io(_) => None,
            };
            if let Some(b) = bye {
                let _ = self.ctl.try_send(Out::Msg(Msg::Bye(b)));
            }
        }
        let _ = self.stop.try_send(());
    }
}

// the sending side and identity of a running session; dropping the last handle ends it
pub(crate) struct Conn {
    flags: Arc<Flags>,
    bulk: Sender<Out>,
    peer: PeerKey,
    peer_keys: PublicKeys,
    hello: HsHello,
    // resume proved both of the peer's static keys; pairing proved only its x25519 key
    mode: HsMode,
    sas: [u8; 8],
    inflight: AtomicUsize,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Conn {
    pub(crate) fn peer(&self) -> PeerKey {
        self.peer
    }

    pub(crate) fn peer_keys(&self) -> &PublicKeys {
        &self.peer_keys
    }

    pub(crate) fn hello(&self) -> &HsHello {
        &self.hello
    }

    pub(crate) fn mode(&self) -> HsMode {
        self.mode
    }

    pub(crate) fn sas(&self) -> String {
        crate::tui::view::sas_text(&self.sas)
    }

    // control priority: replies, credits, hellos and code steps overtake output and bodies
    pub(crate) fn send(&self, m: Msg) -> bool {
        !self.is_closed() && self.flags.ctl.send(Out::Msg(m)).is_ok()
    }

    pub(crate) fn send_bulk(&self, m: Msg) -> bool {
        !self.is_closed() && self.bulk.send(Out::Msg(m)).is_ok()
    }

    pub(crate) fn chunk(&self, id: ReqId, off: u64, data: Vec<u8>, last: bool) -> bool {
        !self.is_closed()
            && data.len() <= CHUNK_MAX
            && self
                .bulk
                .send(Out::Chunk {
                    id,
                    off,
                    last,
                    data,
                })
                .is_ok()
    }

    pub(crate) fn close(&self, why: CloseReason) {
        self.flags.close(why, true);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.flags.closed.load(Ordering::Acquire)
    }

    // waits for the reader and writer threads once the session is closed
    pub(crate) fn join(&self) {
        let hs: Vec<JoinHandle<()>> = lock(&self.threads).drain(..).collect();
        for h in hs {
            let _ = h.join();
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.flags.close(CloseReason::Local, true);
    }
}

pub(crate) struct Session {
    pub conn: Arc<Conn>,
    pub inbox: Receiver<Inbound>,
}

// macos refuses socket options on a unix socket whose peer closed (EINVAL); the pending io then completes at once
fn timeout_ok(r: io::Result<()>, d: Option<Duration>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput && d.is_some_and(|d| !d.is_zero()) => {
            Ok(())
        }
        r => r,
    }
}

// bounds the whole handshake, so a peer trickling bytes cannot hold it open
struct Timed<'a> {
    s: &'a PairStream,
    until: Instant,
}

impl Timed<'_> {
    fn left(&self) -> io::Result<Duration> {
        let d = self.until.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "handshake deadline exceeded",
            ))
        } else {
            Ok(d)
        }
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let d = Some(self.left()?);
        timeout_ok(self.s.set_read_timeout(d), d)?;
        (&*self.s).read(b)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let d = Some(self.left()?);
        timeout_ok(self.s.set_write_timeout(d), d)?;
        (&*self.s).write(b)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.s).flush()
    }
}

fn hs_err(e: HsError) -> PeerError {
    match e {
        HsError::PinMismatch | HsError::Rejected(Reject::KeyMismatch) => PeerError::KeyMismatch,
        HsError::Rejected(Reject::Denied) => {
            PeerError::Denied("the other machine denied this machine's key".into())
        }
        HsError::Rejected(Reject::UnknownPeer) => {
            PeerError::Denied("the other machine does not admit this machine".into())
        }
        HsError::Rejected(Reject::Outdated) => PeerError::Protocol(
            "the other machine runs a newer proj; run `proj update` here".into(),
        ),
        HsError::Rejected(r) => PeerError::Denied(format!("the handshake was refused ({r:?})")),
        HsError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            PeerError::Denied(MSG_ENDED.into())
        }
        HsError::Io(e) => PeerError::Offline(format!("the handshake failed: {e}")),
        HsError::Crypto => PeerError::Protocol("handshake authentication failed".into()),
        HsError::Malformed(m) => PeerError::Protocol(format!("handshake: {m}")),
    }
}

// the target admits only the key the signaller announced, as a peer, and never a denied one
pub(crate) struct PeerGate<'a> {
    pub expect: PeerKey,
    pub approvals: &'a Approvals,
}

impl Gate for PeerGate<'_> {
    fn mode(&mut self, _: HsMode) -> Result<(), Reject> {
        Ok(())
    }

    fn peer(&mut self, _: HsMode, key: &PeerKey, hello: &HsHello) -> Result<(), Reject> {
        if hello.role != Role::Peer || *key != self.expect {
            return Err(Reject::UnknownPeer);
        }
        match self.approvals.standing(key) {
            Standing::Denied(_) => Err(Reject::Denied),
            Standing::Approved(_) | Standing::Unknown => Ok(()),
        }
    }
}

// the caller side: ikpsk2 against a pinned key, or xxpsk3 with `verify` set when nothing is pinned; `answers`
// is the role the target's hello carries, which is a lan host's own when its listener takes the session
pub(crate) fn dial(
    s: PairStream,
    id: &Identity,
    pin: Option<&PublicKeys>,
    name: &Name,
    answers: Role,
    t: &Timeouts,
) -> Result<Session, PeerError> {
    let me = HsHello {
        proto: PROTO,
        role: Role::Peer,
        name: name.clone(),
        verify: pin.is_none(),
    };
    let (est, hello) = {
        let mut io = Timed {
            s: &s,
            until: Instant::now() + t.handshake,
        };
        noise::initiate(&mut io, id, pin, &me).map_err(hs_err)?
    };
    if hello.role != answers {
        return Err(PeerError::Protocol(
            "the other machine did not answer as a proj peer".into(),
        ));
    }
    start(s, est, hello, t).map_err(|e| PeerError::Offline(e.to_string()))
}

pub(crate) fn accept(
    s: PairStream,
    id: &Identity,
    name: &Name,
    gate: &mut dyn Gate,
    t: &Timeouts,
) -> Result<Session, PeerError> {
    let me = HsHello {
        proto: PROTO,
        role: Role::Peer,
        name: name.clone(),
        verify: false,
    };
    let (est, hello) = {
        let mut io = Timed {
            s: &s,
            until: Instant::now() + t.handshake,
        };
        noise::respond(&mut io, id, &me, gate).map_err(hs_err)?
    };
    start(s, est, hello, t).map_err(|e| PeerError::Offline(e.to_string()))
}

pub(crate) fn start(
    sock: PairStream,
    est: Established,
    hello: HsHello,
    t: &Timeouts,
) -> io::Result<Session> {
    let sas = est.sas();
    let mode = est.mode;
    let peer = est.remote;
    let peer_keys = est.remote_keys.clone();
    let (sealer, opener) = est.split();
    let (ctl_tx, ctl_rx) = bounded(CTL_CAP);
    let (bulk_tx, bulk_rx) = bounded(BULK_CAP);
    let (stop_tx, stop_rx) = bounded(1);
    let (in_tx, in_rx) = bounded(INBOX_CAP);
    let flags = Arc::new(Flags {
        closed: AtomicBool::new(false),
        reason: Mutex::new(None),
        ctl: ctl_tx,
        stop: stop_tx,
    });
    let idle = Some(t.idle);
    timeout_ok(sock.set_read_timeout(idle), idle)?;
    let wt = Some(WRITE_TIMEOUT);
    timeout_ok(sock.set_write_timeout(wt), wt)?;
    let w = Writer {
        sock: sock.try_clone()?,
        sealer,
        enc: Encoder::default(),
        ctl: ctl_rx,
        bulk: bulk_rx,
        stop: stop_rx,
        flags: flags.clone(),
        ping: t.ping,
    };
    let wh = thread::Builder::new()
        .name("proj-peer-wr".into())
        .spawn(move || w.run())?;
    let r = Reader {
        sock,
        opener,
        inbox: in_tx,
        flags: flags.clone(),
    };
    let rh = match thread::Builder::new()
        .name("proj-peer-rd".into())
        .spawn(move || r.run())
    {
        Ok(h) => h,
        Err(e) => {
            flags.close(CloseReason::Local, false);
            let _ = wh.join();
            return Err(e);
        }
    };
    Ok(Session {
        conn: Arc::new(Conn {
            flags,
            bulk: bulk_tx,
            peer,
            peer_keys,
            hello,
            mode,
            sas,
            inflight: AtomicUsize::new(0),
            threads: Mutex::new(vec![wh, rh]),
        }),
        inbox: in_rx,
    })
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

struct Writer {
    sock: PairStream,
    sealer: Sealer,
    enc: Encoder,
    ctl: Receiver<Out>,
    bulk: Receiver<Out>,
    stop: Receiver<()>,
    flags: Arc<Flags>,
    ping: Duration,
}

fn put(
    enc: &mut Encoder,
    sealer: &mut Sealer,
    out: &mut Vec<u8>,
    o: Out,
) -> Result<(), &'static str> {
    let mut bad = false;
    let mut emit = |seg: &[u8]| {
        if !bad && sealer.seal(seg, out).is_err() {
            bad = true;
        }
    };
    let r = match o {
        Out::Msg(m) => enc.msg(&m, &mut emit),
        Out::Chunk {
            id,
            off,
            last,
            data,
        } => enc.chunk(id, off, last, &data, &mut emit),
    };
    if r.is_err() {
        return Err("frame encode failed");
    }
    if bad { Err("seal failed") } else { Ok(()) }
}

// the frame segments of one item appended to `plain`, each span recorded for one batch seal
fn stage(
    enc: &mut Encoder,
    plain: &mut Vec<u8>,
    spans: &mut Vec<(usize, usize)>,
    o: Out,
) -> Result<(), &'static str> {
    match o {
        Out::Msg(m) => {
            let mut emit = |seg: &[u8]| {
                spans.push((plain.len(), seg.len()));
                plain.extend_from_slice(seg);
            };
            enc.msg(&m, &mut emit).map_err(|_| "frame encode failed")
        }
        Out::Chunk {
            id,
            off,
            last,
            data,
        } => {
            let at = plain.len();
            enc.chunk_to(id, off, last, &data, plain)
                .map_err(|_| "frame encode failed")?;
            spans.push((at, plain.len() - at));
            Ok(())
        }
    }
}

impl Writer {
    fn run(self) {
        let Writer {
            sock,
            mut sealer,
            mut enc,
            ctl,
            bulk,
            stop,
            flags,
            ping,
        } = self;
        let mut out = Vec::with_capacity(BATCH_BYTES + NOISE_MAX);
        let mut plain = Vec::with_capacity(BATCH_BYTES + NOISE_MAX);
        let mut spans = Vec::new();
        let why = loop {
            let woke = {
                let mut sel = Select::new();
                sel.recv(&stop);
                sel.recv(&ctl);
                sel.recv(&bulk);
                sel.ready_timeout(ping).is_ok()
            };
            let stopping = stop.try_recv().is_ok() || flags.closed.load(Ordering::Acquire);
            out.clear();
            plain.clear();
            spans.clear();
            let mut res = Ok(());
            if !woke {
                res = stage(
                    &mut enc,
                    &mut plain,
                    &mut spans,
                    Out::Msg(Msg::Ping { t_ns: now_ns() }),
                );
            }
            while res.is_ok() && plain.len() < BATCH_BYTES {
                if let Ok(o) = ctl.try_recv() {
                    res = stage(&mut enc, &mut plain, &mut spans, o);
                    continue;
                }
                if stopping {
                    break;
                }
                match bulk.try_recv() {
                    Ok(o) => res = stage(&mut enc, &mut plain, &mut spans, o),
                    Err(_) => break,
                }
            }
            // one seal for the batch, under consecutive nonces, on all cores when it is large
            if res.is_ok() && sealer.seal_many(&plain, &spans, &mut out).is_err() {
                res = Err("seal failed");
            }
            if res.is_ok() && !stopping && sealer.rekey_due() {
                res = put(&mut enc, &mut sealer, &mut out, Out::Msg(Msg::Rekey));
                if res.is_ok() {
                    sealer.rekey();
                }
            }
            if let Err(e) = res {
                break Some(CloseReason::Protocol(e));
            }
            if !out.is_empty()
                && let Err(e) = (&sock).write_all(&out)
            {
                break Some(CloseReason::Io(e.kind()));
            }
            if stopping {
                break None;
            }
        };
        if let Some(w) = why {
            lock(&flags.reason).get_or_insert(w);
        }
        flags.closed.store(true, Ordering::Release);
        let _ = sock.shutdown(Shutdown::Both);
    }
}

struct Reader {
    sock: PairStream,
    opener: Opener,
    inbox: Sender<Inbound>,
    flags: Arc<Flags>,
}

// an xx responder judges the initiator only on message 3, so its refusal comes as a reject frame where the first
// segment would be; it is plaintext and anyone on the path could forge one, so it only ever ends the session
fn refusal(sock: &PairStream) -> CloseReason {
    let mut code = [0u8; 1];
    match (&*sock).read_exact(&mut code) {
        Ok(()) if code[0] == Reject::Denied as u8 || code[0] == Reject::UnknownPeer as u8 => {
            CloseReason::Revoked
        }
        Ok(()) => CloseReason::Protocol("the other machine refused the session"),
        Err(e) => io_reason(&e),
    }
}

fn io_reason(e: &io::Error) -> CloseReason {
    match e.kind() {
        io::ErrorKind::UnexpectedEof => CloseReason::Eof,
        k => CloseReason::Io(k),
    }
}

impl Reader {
    fn run(self) {
        let Reader {
            sock,
            mut opener,
            inbox,
            flags,
        } = self;
        let mut len = [0u8; 2];
        let mut ct = vec![0u8; NOISE_MAX];
        let mut pt = vec![0u8; NOISE_MAX];
        let mut dec = Decoder::default();
        let mut first = true;
        let why = loop {
            if let Err(e) = (&sock).read_exact(&mut len) {
                break io_reason(&e);
            }
            let n = u16::from_be_bytes(len) as usize;
            if n == 0 {
                break if first {
                    refusal(&sock)
                } else {
                    CloseReason::Protocol("empty segment")
                };
            }
            first = false;
            if let Err(e) = (&sock).read_exact(&mut ct[..n]) {
                break io_reason(&e);
            }
            let Ok(m) = opener.open(&ct[..n], &mut pt) else {
                break CloseReason::Protocol("segment failed authentication");
            };
            if flags.closed.load(Ordering::Acquire) {
                break CloseReason::Local;
            }
            let item = match dec.push(&pt[..m]) {
                Err(_) => break CloseReason::Protocol("bad frame"),
                Ok(None) => continue,
                Ok(Some(Frame::Chunk {
                    id,
                    off,
                    last,
                    data,
                })) => {
                    if data.len() > CHUNK_MAX {
                        break CloseReason::Protocol("chunk too large");
                    }
                    Inbound::Chunk {
                        id,
                        off,
                        last,
                        data: data.to_vec(),
                    }
                }
                Ok(Some(Frame::Msg(msg))) => match msg {
                    Msg::Ping { t_ns } => {
                        let _ = flags.ctl.try_send(Out::Msg(Msg::Pong {
                            t_ns,
                            host_ns: now_ns(),
                        }));
                        continue;
                    }
                    Msg::Pong { .. } => continue,
                    Msg::Rekey => {
                        opener.rekey();
                        continue;
                    }
                    Msg::Bye(b) => {
                        break if b == Bye::Revoked {
                            CloseReason::Revoked
                        } else {
                            CloseReason::Eof
                        };
                    }
                    m => Inbound::Msg(m),
                },
            };
            if inbox.send(item).is_err() {
                break CloseReason::Local;
            }
        };
        let protocol = matches!(why, CloseReason::Protocol(_));
        flags.close(why.clone(), protocol);
        let why = lock(&flags.reason).clone().unwrap_or(why);
        let _ = inbox.send(Inbound::Closed(why));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerHello {
    pub caps: Caps,
    pub os: Name,
    pub arch: Name,
    pub instance: [u8; 16],
}

pub(crate) fn this_os() -> Name {
    Name::new(std::env::consts::OS).unwrap_or_else(|_| Name::new("unknown").expect("valid name"))
}

// this process among every run of proj on any machine: its pid, start and the clock, hashed
pub(crate) fn this_instance() -> [u8; 16] {
    static ID: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
    *ID.get_or_init(|| {
        let pid = std::process::id();
        let mut h = blake3::Hasher::new();
        h.update(&pid.to_le_bytes());
        h.update(&crate::sys::proc::start_time(pid).unwrap_or(0).to_le_bytes());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        h.update(&now.to_le_bytes());
        let mut id = [0u8; 16];
        id.copy_from_slice(&h.finalize().as_bytes()[..16]);
        id
    })
}

pub(crate) fn this_arch() -> Name {
    Name::new(std::env::consts::ARCH).unwrap_or_else(|_| Name::new("unknown").expect("valid name"))
}

fn check_hello(m: PeerMsg) -> Result<PeerHello, PeerError> {
    match m {
        PeerMsg::Hello {
            peer_proto,
            caps,
            os,
            arch,
            instance,
        } => {
            if peer_proto != PEER_PROTO {
                return Err(PeerError::Protocol(format!(
                    "the other machine speaks peer protocol {peer_proto}, this one {PEER_PROTO}; update proj on both"
                )));
            }
            Ok(PeerHello {
                caps,
                os,
                arch,
                instance,
            })
        }
        _ => Err(PeerError::Protocol(
            "a peer message arrived before the hello".into(),
        )),
    }
}

fn violation(conn: &Conn, e: PeerError) -> PeerError {
    if let PeerError::Protocol(_) = &e {
        conn.close(CloseReason::Protocol("peer protocol violation"));
    }
    e
}

fn closed_err(r: &CloseReason) -> PeerError {
    match r {
        CloseReason::Revoked => PeerError::Denied("the other machine refused this machine".into()),
        CloseReason::Protocol(w) => PeerError::Protocol((*w).into()),
        CloseReason::Eof | CloseReason::Io(_) | CloseReason::Local => {
            PeerError::Offline("the session closed".into())
        }
    }
}

pub(crate) fn send_hello(conn: &Conn, caps: Caps) -> bool {
    conn.send(Msg::Peer(PeerMsg::Hello {
        peer_proto: PEER_PROTO,
        caps,
        os: this_os(),
        arch: this_arch(),
        instance: this_instance(),
    }))
}

// the first message must be the hello of the same peer protocol; anything else ends the session
pub(crate) fn recv_hello(sess: &Session, wait: Duration) -> Result<PeerHello, PeerError> {
    match sess.inbox.recv_timeout(wait) {
        Ok(Inbound::Msg(Msg::Peer(m))) => check_hello(m).map_err(|e| violation(&sess.conn, e)),
        Ok(Inbound::Closed(r)) => Err(closed_err(&r)),
        Ok(_) => Err(violation(
            &sess.conn,
            PeerError::Protocol("a message arrived before the hello".into()),
        )),
        Err(_) => {
            sess.conn.close(CloseReason::Protocol("no hello"));
            Err(PeerError::Timeout)
        }
    }
}

pub(crate) enum Opening {
    // the target asks for the code compare first
    Verify,
    Hello(PeerHello),
}

// what the caller hears first after the handshake: a code compare request or the target's hello
pub(crate) fn opening(sess: &Session, wait: Duration) -> Result<Opening, PeerError> {
    match sess.inbox.recv_timeout(wait) {
        Ok(Inbound::Msg(Msg::Pair(PairStep::Verify))) => Ok(Opening::Verify),
        Ok(Inbound::Msg(Msg::Pair(PairStep::Rejected))) => Err(PeerError::Denied(
            "the other machine refused this machine".into(),
        )),
        Ok(Inbound::Msg(Msg::Peer(m))) => check_hello(m)
            .map(Opening::Hello)
            .map_err(|e| violation(&sess.conn, e)),
        Ok(Inbound::Closed(r)) => Err(closed_err(&r)),
        Ok(_) => Err(violation(
            &sess.conn,
            PeerError::Protocol("an unexpected message after the handshake".into()),
        )),
        Err(_) => {
            sess.conn
                .close(CloseReason::Protocol("no answer after the handshake"));
            Err(PeerError::Timeout)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Side {
    Caller,
    Target,
}

// why a code compare ended without both users agreeing; `declined` when a user said no or let it lapse, rather
// than the session failing under it
pub(crate) struct NotConfirmed {
    pub err: PeerError,
    pub declined: bool,
}

fn declined(err: PeerError) -> NotConfirmed {
    NotConfirmed {
        err,
        declined: true,
    }
}

fn failed(err: PeerError) -> NotConfirmed {
    NotConfirmed {
        err,
        declined: false,
    }
}

fn not_confirmed_there() -> NotConfirmed {
    declined(PeerError::Denied(
        "the other machine's user did not confirm the code".into(),
    ))
}

// the other machine may have refused and closed while this user was still deciding; its answer is in the inbox
fn said_before_closing(sess: &Session) -> NotConfirmed {
    while let Ok(m) = sess.inbox.try_recv() {
        match m {
            Inbound::Msg(Msg::Pair(PairStep::Rejected)) => return not_confirmed_there(),
            Inbound::Closed(r) => return failed(closed_err(&r)),
            _ => {}
        }
    }
    failed(PeerError::Offline(
        "the session closed during the code compare".into(),
    ))
}

// both users compare the code; it completes once this user accepted and the other machine said its user did,
// with the ceiling this user granted
pub(crate) fn confirm(
    sess: &Session,
    verifier: &Arc<dyn Verifier>,
    ask: PeerVerify,
    side: Side,
) -> Result<Ceiling, NotConfirmed> {
    let started = Instant::now();
    let wait = ask.timeout;
    let deadline = after(wait);
    let (mine, theirs) = match side {
        Side::Caller => (PairStep::GuestConfirmed, PairStep::HostAccepted),
        Side::Target => (PairStep::HostAccepted, PairStep::GuestConfirmed),
    };
    let mut them_ok = false;
    // a caller that cannot compare codes declines at once, so the target asks its user only after that moment
    if side == Side::Target {
        match sess.inbox.recv_timeout(PROMPT_GRACE.min(wait)) {
            Ok(Inbound::Msg(Msg::Pair(s))) if s == theirs => them_ok = true,
            Ok(Inbound::Msg(Msg::Pair(PairStep::Rejected))) => {
                return Err(declined(PeerError::Denied(
                    "the other machine did not take up the code compare".into(),
                )));
            }
            Ok(Inbound::Closed(r)) => return Err(failed(closed_err(&r))),
            Ok(_) => {
                return Err(failed(violation(
                    &sess.conn,
                    PeerError::Protocol("an unexpected message during the code compare".into()),
                )));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(failed(PeerError::Offline(
                    "the session closed during the code compare".into(),
                )));
            }
        }
    }
    // dropped on every return, which takes the local prompt down if it is still up
    let (_withdraw, cancel) = bounded::<()>(0);
    let ask = PeerVerify {
        timeout: wait.saturating_sub(started.elapsed()),
        cancel,
        ..ask
    };
    let (vtx, vrx) = bounded(1);
    let v = verifier.clone();
    thread::Builder::new()
        .name("proj-peer-sas".into())
        .spawn(move || {
            let _ = vtx.send(v.verify(ask));
        })
        .map_err(|e| failed(PeerError::Offline(e.to_string())))?;
    let refuse = |e: PeerError| {
        let _ = sess.conn.send(Msg::Pair(PairStep::Rejected));
        declined(e)
    };
    let mut granted = None;
    let gone = never();
    while granted.is_none() || !them_ok {
        let verdict = if granted.is_some() { &gone } else { &vrx };
        select! {
            recv(verdict) -> v => match v {
                Ok(Some(c)) => {
                    granted = Some(c);
                    if !sess.conn.send(Msg::Pair(mine)) {
                        return Err(said_before_closing(sess));
                    }
                }
                Ok(None) | Err(_) => {
                    return Err(refuse(PeerError::Denied("the code was not confirmed on this machine".into())));
                }
            },
            recv(sess.inbox) -> m => match m {
                Ok(Inbound::Msg(Msg::Pair(s))) if s == theirs && !them_ok => them_ok = true,
                Ok(Inbound::Msg(Msg::Pair(PairStep::Rejected))) => return Err(not_confirmed_there()),
                Ok(Inbound::Closed(r)) => return Err(failed(closed_err(&r))),
                Err(_) => return Err(failed(PeerError::Offline("the session closed during the code compare".into()))),
                Ok(_) => {
                    return Err(failed(violation(&sess.conn, PeerError::Protocol("an unexpected message during the code compare".into()))));
                }
            },
            recv(deadline) -> _ => return Err(refuse(PeerError::Timeout)),
        }
    }
    granted.ok_or_else(|| {
        declined(PeerError::Denied(
            "the code was not confirmed on this machine".into(),
        ))
    })
}

// the reply side handed to the services: output and events keep their order on the bulk queue, replies overtake them
pub(crate) struct SessionTx {
    conn: Arc<Conn>,
}

impl SessionTx {
    pub(crate) fn new(conn: Arc<Conn>) -> Self {
        Self { conn }
    }
}

impl Tx for SessionTx {
    fn send(&self, msg: PeerMsg) -> bool {
        if msg.validate().is_err() {
            self.conn
                .close(CloseReason::Protocol("an invalid outgoing peer message"));
            return false;
        }
        let resp = matches!(msg, PeerMsg::Resp { .. });
        let bulk = matches!(msg, PeerMsg::Out { .. } | PeerMsg::Event(_));
        let ok = if bulk {
            self.conn.send_bulk(Msg::Peer(msg))
        } else {
            self.conn.send(Msg::Peer(msg))
        };
        if resp {
            let inflight = &self.conn.inflight;
            let mut cur = inflight.load(Ordering::Acquire);
            while let Some(next) = cur.checked_sub(1) {
                match inflight.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => break,
                    Err(seen) => cur = seen,
                }
            }
        }
        ok
    }

    fn chunk(&self, id: ReqId, off: u64, data: Vec<u8>, last: bool) -> bool {
        self.conn.chunk(id, off, data, last)
    }
}

// the target's side of an admitted session after the hellos: requests go to the services, nothing else is allowed in
pub(crate) fn serve(sess: Session, caller: CallerInfo, handler: Arc<dyn Handler>) {
    let Session { conn, inbox } = sess;
    let tx: Arc<dyn Tx> = Arc::new(SessionTx::new(conn.clone()));
    let (req_tx, req_rx) = bounded::<(ReqId, PeerOp)>(INFLIGHT_MAX);
    let (h, c, t) = (handler.clone(), caller.clone(), tx.clone());
    let run = Arc::new(move |(id, op): (ReqId, PeerOp)| {
        if let Some(res) = h.handle(&c, id, op, t.clone()) {
            t.send(PeerMsg::Resp { id, res });
        }
    });
    let pool = Pool::start(req_rx, WORKERS, WORKER_IDLE, run);
    if pool.is_none() {
        conn.close(CloseReason::Local);
    }
    for m in inbox.iter() {
        let why = match m {
            Inbound::Closed(_) => break,
            Inbound::Msg(Msg::Peer(p)) => on_request(&conn, &caller, &handler, &req_tx, p),
            Inbound::Msg(_) => Some("a message outside the peer protocol"),
            Inbound::Chunk { .. } => Some("a body chunk sent to the target"),
        };
        if let Some(w) = why {
            conn.close(CloseReason::Protocol(w));
            break;
        }
        if let Some(p) = &pool {
            p.grow();
        }
    }
    drop(inbox);
    drop(req_tx);
    if let Some(p) = pool {
        p.join();
    }
}

// the request workers of one session: one waits from the start, another joins while every one is busy and
// requests queue, up to `max`; one past the first that waited `idle` for work leaves again
struct Pool<J> {
    rx: Receiver<J>,
    run: Arc<dyn Fn(J) + Send + Sync>,
    max: usize,
    idle: Duration,
    st: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    live: usize,
    waiting: usize,
    threads: Vec<JoinHandle<()>>,
}

impl<J: Send + 'static> Pool<J> {
    // None when not even the first worker could start
    fn start(
        rx: Receiver<J>,
        max: usize,
        idle: Duration,
        run: Arc<dyn Fn(J) + Send + Sync>,
    ) -> Option<Arc<Self>> {
        let p = Arc::new(Self {
            rx,
            run,
            max: max.max(1),
            idle,
            st: Mutex::new(PoolState::default()),
        });
        let started = p.spawn(&mut lock(&p.st));
        started.then_some(p)
    }

    fn spawn(self: &Arc<Self>, st: &mut PoolState) -> bool {
        let me = self.clone();
        let spawned = thread::Builder::new()
            .name("proj-peer-req".into())
            .spawn(move || me.work());
        match spawned {
            Ok(h) => {
                st.live += 1;
                st.waiting += 1;
                st.threads.retain(|t| !t.is_finished());
                st.threads.push(h);
                true
            }
            Err(_) => false,
        }
    }

    // called whenever a request was queued or taken
    fn grow(self: &Arc<Self>) {
        let mut st = lock(&self.st);
        if st.waiting == 0 && st.live < self.max && !self.rx.is_empty() {
            self.spawn(&mut st);
        }
    }

    fn work(self: Arc<Self>) {
        loop {
            match self.rx.recv_timeout(self.idle) {
                Ok(job) => {
                    lock(&self.st).waiting -= 1;
                    self.grow();
                    (self.run)(job);
                    lock(&self.st).waiting += 1;
                }
                Err(e) => {
                    let mut st = lock(&self.st);
                    let gone = e.is_disconnected() && self.rx.is_empty();
                    if gone || (st.live > 1 && self.rx.is_empty()) {
                        st.live -= 1;
                        st.waiting -= 1;
                        return;
                    }
                }
            }
        }
    }

    // returns once the queue's sender is gone and every worker ran what was left
    fn join(&self) {
        loop {
            let threads = std::mem::take(&mut lock(&self.st).threads);
            if threads.is_empty() {
                return;
            }
            for t in threads {
                let _ = t.join();
            }
        }
    }
}

fn on_request(
    conn: &Conn,
    caller: &CallerInfo,
    handler: &Arc<dyn Handler>,
    req_tx: &Sender<(ReqId, PeerOp)>,
    p: PeerMsg,
) -> Option<&'static str> {
    if let Err(e) = p.validate() {
        return Some(e);
    }
    match p {
        PeerMsg::Req { id, op } => {
            if conn.inflight.fetch_add(1, Ordering::AcqRel) >= INFLIGHT_MAX
                || req_tx.try_send((id, op)).is_err()
            {
                return Some("too many requests in flight");
            }
            None
        }
        PeerMsg::Credit { job, bytes } => {
            handler.credit(caller, job, bytes);
            None
        }
        PeerMsg::Hello { .. } => Some("a second hello"),
        PeerMsg::Resp { .. } | PeerMsg::Out { .. } | PeerMsg::Event(_) => {
            Some("a reply sent to the target")
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cloud::relay_host::tests::TmpDir;
    use crate::crypto::approvals::Approvals;
    use crate::proto::{
        Bytes,
        peer::{Beacon, Inv, PeerErr, PeerReply, Stream},
    };
    use crate::sys::ipc::pair;

    pub(crate) fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    pub(crate) fn quick() -> Timeouts {
        Timeouts {
            open: Duration::from_secs(5),
            handshake: Duration::from_secs(5),
            verify: Duration::from_secs(5),
            call: Duration::from_secs(10),
            idle: Duration::from_secs(45),
            ping: Duration::from_secs(15),
        }
    }

    // a caller and a target session over a socket pair, with the target's approvals in `dir`
    pub(crate) fn sessions(
        caller: &Identity,
        target: &Arc<Identity>,
        pin: bool,
        dir: &TmpDir,
    ) -> (Session, Session) {
        let (a, b) = pair().unwrap();
        let approvals = Approvals::load(&dir.0).unwrap();
        let expect = caller.id();
        let t_id = target.clone();
        let h = thread::spawn(move || {
            let mut gate = PeerGate {
                expect,
                approvals: &approvals,
            };
            accept(b, &t_id, &name("target"), &mut gate, &quick())
        });
        let pin = pin.then(|| target.public.clone());
        let c = dial(
            a,
            caller,
            pin.as_ref(),
            &name("caller"),
            Role::Peer,
            &quick(),
        )
        .unwrap();
        let t = h.join().unwrap().unwrap();
        (c, t)
    }

    fn closed_within(inbox: &Receiver<Inbound>, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match inbox.recv_timeout(left) {
                Ok(Inbound::Closed(_)) | Err(_) => return true,
                Ok(_) => {}
            }
        }
        false
    }

    struct Echo;

    fn beacon() -> Beacon {
        Beacon {
            seq: 1,
            cpus: 2,
            load1_milli: 0,
            cpu_free_milli: 2000,
            mem_total: 1 << 30,
            mem_avail: 1 << 29,
            jobs_running: 0,
            jobs_max: 4,
            exec_mode: "off".into(),
            pty: false,
            version: "0.4.0".into(),
        }
    }

    impl Handler for Echo {
        fn handle(
            &self,
            _: &CallerInfo,
            _: ReqId,
            op: PeerOp,
            _: Arc<dyn Tx>,
        ) -> Option<Result<PeerReply, PeerErr>> {
            Some(match op {
                PeerOp::Inventory => Ok(PeerReply::Inventory(Inv {
                    os: this_os(),
                    arch: this_arch(),
                    caps: Caps::default(),
                    beacon: beacon(),
                })),
                _ => Err(PeerErr::Unsupported),
            })
        }
        fn credit(&self, _: &CallerInfo, _: u64, _: u32) {}
        fn detach_caller(&self, _: &CallerInfo) {}
        fn revoke_caller(&self, _: &PeerKey) {}
        fn beacon(&self, _: u64) -> Beacon {
            beacon()
        }
        fn caps(&self) -> Caps {
            Caps::default()
        }
    }

    fn caller_info(key: PeerKey) -> CallerInfo {
        CallerInfo {
            key,
            name: name("caller"),
            access: crate::proto::peer::Access::Editor,
            ceiling: crate::proto::hs::Ceiling::Editor,
            ephemeral: false,
            scoped: false,
            transport: super::super::Transport::Relay,
        }
    }

    // the target serves on a thread after it sent its hello and checked the caller's
    fn serving(t: Session, key: PeerKey) -> thread::JoinHandle<Result<(), PeerError>> {
        thread::spawn(move || {
            assert!(send_hello(&t.conn, Caps::default()));
            recv_hello(&t, Duration::from_secs(5))?;
            let conn = t.conn.clone();
            serve(t, caller_info(key), Arc::new(Echo));
            conn.join();
            Ok(())
        })
    }

    #[test]
    fn a_request_answers_after_the_hellos_and_closing_ends_both_sides() {
        let (ci, ti) = (
            Identity::generate().unwrap(),
            Arc::new(Identity::generate().unwrap()),
        );
        let dir = TmpDir::new();
        let (c, t) = sessions(&ci, &ti, false, &dir);
        assert_eq!(c.conn.peer(), ti.id());
        assert_eq!(t.conn.peer(), ci.id());
        assert_eq!(c.conn.sas(), t.conn.sas());
        assert!(t.conn.hello().verify);
        let srv = serving(t, ci.id());
        assert!(matches!(
            opening(&c, Duration::from_secs(5)).unwrap(),
            Opening::Hello(_)
        ));
        assert!(send_hello(&c.conn, Caps::default()));
        assert!(c.conn.send(Msg::Peer(PeerMsg::Req {
            id: 9,
            op: PeerOp::Inventory,
        })));
        match c.inbox.recv_timeout(Duration::from_secs(5)).unwrap() {
            Inbound::Msg(Msg::Peer(PeerMsg::Resp {
                id: 9,
                res: Ok(PeerReply::Inventory(_)),
            })) => {}
            _ => panic!("expected the inventory"),
        }
        c.conn.close(CloseReason::Local);
        srv.join().unwrap().unwrap();
        assert!(closed_within(&c.inbox, Duration::from_secs(5)));
        c.conn.join();
    }

    #[test]
    fn a_run_of_chunks_sealed_in_batches_arrives_whole_and_in_order() {
        let (ci, ti) = (
            Identity::generate().unwrap(),
            Arc::new(Identity::generate().unwrap()),
        );
        let dir = TmpDir::new();
        let (c, t) = sessions(&ci, &ti, false, &dir);
        let mut seed = 0x9e37_79b9_u32;
        let parts: Vec<Vec<u8>> = (0..200)
            .map(|_| {
                (0..CHUNK_MAX)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        seed as u8
                    })
                    .collect()
            })
            .collect();
        for (i, p) in parts.iter().enumerate() {
            assert!(
                t.conn
                    .chunk(3, (i * CHUNK_MAX) as u64, p.clone(), i + 1 == parts.len())
            );
            if i % 50 == 0 {
                assert!(send_hello(&t.conn, Caps::default()));
            }
        }
        let mut next = 0;
        let mut hellos = 0;
        while next < parts.len() || hellos < 4 {
            match c.inbox.recv_timeout(Duration::from_secs(10)).unwrap() {
                Inbound::Chunk {
                    id: 3,
                    off,
                    last,
                    data,
                } => {
                    assert_eq!(off, (next * CHUNK_MAX) as u64);
                    assert_eq!(last, next + 1 == parts.len());
                    assert!(data == parts[next], "chunk {next} differs");
                    next += 1;
                }
                Inbound::Msg(Msg::Peer(PeerMsg::Hello { .. })) => hellos += 1,
                Inbound::Closed(r) => panic!("closed: {r:?}"),
                _ => panic!("unexpected"),
            }
        }
        c.conn.close(CloseReason::Local);
        assert!(closed_within(&t.inbox, Duration::from_secs(5)));
        c.conn.join();
        t.conn.join();
    }

    // runs the target to its end against a caller that misbehaves through `bad`; true when the target closed
    fn target_closes(bad: impl FnOnce(&Session)) -> bool {
        let (ci, ti) = (
            Identity::generate().unwrap(),
            Arc::new(Identity::generate().unwrap()),
        );
        let dir = TmpDir::new();
        let (c, t) = sessions(&ci, &ti, false, &dir);
        let srv = serving(t, ci.id());
        let _ = opening(&c, Duration::from_secs(5));
        bad(&c);
        let ended = srv.join().unwrap();
        let closed = closed_within(&c.inbox, Duration::from_secs(5));
        c.conn.join();
        closed && (ended.is_err() || c.conn.is_closed())
    }

    #[test]
    fn a_different_peer_protocol_closes_the_session() {
        assert!(target_closes(|c| {
            c.conn.send(Msg::Peer(PeerMsg::Hello {
                peer_proto: PEER_PROTO + 1,
                caps: Caps::default(),
                os: this_os(),
                arch: this_arch(),
                instance: this_instance(),
            }));
        }));
    }

    #[test]
    fn a_request_before_the_hello_closes_the_session() {
        assert!(target_closes(|c| {
            c.conn.send(Msg::Peer(PeerMsg::Req {
                id: 1,
                op: PeerOp::Inventory,
            }));
        }));
    }

    #[test]
    fn an_oversized_message_never_reaches_the_target_and_closes_the_session() {
        assert!(target_closes(|c| {
            send_hello(&c.conn, Caps::default());
            c.conn.send(Msg::Peer(PeerMsg::Req {
                id: 2,
                op: PeerOp::Input {
                    job: 1,
                    data: Bytes(vec![0; crate::proto::peer::INPUT_MAX + 1]),
                    eof: false,
                },
            }));
        }));
    }

    #[test]
    fn replies_and_output_sent_to_the_target_close_the_session() {
        assert!(target_closes(|c| {
            send_hello(&c.conn, Caps::default());
            c.conn.send(Msg::Peer(PeerMsg::Out {
                job: 1,
                stream: Stream::Out,
                off: 0,
                data: Bytes(vec![1]),
            }));
        }));
    }

    #[test]
    fn an_invalid_outgoing_message_is_never_sent() {
        let (ci, ti) = (
            Identity::generate().unwrap(),
            Arc::new(Identity::generate().unwrap()),
        );
        let dir = TmpDir::new();
        let (c, t) = sessions(&ci, &ti, false, &dir);
        let tx = SessionTx::new(t.conn.clone());
        assert!(!tx.send(PeerMsg::Out {
            job: 1,
            stream: Stream::Out,
            off: 0,
            data: Bytes(vec![0; crate::proto::peer::OUT_MAX + 1]),
        }));
        assert!(t.conn.is_closed());
        assert!(closed_within(&c.inbox, Duration::from_secs(5)));
        drop(t);
        c.conn.join();
    }

    #[test]
    fn a_denied_caller_is_refused_in_the_handshake() {
        let (ci, ti) = (
            Identity::generate().unwrap(),
            Arc::new(Identity::generate().unwrap()),
        );
        let dir = TmpDir::new();
        let approvals = Approvals::load(&dir.0).unwrap();
        approvals.deny(&ci.id(), name("caller"), 1).unwrap();
        let (a, b) = pair().unwrap();
        let t_id = ti.clone();
        let expect = ci.id();
        let h = thread::spawn(move || {
            let mut gate = PeerGate {
                expect,
                approvals: &approvals,
            };
            accept(b, &t_id, &name("target"), &mut gate, &quick()).is_ok()
        });
        // xx finishes for the initiator before the responder judges message 3, so the refusal follows the handshake
        let r = dial(a, &ci, None, &name("caller"), Role::Peer, &quick())
            .and_then(|c| opening(&c, Duration::from_secs(5)).map(|_| ()));
        assert!(!h.join().unwrap());
        assert!(matches!(r, Err(PeerError::Denied(_))), "{:?}", r.err());
    }

    #[test]
    fn a_denied_caller_with_a_pin_is_refused_at_message_one() {
        let (ci, ti) = (
            Identity::generate().unwrap(),
            Arc::new(Identity::generate().unwrap()),
        );
        let dir = TmpDir::new();
        let approvals = Approvals::load(&dir.0).unwrap();
        approvals.deny(&ci.id(), name("caller"), 1).unwrap();
        let (a, b) = pair().unwrap();
        let t_id = ti.clone();
        let expect = ci.id();
        let h = thread::spawn(move || {
            let mut gate = PeerGate {
                expect,
                approvals: &approvals,
            };
            accept(b, &t_id, &name("target"), &mut gate, &quick()).is_ok()
        });
        let r = dial(
            a,
            &ci,
            Some(&ti.public),
            &name("caller"),
            Role::Peer,
            &quick(),
        );
        assert!(!h.join().unwrap());
        assert!(matches!(r, Err(PeerError::Denied(_))), "{:?}", r.err());
    }

    #[test]
    fn a_pinned_key_that_does_not_answer_is_a_mismatch() {
        let (ci, ti, other) = (
            Identity::generate().unwrap(),
            Identity::generate().unwrap(),
            Identity::generate().unwrap(),
        );
        let dir = TmpDir::new();
        let approvals = Approvals::load(&dir.0).unwrap();
        let (a, b) = pair().unwrap();
        let expect = ci.id();
        let h = thread::spawn(move || {
            let mut gate = PeerGate {
                expect,
                approvals: &approvals,
            };
            accept(b, &ti, &name("target"), &mut gate, &quick()).is_ok()
        });
        let r = dial(
            a,
            &ci,
            Some(&other.public),
            &name("caller"),
            Role::Peer,
            &quick(),
        );
        assert!(!h.join().unwrap());
        assert!(matches!(r, Err(PeerError::KeyMismatch)), "{:?}", r.err());
    }

    // jobs that block until released, counting how many run at once
    struct Gated {
        open: Receiver<()>,
        now: AtomicUsize,
        most: AtomicUsize,
        done: Mutex<Vec<u32>>,
    }

    fn gated_pool(idle: Duration) -> (Sender<u32>, Arc<Pool<u32>>, Arc<Gated>, Sender<()>) {
        let (tx, rx) = bounded::<u32>(64);
        let (open_tx, open) = bounded::<()>(0);
        let g = Arc::new(Gated {
            open,
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            done: Mutex::new(Vec::new()),
        });
        let gg = g.clone();
        let run = Arc::new(move |j: u32| {
            let n = gg.now.fetch_add(1, Ordering::SeqCst) + 1;
            gg.most.fetch_max(n, Ordering::SeqCst);
            let _ = gg.open.recv();
            gg.now.fetch_sub(1, Ordering::SeqCst);
            lock(&gg.done).push(j);
        });
        let p = Pool::start(rx, WORKERS, idle, run).unwrap();
        (tx, p, g, open_tx)
    }

    fn eventually(what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < until, "{what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn request_workers_start_as_one_and_grow_only_while_all_are_busy_and_requests_wait() {
        let (tx, p, g, open) = gated_pool(Duration::from_secs(30));
        assert_eq!(lock(&p.st).live, 1);
        tx.send(1).unwrap();
        p.grow();
        eventually("the first request runs", || {
            g.now.load(Ordering::SeqCst) == 1
        });
        assert_eq!(lock(&p.st).live, 1, "an idle worker was there for it");
        // a second request does not wait behind the first: a worker joins for it
        tx.send(2).unwrap();
        p.grow();
        eventually("the second request runs", || {
            g.now.load(Ordering::SeqCst) == 2
        });
        for j in 3..8 {
            tx.send(j).unwrap();
            p.grow();
        }
        eventually("four run at once", || {
            g.now.load(Ordering::SeqCst) == WORKERS
        });
        thread::sleep(Duration::from_millis(30));
        assert_eq!(g.most.load(Ordering::SeqCst), WORKERS);
        assert_eq!(lock(&p.st).live, WORKERS);
        assert_eq!(p.rx.len(), 3, "the rest queue behind them");
        for _ in 0..7 {
            open.send(()).unwrap();
        }
        eventually("every request ran", || lock(&g.done).len() == 7);
        drop(tx);
        p.join();
        let mut done = lock(&g.done).clone();
        done.sort_unstable();
        assert_eq!(done, (1..8).collect::<Vec<_>>());
        assert_eq!(lock(&p.st).live, 0);
    }

    #[test]
    fn extra_request_workers_leave_once_idle_and_the_first_stays() {
        let (tx, p, g, open) = gated_pool(Duration::from_millis(40));
        for j in 0..WORKERS as u32 {
            tx.send(j).unwrap();
            p.grow();
        }
        eventually("all workers busy", || {
            g.now.load(Ordering::SeqCst) == WORKERS
        });
        for _ in 0..WORKERS {
            open.send(()).unwrap();
        }
        eventually("the extras left", || lock(&p.st).live == 1);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(lock(&p.st).live, 1, "the last worker left too");
        // the one left still takes work, and the pool grows again when it is busy
        tx.send(10).unwrap();
        p.grow();
        tx.send(11).unwrap();
        p.grow();
        eventually("both run", || g.now.load(Ordering::SeqCst) == 2);
        open.send(()).unwrap();
        open.send(()).unwrap();
        drop(tx);
        p.join();
        assert_eq!(lock(&g.done).len(), WORKERS + 2);
    }
}
