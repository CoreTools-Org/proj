// sans-io: the core never touches a clock or a socket; close is symmetric, a CLOSE ends both directions

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const SEG_DATA_MAX: usize = 65536;
pub const SEG_MAX: usize = 9 + SEG_DATA_MAX;
pub const UNACKED_CAP: usize = 16 << 20;
// acks cover only what the app took, so an honest peer stays inside the cap plus one app read; more is a protocol error
pub const RX_WINDOW: u64 = UNACKED_CAP as u64 + SEG_DATA_MAX as u64;
// the bytes a DATA segment carries besides its payload
pub const DATA_HEAD: usize = 9;
pub const ACK_EVERY: u64 = 64 << 10;
pub const ACK_DELAY: Duration = Duration::from_millis(20);
pub const PING_DIRECT: Duration = Duration::from_millis(500);
pub const PING_RELAY: Duration = Duration::from_secs(5);
pub const MISSED_PONGS: u32 = 3;
pub const DOWN_LIMIT: Duration = Duration::from_secs(30);
// direct is preferred while comparable: a margin is a fixed part plus a fraction of the relay's round trip
const WIN_MARGIN: Duration = Duration::from_millis(2);
const WIN_SHARE: u32 = 10;
const STAY_MARGIN: Duration = Duration::from_millis(4);
const STAY_SHARE: u32 = 4;
// between two live carriers, the least time on one before moving again
const MIN_DWELL: Duration = Duration::from_secs(3);
// carriers are compared by their best round trip this recent
const RTT_WINDOW: Duration = Duration::from_secs(6);
// how much of a loaded carrier's extra round trip is put down to its own queue
const QUEUE_ALLOWANCE: Duration = Duration::from_millis(300);
// data moved around a ping from which its round trip counts as loaded
const LOADED_BYTES: u64 = SEG_DATA_MAX as u64;
const PINGS_KEPT: usize = 32;

pub const CLOSE_NORMAL: u8 = 0;
pub const CLOSE_TIMEOUT: u8 = 1;
pub const CLOSE_PROTOCOL: u8 = 2;

const T_DATA: u8 = 1;
const T_ACK: u8 = 2;
const T_SYNC: u8 = 3;
const T_PING: u8 = 4;
const T_PONG: u8 = 5;
const T_CLOSE: u8 = 6;
const T_HELLO: u8 = 7;

const HELLO_TAG: &[u8] = b"proj path v1";

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CarrierId {
    Relay = 0,
    Direct = 1,
}

impl CarrierId {
    pub const ALL: [CarrierId; 2] = [CarrierId::Relay, CarrierId::Direct];

    pub fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PathRole {
    Guest,
    Host,
}

impl PathRole {
    fn byte(self) -> u8 {
        match self {
            PathRole::Guest => 0,
            PathRole::Host => 1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Seg<'a> {
    Data { off: u64, bytes: &'a [u8] },
    Ack(u64),
    Sync(u64),
    Ping(u64),
    Pong(u64),
    Close(u8),
    Hello { session: [u8; 16], mac: [u8; 32] },
}

fn word(t: u8, v: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(9);
    b.push(t);
    b.extend_from_slice(&v.to_be_bytes());
    b
}

impl Seg<'_> {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            Seg::Data { off, bytes } => {
                let mut b = Vec::with_capacity(9 + bytes.len());
                b.push(T_DATA);
                b.extend_from_slice(&off.to_be_bytes());
                b.extend_from_slice(bytes);
                b
            }
            Seg::Ack(v) => word(T_ACK, v),
            Seg::Sync(v) => word(T_SYNC, v),
            Seg::Ping(v) => word(T_PING, v),
            Seg::Pong(v) => word(T_PONG, v),
            Seg::Close(r) => vec![T_CLOSE, r],
            Seg::Hello { session, mac } => {
                let mut b = Vec::with_capacity(49);
                b.push(T_HELLO);
                b.extend_from_slice(&session);
                b.extend_from_slice(&mac);
                b
            }
        }
    }
}

pub fn parse(b: &[u8]) -> Option<Seg<'_>> {
    let (&t, body) = b.split_first()?;
    let num = |body: &[u8]| -> Option<u64> {
        let a: [u8; 8] = body.try_into().ok()?;
        Some(u64::from_be_bytes(a))
    };
    match t {
        T_DATA => {
            if body.len() < 9 || body.len() - 8 > SEG_DATA_MAX {
                return None;
            }
            Some(Seg::Data {
                off: num(&body[..8])?,
                bytes: &body[8..],
            })
        }
        T_ACK => Some(Seg::Ack(num(body)?)),
        T_SYNC => Some(Seg::Sync(num(body)?)),
        T_PING => Some(Seg::Ping(num(body)?)),
        T_PONG => Some(Seg::Pong(num(body)?)),
        T_CLOSE => match body {
            [r] => Some(Seg::Close(*r)),
            _ => None,
        },
        T_HELLO => {
            if body.len() != 48 {
                return None;
            }
            let mut session = [0u8; 16];
            let mut mac = [0u8; 32];
            session.copy_from_slice(&body[..16]);
            mac.copy_from_slice(&body[16..]);
            Some(Seg::Hello { session, mac })
        }
        _ => None,
    }
}

// a newer ack, sync, ping or pong carries everything the older one of its type did
pub fn supersedes(new: &[u8], old: &[u8]) -> bool {
    matches!(new.first(), Some(&(T_ACK | T_SYNC | T_PING | T_PONG))) && new.first() == old.first()
}

fn hello_mac_state(secret: &[u8; 32], session: &[u8; 16], sender: PathRole) -> Hmac<Sha256> {
    let mut m =
        <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("hmac accepts any key length");
    m.update(HELLO_TAG);
    m.update(session);
    m.update(&[sender.byte()]);
    m
}

// first segment on a direct carrier; `sender` is the role of the side that builds it
pub fn hello_segment(secret: &[u8; 32], session: &[u8; 16], sender: PathRole) -> Vec<u8> {
    let tag = hello_mac_state(secret, session, sender)
        .finalize()
        .into_bytes();
    let mut mac = [0u8; 32];
    mac.copy_from_slice(tag.as_slice());
    Seg::Hello {
        session: *session,
        mac,
    }
    .encode()
}

// `sender` is the role the peer must claim; constant-time mac compare
pub fn check_hello(secret: &[u8; 32], session: &[u8; 16], sender: PathRole, seg: &[u8]) -> bool {
    match parse(seg) {
        Some(Seg::Hello { session: s, mac }) if &s == session => {
            hello_mac_state(secret, session, sender)
                .verify_slice(&mac)
                .is_ok()
        }
        _ => false,
    }
}

#[derive(Debug)]
pub enum Ev {
    App(Vec<u8>),
    AppEof,
    Seg(CarrierId, Vec<u8>),
    CarrierUp(CarrierId),
    CarrierDown(CarrierId),
    // the app end took this many more of the delivered bytes
    Taken(u64),
    Tick(Instant),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Delivery {
    frame: Vec<u8>,
    start: usize,
}

impl Delivery {
    fn new(frame: Vec<u8>, start: usize) -> Self {
        let fresh = &frame[start..];
        // a short replay suffix must not pin a large frame in the byte-bounded receive queue
        if frame.capacity() - fresh.len() > DATA_HEAD + fresh.len() {
            return Self {
                frame: fresh.to_vec(),
                start: 0,
            };
        }
        Self { frame, start }
    }
}

impl AsRef<[u8]> for Delivery {
    fn as_ref(&self) -> &[u8] {
        &self.frame[self.start..]
    }
}

// DATA is never an action: the driver pulls it with `next_data` while the carrier has room
#[derive(Debug, PartialEq, Eq)]
pub enum Act {
    Send(CarrierId, Vec<u8>),
    Deliver(Delivery),
    PauseApp,
    ResumeApp,
    // the core gave up on this carrier; the owner must close it
    DropCarrier(CarrierId),
    Close(u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PathStatus {
    pub via: Option<CarrierId>,
    pub rtt_us: Option<u64>,
    pub relay_up: bool,
    pub direct_up: bool,
}

#[derive(Clone, Copy)]
struct Carrier {
    up: bool,
    last_rx: Instant,
    next_ping: Instant,
}

#[derive(Default)]
struct Meter {
    // unanswered pings: nonce, send time and the data moved by then
    pings: VecDeque<(u64, Instant, u64)>,
    // data bytes sent and received on the carrier
    moved: u64,
    last: Option<Duration>,
    // recent round trips with queueing taken out, for comparing carriers
    recent: VecDeque<(Instant, Duration)>,
}

impl Meter {
    fn ping(&mut self, nonce: u64, now: Instant) {
        if self.pings.len() == PINGS_KEPT {
            self.pings.pop_front();
        }
        self.pings.push_back((nonce, now, self.moved));
    }

    // a pong may arrive after later pings went out; `backlog` says our own data was queued ahead
    fn pong(&mut self, nonce: u64, now: Instant, backlog: bool) {
        let Some(i) = self.pings.iter().position(|p| p.0 == nonce) else {
            return;
        };
        let Some((_, at, before)) = self.pings.drain(..=i).next_back() else {
            return;
        };
        let rtt = now.saturating_duration_since(at);
        let loaded = backlog || self.moved - before >= LOADED_BYTES;
        let judged = match self.base() {
            Some(base) if loaded => rtt.min(base.max(rtt.saturating_sub(QUEUE_ALLOWANCE))),
            _ => rtt,
        };
        self.recent
            .retain(|(t, _)| now.saturating_duration_since(*t) < RTT_WINDOW);
        self.recent.push_back((now, judged));
        self.last = Some(rtt);
    }

    fn base(&self) -> Option<Duration> {
        self.recent.iter().map(|s| s.1).min()
    }
}

fn ping_every(c: CarrierId) -> Duration {
    match c {
        CarrierId::Direct => PING_DIRECT,
        CarrierId::Relay => PING_RELAY,
    }
}

pub struct PathCore {
    role: PathRole,
    now: Instant,
    tx_off: u64,
    acked: u64,
    sent: u64,
    unacked: VecDeque<u8>,
    rx_off: u64,
    // delivered bytes the app has taken; acks and syncs report this, not rx_off
    consumed: u64,
    ack_sent: u64,
    ack_due: Option<Instant>,
    active: Option<CarrierId>,
    synced: bool,
    // guest only: a SYNC went out and the peer's SYNC answer has not come back yet
    awaiting: bool,
    carriers: [Carrier; 2],
    meters: [Meter; 2],
    // guest only: the carrier last picked, and when the pick last moved
    chosen: Option<CarrierId>,
    switched: Option<Instant>,
    paused: bool,
    eof: bool,
    closed: bool,
    nonce: u64,
    none_since: Option<Instant>,
}

impl PathCore {
    pub fn new(role: PathRole) -> Self {
        let now = Instant::now();
        let idle = Carrier {
            up: false,
            last_rx: now,
            next_ping: now,
        };
        Self {
            role,
            now,
            tx_off: 0,
            acked: 0,
            sent: 0,
            unacked: VecDeque::new(),
            rx_off: 0,
            consumed: 0,
            ack_sent: 0,
            ack_due: None,
            active: None,
            synced: false,
            awaiting: false,
            carriers: [idle; 2],
            meters: Default::default(),
            chosen: None,
            switched: None,
            paused: false,
            eof: false,
            closed: false,
            nonce: 0,
            none_since: Some(now),
        }
    }

    pub fn active(&self) -> CarrierId {
        self.active.unwrap_or(CarrierId::Relay)
    }

    pub fn unacked_len(&self) -> usize {
        self.unacked.len()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn status(&self) -> PathStatus {
        let via = self
            .active
            .filter(|c| self.carriers[c.idx()].up && self.synced);
        PathStatus {
            via,
            rtt_us: via
                .and_then(|c| self.meters[c.idx()].last)
                .map(|d| d.as_micros() as u64),
            relay_up: self.carriers[CarrierId::Relay.idx()].up,
            direct_up: self.carriers[CarrierId::Direct.idx()].up,
        }
    }

    pub fn on(&mut self, ev: Ev, out: &mut Vec<Act>) {
        if self.closed {
            return;
        }
        match ev {
            Ev::Tick(t) => self.tick(t, out),
            Ev::App(b) => self.app(b, out),
            Ev::AppEof => {
                self.eof = true;
                self.finish_if_done(out);
            }
            Ev::Seg(c, seg) => self.seg(c, seg, out),
            Ev::CarrierUp(c) => self.up(c, out),
            Ev::CarrierDown(c) => self.down(c, out),
            Ev::Taken(n) => self.taken(n, out),
        }
    }

    // the carrier DATA goes out on and how many bytes wait for it
    pub fn data_pending(&self) -> Option<(CarrierId, usize)> {
        if self.closed || !self.synced {
            return None;
        }
        let c = self.active?;
        if !self.carriers[c.idx()].up || self.sent >= self.tx_off {
            return None;
        }
        Some((c, (self.tx_off - self.sent) as usize))
    }

    // the next DATA segment for carrier `c`, with at most `max` payload bytes
    pub fn next_data(&mut self, c: CarrierId, max: usize) -> Option<Vec<u8>> {
        let (at, pending) = self.data_pending()?;
        let n = pending.min(max).min(SEG_DATA_MAX);
        if at != c || n == 0 {
            return None;
        }
        let seg = self.data_seg(self.sent, n);
        self.sent += n as u64;
        self.meters[c.idx()].moved += n as u64;
        Some(seg)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        let mut best: Option<Instant> = None;
        let mut min = |t: Instant| best = Some(best.map_or(t, |b| b.min(t)));
        if let Some(a) = self.ack_due
            && self.tx_carrier().is_some()
        {
            min(a);
        }
        for c in CarrierId::ALL {
            let st = &self.carriers[c.idx()];
            if st.up {
                min(st.next_ping);
                min(st.last_rx + ping_every(c) * MISSED_PONGS);
            }
        }
        if let Some(s) = self.none_since {
            min(s + DOWN_LIMIT);
        }
        best
    }

    fn tick(&mut self, t: Instant, out: &mut Vec<Act>) {
        if t > self.now {
            self.now = t;
        }
        let now = self.now;
        for c in CarrierId::ALL {
            let st = self.carriers[c.idx()];
            if !st.up {
                continue;
            }
            if now.saturating_duration_since(st.last_rx) >= ping_every(c) * MISSED_PONGS {
                out.push(Act::DropCarrier(c));
                self.down(c, out);
            } else if now >= st.next_ping {
                self.ping(c, out);
            }
        }
        if let Some(d) = self.ack_due
            && now >= d
            && self.tx_carrier().is_some()
        {
            self.send_ack(out);
        }
        if let Some(s) = self.none_since
            && now.saturating_duration_since(s) >= DOWN_LIMIT
        {
            self.close(CLOSE_TIMEOUT, out);
        }
    }

    fn tx_carrier(&self) -> Option<CarrierId> {
        if let Some(a) = self.active
            && self.carriers[a.idx()].up
        {
            return Some(a);
        }
        CarrierId::ALL
            .into_iter()
            .find(|c| self.carriers[c.idx()].up)
    }

    fn ping(&mut self, c: CarrierId, out: &mut Vec<Act>) {
        self.nonce += 1;
        let n = self.nonce;
        out.push(Act::Send(c, Seg::Ping(n).encode()));
        self.meters[c.idx()].ping(n, self.now);
        self.carriers[c.idx()].next_ping = self.now + ping_every(c);
    }

    fn up(&mut self, c: CarrierId, out: &mut Vec<Act>) {
        if self.carriers[c.idx()].up {
            self.down(c, out);
        }
        self.carriers[c.idx()] = Carrier {
            up: true,
            last_rx: self.now,
            next_ping: self.now,
        };
        self.meters[c.idx()] = Meter::default();
        self.none_since = None;
        self.ping(c, out);
        if self.consumed > self.ack_sent {
            self.send_ack(out);
        }
        if self.role == PathRole::Guest {
            self.pick(out);
        }
    }

    fn down(&mut self, c: CarrierId, out: &mut Vec<Act>) {
        let st = &mut self.carriers[c.idx()];
        if !st.up {
            return;
        }
        st.up = false;
        self.meters[c.idx()] = Meter::default();
        let was_active = self.active == Some(c);
        if was_active {
            self.active = None;
            self.synced = false;
        }
        if !self.carriers.iter().any(|s| s.up) {
            self.none_since = Some(self.now);
        }
        match self.role {
            PathRole::Guest => self.pick(out),
            // the guest may not know this carrier died; ask it to resync on the survivor
            PathRole::Host if was_active => {
                if let Some(o) = self.tx_carrier() {
                    out.push(Act::Send(o, Seg::Sync(self.consumed).encode()));
                }
            }
            PathRole::Host => {}
        }
    }

    // guest only: the preferred carrier among those up
    fn best(&self) -> Option<CarrierId> {
        let relay = &self.carriers[CarrierId::Relay.idx()];
        let direct = &self.carriers[CarrierId::Direct.idx()];
        match (relay.up, direct.up) {
            (false, false) => None,
            (true, false) => Some(CarrierId::Relay),
            (false, true) => Some(CarrierId::Direct),
            (true, true) => {
                let keep = self.active.filter(|a| self.carriers[a.idx()].up);
                let Some(d) = self.meters[CarrierId::Direct.idx()].base() else {
                    return Some(keep.unwrap_or(CarrierId::Relay));
                };
                let (margin, share) = if self.active == Some(CarrierId::Direct) {
                    (STAY_MARGIN, STAY_SHARE)
                } else {
                    (WIN_MARGIN, WIN_SHARE)
                };
                let better = match self.meters[CarrierId::Relay.idx()].base() {
                    Some(r) if d > r + margin + r / share => CarrierId::Relay,
                    _ => CarrierId::Direct,
                };
                let dwelling = self
                    .switched
                    .is_some_and(|t| self.now.saturating_duration_since(t) < MIN_DWELL);
                Some(match keep {
                    Some(k) if dwelling => k,
                    _ => better,
                })
            }
        }
    }

    fn pick(&mut self, out: &mut Vec<Act>) {
        let Some(b) = self.best() else { return };
        if self.active != Some(b) {
            if self.chosen.replace(b).is_some_and(|old| old != b) {
                self.switched = Some(self.now);
            }
            self.active = Some(b);
            self.resync(b, out);
        }
    }

    fn resync(&mut self, c: CarrierId, out: &mut Vec<Act>) {
        self.synced = false;
        self.awaiting = true;
        out.push(Act::Send(c, Seg::Sync(self.consumed).encode()));
    }

    fn app(&mut self, b: Vec<u8>, out: &mut Vec<Act>) {
        if b.is_empty() {
            return;
        }
        self.tx_off += b.len() as u64;
        self.unacked.extend(b);
        if !self.paused && self.unacked.len() >= UNACKED_CAP {
            self.paused = true;
            out.push(Act::PauseApp);
        }
    }

    fn data_seg(&self, off: u64, n: usize) -> Vec<u8> {
        let (a, b) = self.unacked.as_slices();
        let mut v = Vec::with_capacity(9 + n);
        v.push(T_DATA);
        v.extend_from_slice(&off.to_be_bytes());
        let mut pos = (off - self.acked) as usize;
        let mut need = n;
        if pos < a.len() {
            let take = need.min(a.len() - pos);
            v.extend_from_slice(&a[pos..pos + take]);
            need -= take;
            pos += take;
        }
        if need > 0 {
            let bp = pos - a.len();
            v.extend_from_slice(&b[bp..bp + need]);
        }
        v
    }

    fn seg(&mut self, c: CarrierId, raw: Vec<u8>, out: &mut Vec<Act>) {
        if !self.carriers[c.idx()].up {
            return;
        }
        self.carriers[c.idx()].last_rx = self.now;
        let Some(s) = parse(&raw) else {
            self.close(CLOSE_PROTOCOL, out);
            return;
        };
        match s {
            Seg::Data { off, bytes } => {
                self.meters[c.idx()].moved += bytes.len() as u64;
                self.on_data(off, raw, out);
            }
            Seg::Ack(upto) => self.on_ack(upto, out),
            Seg::Sync(rx) => self.on_sync(c, rx, out),
            Seg::Ping(n) => out.push(Act::Send(c, Seg::Pong(n).encode())),
            Seg::Pong(n) => {
                let backlog = self.active == Some(c) && self.unacked.len() as u64 >= LOADED_BYTES;
                self.meters[c.idx()].pong(n, self.now, backlog);
                if self.role == PathRole::Guest {
                    self.pick(out);
                }
            }
            Seg::Close(r) => {
                self.closed = true;
                out.push(Act::Close(r));
            }
            Seg::Hello { .. } => {}
        }
    }

    fn on_data(&mut self, off: u64, frame: Vec<u8>, out: &mut Vec<Act>) {
        let end = off.saturating_add((frame.len() - DATA_HEAD) as u64);
        // overlap after a switch is trimmed; a gap cannot be filled from here and is dropped
        if end > self.rx_off && off <= self.rx_off {
            if end - self.consumed > RX_WINDOW {
                self.close(CLOSE_PROTOCOL, out);
                return;
            }
            let start = DATA_HEAD + (self.rx_off - off) as usize;
            self.rx_off += (frame.len() - start) as u64;
            out.push(Act::Deliver(Delivery::new(frame, start)));
        }
    }

    fn taken(&mut self, n: u64, out: &mut Vec<Act>) {
        self.consumed = self.consumed.saturating_add(n).min(self.rx_off);
        if self.consumed - self.ack_sent >= ACK_EVERY {
            self.send_ack(out);
        } else if self.consumed > self.ack_sent && self.ack_due.is_none() {
            self.ack_due = Some(self.now + ACK_DELAY);
        }
    }

    fn on_ack(&mut self, upto: u64, out: &mut Vec<Act>) {
        if upto > self.tx_off {
            self.close(CLOSE_PROTOCOL, out);
            return;
        }
        if upto <= self.acked {
            return;
        }
        self.unacked.drain(..(upto - self.acked) as usize);
        self.acked = upto;
        self.sent = self.sent.max(upto);
        if self.paused && self.unacked.len() <= UNACKED_CAP / 2 {
            self.paused = false;
            out.push(Act::ResumeApp);
        }
        self.finish_if_done(out);
    }

    fn on_sync(&mut self, c: CarrierId, rx: u64, out: &mut Vec<Act>) {
        if rx > self.tx_off {
            self.close(CLOSE_PROTOCOL, out);
            return;
        }
        self.on_ack(rx, out);
        if self.closed {
            return;
        }
        match self.role {
            PathRole::Host => {
                self.active = Some(c);
                self.synced = true;
                self.sent = rx.max(self.acked);
                out.push(Act::Send(c, Seg::Sync(self.consumed).encode()));
            }
            PathRole::Guest => {
                if self.active == Some(c) && self.awaiting {
                    self.awaiting = false;
                    self.synced = true;
                    self.sent = rx.max(self.acked);
                } else if let Some(a) = self.active
                    && self.carriers[a.idx()].up
                {
                    // the host asked for a resync, or a stale SYNC moved it to another carrier
                    self.resync(a, out);
                }
            }
        }
    }

    fn send_ack(&mut self, out: &mut Vec<Act>) {
        let Some(c) = self.tx_carrier() else { return };
        out.push(Act::Send(c, Seg::Ack(self.consumed).encode()));
        self.ack_sent = self.consumed;
        self.ack_due = None;
    }

    fn finish_if_done(&mut self, out: &mut Vec<Act>) {
        if self.eof && self.unacked.is_empty() && !self.closed {
            self.close(CLOSE_NORMAL, out);
        }
    }

    fn close(&mut self, reason: u8, out: &mut Vec<Act>) {
        if self.closed {
            return;
        }
        for c in CarrierId::ALL {
            if self.carriers[c.idx()].up {
                out.push(Act::Send(c, Seg::Close(reason).encode()));
            }
        }
        self.closed = true;
        out.push(Act::Close(reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const R: CarrierId = CarrierId::Relay;
    const D: CarrierId = CarrierId::Direct;

    fn pat(i: usize) -> u8 {
        (i as u32).wrapping_mul(2654435761).to_le_bytes()[2]
    }

    struct Side {
        core: PathCore,
        sent: Vec<u8>,
        got: Vec<u8>,
        paused: bool,
        closed: Option<u8>,
    }

    // two cores joined by two in-order carriers that lose their queues when killed
    struct Sim {
        base: Instant,
        t: Duration,
        s: [Side; 2],
        up: [bool; 2],
        q: [[VecDeque<Vec<u8>>; 2]; 2],
        kills: Vec<CarrierId>,
    }

    impl Sim {
        fn new() -> Self {
            let base = Instant::now();
            let side = |role| Side {
                core: PathCore::new(role),
                sent: Vec::new(),
                got: Vec::new(),
                paused: false,
                closed: None,
            };
            let mut sim = Self {
                base,
                t: Duration::ZERO,
                s: [side(PathRole::Guest), side(PathRole::Host)],
                up: [false; 2],
                q: Default::default(),
                kills: Vec::new(),
            };
            sim.bring_up(R);
            sim
        }

        // carriers here take every segment at once; the app takes every delivered byte at once
        fn feed(&mut self, who: usize, ev: Ev) {
            let mut evs = VecDeque::from([ev]);
            while let Some(ev) = evs.pop_front() {
                let mut out = Vec::new();
                let now = self.base + self.t;
                let core = &mut self.s[who].core;
                core.on(Ev::Tick(now), &mut out);
                core.on(ev, &mut out);
                while let Some((c, _)) = core.data_pending() {
                    let seg = core
                        .next_data(c, SEG_DATA_MAX)
                        .expect("pending data is pulled");
                    out.push(Act::Send(c, seg));
                }
                for a in out {
                    match a {
                        Act::Send(c, seg) => {
                            if self.up[c.idx()] {
                                self.q[c.idx()][who].push_back(seg);
                            }
                        }
                        Act::Deliver(b) => {
                            evs.push_back(Ev::Taken(b.as_ref().len() as u64));
                            self.s[who].got.extend_from_slice(b.as_ref());
                        }
                        Act::PauseApp => self.s[who].paused = true,
                        Act::ResumeApp => self.s[who].paused = false,
                        Act::DropCarrier(c) => self.kills.push(c),
                        Act::Close(r) => self.s[who].closed = Some(r),
                    }
                }
            }
            while let Some(c) = self.kills.pop() {
                self.kill(c);
            }
        }

        fn bring_up(&mut self, c: CarrierId) {
            if self.up[c.idx()] {
                return;
            }
            self.up[c.idx()] = true;
            self.feed(0, Ev::CarrierUp(c));
            self.feed(1, Ev::CarrierUp(c));
        }

        fn kill(&mut self, c: CarrierId) {
            if !self.up[c.idx()] {
                return;
            }
            self.up[c.idx()] = false;
            self.q[c.idx()] = Default::default();
            self.feed(0, Ev::CarrierDown(c));
            self.feed(1, Ev::CarrierDown(c));
        }

        fn app(&mut self, who: usize, n: usize) {
            if self.s[who].paused {
                return;
            }
            let start = self.s[who].sent.len();
            let b: Vec<u8> = (start..start + n).map(|i| pat(i) ^ who as u8).collect();
            self.s[who].sent.extend_from_slice(&b);
            self.feed(who, Ev::App(b));
        }

        // `dir` is the sender: 0 delivers guest-to-host segments
        fn deliver(&mut self, c: CarrierId, dir: usize, n: usize) {
            for _ in 0..n {
                if !self.up[c.idx()] {
                    return;
                }
                let Some(seg) = self.q[c.idx()][dir].pop_front() else {
                    return;
                };
                self.feed(1 - dir, Ev::Seg(c, seg));
            }
        }

        fn time(&mut self, ms: u64) {
            self.t += Duration::from_millis(ms);
            self.feed(0, Ev::Tick(self.base + self.t));
            self.feed(1, Ev::Tick(self.base + self.t));
        }

        fn drained(&self) -> bool {
            self.q.iter().flatten().all(|q| q.is_empty())
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        Send(usize, usize),
        Deliver(u8, usize, usize),
        Kill(u8),
        Up(u8),
        Time(u64),
    }

    fn cid(i: u8) -> CarrierId {
        if i == 0 { R } else { D }
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0usize..2, 1usize..40_000).prop_map(|(w, n)| Op::Send(w, n)),
            (0u8..2, 0usize..2, 1usize..8).prop_map(|(c, d, n)| Op::Deliver(c, d, n)),
            (0u8..2).prop_map(Op::Kill),
            (0u8..2).prop_map(Op::Up),
            (1u64..300).prop_map(Op::Time),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn any_carrier_schedule_delivers_each_byte_once_in_order(
            ops in proptest::collection::vec(op(), 0..80)
        ) {
            let mut sim = Sim::new();
            sim.bring_up(D);
            for o in ops {
                match o {
                    Op::Send(w, n) => sim.app(w, n),
                    Op::Deliver(c, d, n) => sim.deliver(cid(c), d, n),
                    Op::Kill(c) => sim.kill(cid(c)),
                    Op::Up(c) => sim.bring_up(cid(c)),
                    Op::Time(ms) => sim.time(ms),
                }
            }
            sim.bring_up(R);
            let mut rounds = 0;
            loop {
                for c in CarrierId::ALL {
                    for d in 0..2 {
                        sim.deliver(c, d, 1 << 20);
                    }
                }
                let done = sim.drained()
                    && sim.s[0].got == sim.s[1].sent
                    && sim.s[1].got == sim.s[0].sent
                    && sim.s.iter().all(|s| s.core.unacked_len() == 0);
                if done {
                    break;
                }
                sim.time(25);
                rounds += 1;
                prop_assert!(rounds < 20_000, "did not settle");
            }
            prop_assert!(sim.s[0].closed.is_none() && sim.s[1].closed.is_none());
            prop_assert_eq!(&sim.s[0].got, &sim.s[1].sent);
            prop_assert_eq!(&sim.s[1].got, &sim.s[0].sent);
        }
    }

    fn sends(out: &[Act], c: CarrierId) -> Vec<Vec<u8>> {
        out.iter()
            .filter_map(|a| match a {
                Act::Send(x, s) if *x == c => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn ping_nonce(out: &[Act], c: CarrierId) -> u64 {
        sends(out, c)
            .iter()
            .find_map(|s| match parse(s) {
                Some(Seg::Ping(n)) => Some(n),
                _ => None,
            })
            .expect("a ping was sent")
    }

    #[test]
    fn backpressure_pauses_at_cap_and_resumes_after_acks() {
        let mut g = PathCore::new(PathRole::Guest);
        let mut out = Vec::new();
        g.on(Ev::CarrierUp(R), &mut out);
        out.clear();
        let chunk = vec![7u8; SEG_DATA_MAX];
        let mut fed = 0usize;
        while fed < UNACKED_CAP {
            assert!(!out.contains(&Act::PauseApp), "paused before the cap");
            g.on(Ev::App(chunk.clone()), &mut out);
            fed += chunk.len();
        }
        assert_eq!(out.iter().filter(|a| **a == Act::PauseApp).count(), 1);
        assert_eq!(g.unacked_len(), UNACKED_CAP);
        out.clear();
        g.on(
            Ev::Seg(R, Seg::Ack(UNACKED_CAP as u64 / 2 - 1).encode()),
            &mut out,
        );
        assert!(!out.contains(&Act::ResumeApp), "resumed while above half");
        g.on(Ev::Seg(R, Seg::Ack(UNACKED_CAP as u64).encode()), &mut out);
        assert!(out.contains(&Act::ResumeApp));
        assert_eq!(g.unacked_len(), 0);
    }

    #[test]
    fn sync_resends_unacked_bytes_from_peer_position() {
        let mut h = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        h.on(Ev::CarrierUp(R), &mut out);
        h.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        let data: Vec<u8> = (0..300).map(pat).collect();
        out.clear();
        h.on(Ev::App(data.clone()), &mut out);
        assert!(sends(&out, R).is_empty(), "data waits to be pulled");
        assert_eq!(h.data_pending(), Some((R, 300)));
        assert_eq!(
            h.next_data(R, SEG_DATA_MAX),
            Some(
                Seg::Data {
                    off: 0,
                    bytes: &data
                }
                .encode()
            )
        );
        assert_eq!(h.data_pending(), None);
        out.clear();
        h.on(Ev::Seg(R, Seg::Sync(100).encode()), &mut out);
        assert_eq!(sends(&out, R), vec![Seg::Sync(0).encode()]);
        assert_eq!(
            h.next_data(R, SEG_DATA_MAX),
            Some(
                Seg::Data {
                    off: 100,
                    bytes: &data[100..]
                }
                .encode()
            )
        );
        assert_eq!(h.unacked_len(), 200);
    }

    #[test]
    fn replay_after_a_resync_comes_out_only_as_fast_as_it_is_pulled() {
        let mut h = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        h.on(Ev::CarrierUp(R), &mut out);
        h.on(Ev::CarrierUp(D), &mut out);
        h.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        let data: Vec<u8> = (0..UNACKED_CAP).map(pat).collect();
        h.on(Ev::App(data.clone()), &mut out);
        assert!(out.contains(&Act::PauseApp));
        while h.next_data(R, SEG_DATA_MAX).is_some() {}
        out.clear();
        h.on(Ev::CarrierDown(R), &mut out);
        h.on(Ev::Seg(D, Seg::Sync(0).encode()), &mut out);
        assert!(
            out.iter()
                .all(|a| !matches!(a, Act::Send(_, s) if s[0] == T_DATA))
        );
        assert_eq!(
            h.next_data(R, SEG_DATA_MAX),
            None,
            "only the synced carrier carries data"
        );
        let mut got = Vec::new();
        let mut segs = 0;
        while let Some(seg) = h.next_data(D, 1000) {
            assert!(seg.len() <= DATA_HEAD + 1000);
            match parse(&seg) {
                Some(Seg::Data { off, bytes }) => {
                    assert_eq!(off as usize, got.len());
                    got.extend_from_slice(bytes);
                }
                other => panic!("{other:?}"),
            }
            segs += 1;
        }
        assert_eq!(segs, UNACKED_CAP.div_ceil(1000));
        assert!(got == data);
    }

    #[test]
    fn acks_and_syncs_report_what_the_app_took_not_what_arrived() {
        let mut h = PathCore::new(PathRole::Host);
        let t0 = Instant::now();
        let mut out = Vec::new();
        h.on(Ev::Tick(t0), &mut out);
        h.on(Ev::CarrierUp(R), &mut out);
        h.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        out.clear();
        let body = vec![5u8; SEG_DATA_MAX];
        h.on(
            Ev::Seg(
                R,
                Seg::Data {
                    off: 0,
                    bytes: &body,
                }
                .encode(),
            ),
            &mut out,
        );
        h.on(
            Ev::Seg(
                R,
                Seg::Data {
                    off: SEG_DATA_MAX as u64,
                    bytes: &body,
                }
                .encode(),
            ),
            &mut out,
        );
        assert_eq!(
            out.iter()
                .filter(|a| matches!(a, Act::Deliver(b) if b.as_ref() == body.as_slice()))
                .count(),
            2
        );
        h.on(Ev::Tick(t0 + ACK_DELAY * 10), &mut out);
        assert!(
            sends(&out, R)
                .iter()
                .all(|s| !matches!(parse(s), Some(Seg::Ack(_)))),
            "nothing taken, nothing acked"
        );
        out.clear();
        h.on(Ev::Taken(100), &mut out);
        assert!(sends(&out, R).is_empty());
        h.on(Ev::Tick(t0 + ACK_DELAY * 20), &mut out);
        assert_eq!(sends(&out, R), vec![Seg::Ack(100).encode()]);
        out.clear();
        h.on(Ev::Taken(ACK_EVERY), &mut out);
        assert_eq!(sends(&out, R), vec![Seg::Ack(100 + ACK_EVERY).encode()]);
        out.clear();
        h.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        assert_eq!(sends(&out, R), vec![Seg::Sync(100 + ACK_EVERY).encode()]);
    }

    #[test]
    fn a_peer_running_past_the_window_is_a_protocol_error() {
        let mut h = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        h.on(Ev::CarrierUp(R), &mut out);
        let chunk = vec![1u8; SEG_DATA_MAX];
        let mut off = 0u64;
        while off + SEG_DATA_MAX as u64 <= RX_WINDOW {
            h.on(
                Ev::Seg(R, Seg::Data { off, bytes: &chunk }.encode()),
                &mut out,
            );
            off += SEG_DATA_MAX as u64;
        }
        assert!(!h.is_closed(), "a full window is allowed");
        h.on(
            Ev::Seg(R, Seg::Data { off, bytes: &chunk }.encode()),
            &mut out,
        );
        assert!(out.contains(&Act::Close(CLOSE_PROTOCOL)));
    }

    #[test]
    fn newer_control_segments_replace_queued_ones_of_the_same_type() {
        assert!(supersedes(&Seg::Ack(9).encode(), &Seg::Ack(3).encode()));
        assert!(supersedes(&Seg::Pong(2).encode(), &Seg::Pong(1).encode()));
        assert!(supersedes(&Seg::Sync(2).encode(), &Seg::Sync(1).encode()));
        assert!(!supersedes(&Seg::Ack(9).encode(), &Seg::Sync(3).encode()));
        assert!(!supersedes(
            &Seg::Close(0).encode(),
            &Seg::Close(0).encode()
        ));
        assert!(!supersedes(
            &Seg::Data {
                off: 0,
                bytes: b"x"
            }
            .encode(),
            &Seg::Data {
                off: 0,
                bytes: b"x"
            }
            .encode()
        ));
    }

    #[test]
    fn data_reuses_frame_storage_trims_overlap_and_drops_duplicates() {
        let mut h = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        h.on(Ev::CarrierUp(R), &mut out);
        out.clear();
        let d = |off, b: &[u8]| Seg::Data { off, bytes: b }.encode();
        let first = d(0, b"abcdef");
        let overlap = d(3, b"defghi");
        let first_ptr = first[DATA_HEAD..].as_ptr();
        let suffix_ptr = overlap[DATA_HEAD + 3..].as_ptr();
        h.on(Ev::Seg(R, first), &mut out);
        h.on(Ev::Seg(R, overlap), &mut out);
        h.on(Ev::Seg(R, d(0, b"abc")), &mut out);
        h.on(Ev::Seg(R, d(20, b"zzz")), &mut out);
        let [Act::Deliver(head), Act::Deliver(tail)] = out.as_slice() else {
            panic!("expected two deliveries, got {out:?}");
        };
        assert_eq!(head.as_ref(), b"abcdef");
        assert_eq!(tail.as_ref(), b"ghi");
        assert_eq!(head.as_ref().as_ptr(), first_ptr);
        assert_eq!(tail.as_ref().as_ptr(), suffix_ptr);
    }

    #[test]
    fn short_replay_suffix_releases_the_larger_frame() {
        let mut h = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        h.on(Ev::CarrierUp(R), &mut out);
        let d = |off, bytes| Seg::Data { off, bytes }.encode();
        h.on(Ev::Seg(R, d(0, b"abcdef")), &mut out);
        out.clear();

        h.on(Ev::Seg(R, d(1, b"bcdefg")), &mut out);
        let [Act::Deliver(tail)] = out.as_slice() else {
            panic!("expected one delivery, got {out:?}");
        };
        assert_eq!(tail.as_ref(), b"g");
        assert_eq!(tail.frame.capacity(), 1);
    }

    #[test]
    fn ack_beyond_sent_bytes_is_a_protocol_error() {
        let mut g = PathCore::new(PathRole::Guest);
        let mut out = Vec::new();
        g.on(Ev::CarrierUp(R), &mut out);
        out.clear();
        g.on(Ev::Seg(R, Seg::Ack(5).encode()), &mut out);
        assert!(out.contains(&Act::Close(CLOSE_PROTOCOL)));
        assert!(g.is_closed());
    }

    #[test]
    fn garbage_segment_is_a_protocol_error() {
        let mut g = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        g.on(Ev::CarrierUp(R), &mut out);
        out.clear();
        g.on(Ev::Seg(R, vec![99, 1, 2]), &mut out);
        assert!(out.contains(&Act::Close(CLOSE_PROTOCOL)));
    }

    #[test]
    fn hello_mac_binds_secret_session_and_sender_role() {
        let secret: [u8; 32] = crate::cloud::random_bytes();
        let session = [3u8; 16];
        let seg = hello_segment(&secret, &session, PathRole::Guest);
        assert!(check_hello(&secret, &session, PathRole::Guest, &seg));
        assert!(!check_hello(&secret, &session, PathRole::Host, &seg));
        let other: [u8; 32] = crate::cloud::random_bytes();
        assert!(!check_hello(&other, &session, PathRole::Guest, &seg));
        assert!(!check_hello(&secret, &[4u8; 16], PathRole::Guest, &seg));
        let mut bad = seg.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(!check_hello(&secret, &session, PathRole::Guest, &bad));
        assert!(!check_hello(
            &secret,
            &session,
            PathRole::Guest,
            &seg[..seg.len() - 1]
        ));
    }

    #[test]
    fn segments_round_trip_and_reject_bad_lengths() {
        let segs = [
            Seg::Data {
                off: 77,
                bytes: b"xyz",
            },
            Seg::Ack(1),
            Seg::Sync(2),
            Seg::Ping(3),
            Seg::Pong(4),
            Seg::Close(2),
            Seg::Hello {
                session: [1; 16],
                mac: [2; 32],
            },
        ];
        for s in segs {
            assert_eq!(parse(&s.encode()), Some(s));
        }
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[T_DATA, 0, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(parse(&[T_ACK, 1, 2]), None);
        let mut big = vec![T_DATA];
        big.extend_from_slice(&0u64.to_be_bytes());
        big.extend(std::iter::repeat_n(0u8, SEG_DATA_MAX + 1));
        assert_eq!(parse(&big), None);
    }

    #[test]
    fn no_carrier_for_thirty_seconds_closes_with_timeout() {
        let mut g = PathCore::new(PathRole::Guest);
        let start = Instant::now();
        let mut out = Vec::new();
        g.on(Ev::Tick(start + Duration::from_secs(29)), &mut out);
        assert!(out.is_empty());
        g.on(
            Ev::Tick(start + DOWN_LIMIT + Duration::from_secs(1)),
            &mut out,
        );
        assert!(out.contains(&Act::Close(CLOSE_TIMEOUT)));
    }

    #[test]
    fn silent_direct_carrier_is_dropped_after_three_missed_pongs() {
        let mut g = PathCore::new(PathRole::Guest);
        let mut out = Vec::new();
        g.on(Ev::CarrierUp(R), &mut out);
        g.on(Ev::CarrierUp(D), &mut out);
        let t0 = Instant::now();
        out.clear();
        g.on(Ev::Tick(t0 + Duration::from_millis(1400)), &mut out);
        assert!(!out.contains(&Act::DropCarrier(D)));
        g.on(Ev::Tick(t0 + Duration::from_millis(1700)), &mut out);
        assert!(out.contains(&Act::DropCarrier(D)));
        assert!(!g.status().direct_up);
        assert!(g.status().relay_up);
    }

    #[test]
    fn guest_prefers_direct_when_comparable_and_falls_back_on_loss() {
        let mut g = PathCore::new(PathRole::Guest);
        let t0 = Instant::now();
        let mut out = Vec::new();
        g.on(Ev::Tick(t0), &mut out);
        g.on(Ev::CarrierUp(R), &mut out);
        assert_eq!(sends(&out, R).last().unwrap(), &Seg::Sync(0).encode());
        let n = ping_nonce(&out, R);
        out.clear();
        g.on(Ev::Tick(t0 + Duration::from_millis(30)), &mut out);
        g.on(Ev::Seg(R, Seg::Pong(n).encode()), &mut out);
        g.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        assert_eq!(g.status().via, Some(R));

        out.clear();
        g.on(Ev::CarrierUp(D), &mut out);
        assert!(
            sends(&out, D)
                .iter()
                .all(|s| !matches!(parse(s), Some(Seg::Sync(_))))
        );
        let dn = ping_nonce(&out, D);
        out.clear();
        g.on(Ev::Tick(t0 + Duration::from_millis(31)), &mut out);
        g.on(Ev::Seg(D, Seg::Pong(dn).encode()), &mut out);
        assert_eq!(sends(&out, D), vec![Seg::Sync(0).encode()]);
        g.on(Ev::Seg(D, Seg::Sync(0).encode()), &mut out);
        assert_eq!(g.status().via, Some(D));

        out.clear();
        g.on(Ev::CarrierDown(D), &mut out);
        assert_eq!(sends(&out, R), vec![Seg::Sync(0).encode()]);
    }

    const STEP: u64 = 10;

    // a guest with a host behind both carriers: each has a round trip, and while loading, the one in use also queues
    struct Net {
        g: PathCore,
        base: Instant,
        ms: u64,
        rtt: [u64; 2],
        queue: u64,
        loading: bool,
        wire: Vec<(u64, CarrierId, Vec<u8>)>,
        off: u64,
        on: CarrierId,
        switches: usize,
    }

    impl Net {
        fn new(relay_ms: u64, direct_ms: u64, queue: u64) -> Self {
            let g = PathCore::new(PathRole::Guest);
            let mut net = Self {
                g,
                base: Instant::now(),
                ms: 0,
                rtt: [relay_ms, direct_ms],
                queue,
                loading: false,
                wire: Vec::new(),
                off: 0,
                on: R,
                switches: 0,
            };
            net.feed(Ev::CarrierUp(R));
            net
        }

        fn feed(&mut self, ev: Ev) {
            let mut out = Vec::new();
            let now = self.base + Duration::from_millis(self.ms);
            self.g.on(Ev::Tick(now), &mut out);
            self.g.on(ev, &mut out);
            if self.g.active() != self.on {
                self.on = self.g.active();
                self.switches += 1;
            }
            for act in out {
                let Act::Send(c, seg) = act else { continue };
                let answer = match parse(&seg) {
                    Some(Seg::Ping(n)) => Seg::Pong(n),
                    Some(Seg::Sync(_)) => Seg::Sync(0),
                    _ => continue,
                };
                let queued = if self.loading && c == self.on {
                    self.queue
                } else {
                    0
                };
                let due = self.ms + self.rtt[c.idx()] + queued;
                self.wire.push((due, c, answer.encode()));
            }
        }

        // runs until `ms`, with a download on the carrier in use while loading
        fn run(&mut self, ms: u64) {
            while self.ms < ms {
                self.ms += STEP;
                self.feed(Ev::Tick(self.base + Duration::from_millis(self.ms)));
                while let Some(i) = self.wire.iter().position(|w| w.0 <= self.ms) {
                    let (_, c, seg) = self.wire.remove(i);
                    self.feed(Ev::Seg(c, seg));
                }
                if self.loading && self.g.status().via.is_some() {
                    let bytes = [0u8; 16 << 10];
                    let seg = Seg::Data {
                        off: self.off,
                        bytes: &bytes,
                    }
                    .encode();
                    self.feed(Ev::Seg(self.on, seg));
                    self.feed(Ev::Taken(bytes.len() as u64));
                    self.off += bytes.len() as u64;
                }
            }
        }
    }

    #[test]
    fn queueing_on_the_carrier_in_use_does_not_make_the_path_flap() {
        for queue in [50, 100, 250] {
            let mut net = Net::new(60, 20, queue);
            net.run(500);
            net.loading = true;
            net.run(1_000);
            net.feed(Ev::CarrierUp(D));
            net.run(60_000);
            assert_eq!(net.g.status().via, Some(D), "queue {queue}");
            assert_eq!(net.switches, 1, "queue {queue}");
        }
    }

    #[test]
    fn a_carrier_that_turns_clearly_worse_under_load_loses_within_seconds() {
        let mut net = Net::new(60, 20, 100);
        net.run(500);
        net.loading = true;
        net.feed(Ev::CarrierUp(D));
        net.run(10_000);
        assert_eq!(net.g.status().via, Some(D));
        net.rtt[D.idx()] = 1_000;
        net.run(19_000);
        assert_eq!(net.g.status().via, Some(R));
        net.run(60_000);
        assert_eq!(net.switches, 2);
    }

    #[test]
    fn two_live_carriers_are_not_swapped_again_within_the_dwell_but_loss_is() {
        let mut net = Net::new(200, 40, 0);
        net.run(4_900);
        net.feed(Ev::CarrierUp(D));
        net.run(4_960);
        assert_eq!(net.g.active(), D);
        net.rtt[R.idx()] = 10;
        net.run(7_800);
        assert_eq!(net.g.active(), D, "moved back inside the dwell");
        net.run(9_000);
        assert_eq!(net.g.active(), R);
        net.feed(Ev::CarrierDown(R));
        assert_eq!(net.g.active(), D, "a lost carrier is left at once");
    }

    #[test]
    fn a_pong_that_arrives_after_the_next_ping_still_counts() {
        let mut g = PathCore::new(PathRole::Guest);
        let t0 = Instant::now();
        let mut out = Vec::new();
        g.on(Ev::Tick(t0), &mut out);
        g.on(Ev::CarrierUp(D), &mut out);
        let first = ping_nonce(&out, D);
        g.on(Ev::Seg(D, Seg::Sync(0).encode()), &mut out);
        out.clear();
        g.on(Ev::Tick(t0 + PING_DIRECT), &mut out);
        let second = ping_nonce(&out, D);
        g.on(Ev::Tick(t0 + Duration::from_millis(600)), &mut out);
        g.on(Ev::Seg(D, Seg::Pong(first).encode()), &mut out);
        assert_eq!(g.status().rtt_us, Some(600_000));
        g.on(Ev::Tick(t0 + Duration::from_millis(700)), &mut out);
        g.on(Ev::Seg(D, Seg::Pong(second).encode()), &mut out);
        assert_eq!(g.status().rtt_us, Some(200_000));
    }

    #[test]
    fn host_losing_its_carrier_asks_for_a_resync_and_guest_answers_it() {
        let mut h = PathCore::new(PathRole::Host);
        let mut out = Vec::new();
        h.on(Ev::CarrierUp(R), &mut out);
        h.on(Ev::CarrierUp(D), &mut out);
        h.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        out.clear();
        h.on(Ev::CarrierDown(R), &mut out);
        assert_eq!(sends(&out, D), vec![Seg::Sync(0).encode()]);

        let mut g = PathCore::new(PathRole::Guest);
        out.clear();
        g.on(Ev::CarrierUp(D), &mut out);
        g.on(Ev::Seg(D, Seg::Sync(0).encode()), &mut out);
        assert_eq!(g.status().via, Some(D));
        out.clear();
        g.on(Ev::Seg(D, Seg::Sync(0).encode()), &mut out);
        assert_eq!(sends(&out, D), vec![Seg::Sync(0).encode()]);
        assert_eq!(g.status().via, None);
        g.on(Ev::Seg(D, Seg::Sync(0).encode()), &mut out);
        assert_eq!(g.status().via, Some(D));
    }

    #[test]
    fn app_eof_closes_normally_only_after_all_bytes_are_acked() {
        let mut g = PathCore::new(PathRole::Guest);
        let mut out = Vec::new();
        g.on(Ev::CarrierUp(R), &mut out);
        g.on(Ev::Seg(R, Seg::Sync(0).encode()), &mut out);
        g.on(Ev::App(vec![1, 2, 3]), &mut out);
        out.clear();
        g.on(Ev::AppEof, &mut out);
        assert!(!out.contains(&Act::Close(CLOSE_NORMAL)));
        g.on(Ev::Seg(R, Seg::Ack(3).encode()), &mut out);
        assert!(out.contains(&Act::Close(CLOSE_NORMAL)));
        assert_eq!(
            sends(&out, R).last().unwrap(),
            &Seg::Close(CLOSE_NORMAL).encode()
        );
    }
}
