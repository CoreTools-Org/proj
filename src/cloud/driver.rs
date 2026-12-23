// sending is pulled: data leaves the core only while the active carrier has byte budget, so a slow carrier slows the app

use crate::cloud::{
    path::{
        Act, CLOSE_NORMAL, CLOSE_TIMEOUT, CarrierId, DATA_HEAD, Delivery, Ev, PathCore, PathRole,
        PathStatus, SEG_DATA_MAX, SEG_MAX, UNACKED_CAP, supersedes,
    },
    rt,
};
use crate::sys::ipc::{AsyncPair, AsyncPairWrite, PairStream};
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::VecDeque,
    fmt, io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{interval_at, sleep_until, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
    },
};

const FLUSH_WAIT: Duration = Duration::from_secs(5);
const WS_PING_EVERY: Duration = Duration::from_secs(15);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
// inbound text frames waiting for the session's reader; a peer that floods them loses the excess
const TEXT_QUEUE: usize = 64;
// a cand or path frame is a few addresses or a carrier name; anything larger is refused as one
pub const SIGNAL_MAX: usize = 4 << 10;

// control segments queue apart from data, where a newer ack, sync, ping or pong replaces an older one
pub const LINK_IN_FRAMES: usize = 64;
pub const LINK_OUT_BYTES: usize = 2 << 20;

type Segs = mpsc::Sender<Vec<u8>>;
type DataTx = mpsc::UnboundedSender<(Vec<u8>, OwnedSemaphorePermit)>;
type CtlQueue = Arc<Mutex<VecDeque<Vec<u8>>>>;

// the shortest stretch of acks a rate is read from
const SAMPLE_MIN: Duration = Duration::from_millis(25);

// the replay cap is much larger than the amount a slow carrier can drain in one round trip
struct SendWindow {
    limit: usize,
    base_rtt: Option<Duration>,
    since: Option<Instant>,
    delivered: usize,
    // the window held the sender back during this sample, so a low rate is the link's doing
    held: bool,
    empty_since: Option<Instant>,
}

impl SendWindow {
    fn new() -> Self {
        Self {
            limit: 8 * SEG_DATA_MAX,
            base_rtt: None,
            since: None,
            delivered: 0,
            held: false,
            empty_since: None,
        }
    }

    // forgets the sample but keeps what was learned about the link
    fn restart(&mut self) {
        self.since = None;
        self.delivered = 0;
        self.held = false;
        self.empty_since = None;
    }

    // data is entering an empty pipe: time it sat empty says nothing about the link
    fn fill(&mut self, now: Instant) {
        let idle = self.empty_since.take();
        if idle.is_some_and(|t| now.duration_since(t) >= SAMPLE_MIN) {
            self.restart();
        }
    }

    // `bytes` of the `outstanding` ones were acked
    fn acknowledge(&mut self, now: Instant, outstanding: usize, bytes: usize, rtt_us: Option<u64>) {
        if let Some(us) = rtt_us {
            let rtt = Duration::from_micros(us);
            self.base_rtt = Some(self.base_rtt.map_or(rtt, |old| old.min(rtt)));
        }
        self.held |= outstanding >= self.limit;
        if bytes >= outstanding {
            self.empty_since = Some(now);
        }
        // the first ack only starts the clock, its bytes travelled before it
        let Some(since) = self.since else {
            self.since = Some(now);
            return;
        };
        let elapsed = now.duration_since(since);
        self.delivered += bytes;
        // a sample shorter than a round trip can fall into the gap between two bursts
        let rtt = self.base_rtt.unwrap_or(Duration::from_millis(50));
        if elapsed < rtt.max(SAMPLE_MIN) {
            return;
        }
        // allow a round trip of data plus headroom for scheduling and delayed acks
        let target = rtt + rtt / 4 + Duration::from_millis(40);
        let fits = (self.delivered as f64 * target.as_secs_f64() / elapsed.as_secs_f64()) as usize;
        let limit = if self.held {
            fits
        } else {
            fits.max(self.limit)
        };
        self.limit = limit.clamp(4 * SEG_DATA_MAX, UNACKED_CAP);
        self.delivered = 0;
        self.held = false;
        self.since = Some(now);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// a full budget is backpressure, never a failure; the carrier is gone only once its receiving side is dropped
pub struct SegTx {
    data: DataTx,
    budget: Arc<Semaphore>,
    ctl: CtlQueue,
    wake: mpsc::Sender<()>,
    window: Option<SendWindow>,
}

impl SegTx {
    // queues a data segment once its bytes fit the budget
    pub async fn send(&self, seg: Vec<u8>) -> Result<(), mpsc::error::SendError<Vec<u8>>> {
        let need = seg.len().clamp(1, LINK_OUT_BYTES) as u32;
        let Ok(p) = self.budget.clone().acquire_many_owned(need).await else {
            return Err(mpsc::error::SendError(seg));
        };
        self.data
            .send((seg, p))
            .map_err(|e| mpsc::error::SendError(e.0.0))
    }

    // queues a control segment without waiting; false once the carrier is gone
    fn control(&self, seg: Vec<u8>) -> bool {
        if self.data.is_closed() {
            return false;
        }
        {
            let mut q = lock(&self.ctl);
            match q.iter_mut().find(|old| supersedes(&seg, old)) {
                Some(old) => *old = seg,
                None => q.push_back(seg),
            }
        }
        let _ = self.wake.try_send(());
        true
    }

    pub fn is_closed(&self) -> bool {
        self.data.is_closed()
    }
}

// the carrier's end of a `SegTx`
pub struct SegRx {
    data: mpsc::UnboundedReceiver<(Vec<u8>, OwnedSemaphorePermit)>,
    budget: Arc<Semaphore>,
    ctl: CtlQueue,
    wake: mpsc::Receiver<()>,
    ended: bool,
}

impl SegRx {
    // control first, then data; cancel safe so it can sit in a select
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(s) = lock(&self.ctl).pop_front() {
                return Some(s);
            }
            if self.ended {
                return self.data.recv().await.map(|(s, _)| s);
            }
            tokio::select! {
                biased;
                w = self.wake.recv() => self.ended = w.is_none(),
                d = self.data.recv() => match d {
                    Some((s, _)) => return Some(s),
                    None => self.ended = true,
                },
            }
        }
    }
}

impl Drop for SegRx {
    fn drop(&mut self) {
        // wakes a driver waiting for budget, which then sees the carrier is gone
        self.budget.close();
    }
}

// a closed `rx` or a dropped `SegRx` means the carrier is dead
pub struct Link {
    pub tx: SegTx,
    pub rx: mpsc::Receiver<Vec<u8>>,
}

// `inn.send` awaits room, so a driver that falls behind stops the carrier from reading
pub struct LinkPorts {
    pub out: SegRx,
    pub inn: Segs,
}

impl Link {
    // like `open`, with the bytes in flight held to what the carrier is seen to deliver
    pub fn windowed() -> (Link, LinkPorts) {
        let (mut link, ports) = Link::open();
        link.tx.window = Some(SendWindow::new());
        (link, ports)
    }

    pub fn open() -> (Link, LinkPorts) {
        let (data_tx, data_rx) = mpsc::unbounded_channel();
        let budget = Arc::new(Semaphore::new(LINK_OUT_BYTES));
        let ctl: CtlQueue = Arc::default();
        let (wake_tx, wake_rx) = mpsc::channel(1);
        let (in_tx, in_rx) = mpsc::channel(LINK_IN_FRAMES);
        (
            Link {
                tx: SegTx {
                    data: data_tx,
                    budget: budget.clone(),
                    ctl: ctl.clone(),
                    wake: wake_tx,
                    window: None,
                },
                rx: in_rx,
            },
            LinkPorts {
                out: SegRx {
                    data: data_rx,
                    budget,
                    ctl,
                    wake: wake_rx,
                    ended: false,
                },
                inn: in_tx,
            },
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CloseCause {
    Normal,
    Timeout,
    Protocol,
    AppGone,
}

impl CloseCause {
    fn from_reason(r: u8) -> Self {
        match r {
            CLOSE_NORMAL => CloseCause::Normal,
            CLOSE_TIMEOUT => CloseCause::Timeout,
            _ => CloseCause::Protocol,
        }
    }
}

// cloneable control side of a running session
#[derive(Clone)]
pub struct PathHandle {
    attach: mpsc::UnboundedSender<(CarrierId, Link)>,
    status: watch::Receiver<PathStatus>,
}

impl PathHandle {
    // a carrier already attached under this id is replaced; false once the session has ended
    pub fn attach(&self, id: CarrierId, link: Link) -> bool {
        self.attach.send((id, link)).is_ok()
    }

    pub fn status(&self) -> PathStatus {
        *self.status.borrow()
    }

    pub fn watch(&self) -> watch::Receiver<PathStatus> {
        self.status.clone()
    }
}

// receiving side handed to `run`
pub struct Carriers {
    attach: mpsc::UnboundedReceiver<(CarrierId, Link)>,
    status: watch::Sender<PathStatus>,
}

pub fn channel() -> (PathHandle, Carriers) {
    let (attach_tx, attach_rx) = mpsc::unbounded_channel();
    let (status_tx, status_rx) = watch::channel(PathStatus::default());
    (
        PathHandle {
            attach: attach_tx,
            status: status_rx,
        },
        Carriers {
            attach: attach_rx,
            status: status_tx,
        },
    )
}

enum In {
    Seg(CarrierId, u64, Vec<u8>),
    Down(CarrierId, u64),
}

#[derive(Default)]
struct Slot {
    epoch: u64,
    tx: Option<SegTx>,
    reader: Option<JoinHandle<()>>,
}

impl Slot {
    fn clear(&mut self) {
        self.tx = None;
        if let Some(r) = self.reader.take() {
            r.abort();
        }
    }
}

// what the app writer has written since the driver last looked
struct Taken {
    bytes: AtomicU64,
    wake: mpsc::Sender<()>,
}

struct Driver {
    core: PathCore,
    slots: [Slot; 2],
    acts: Vec<Act>,
    // delivery never waits: what is queued here is bounded by the window, since acks only cover taken bytes
    w_tx: Option<mpsc::UnboundedSender<Delivery>>,
    paused: bool,
    closed: Option<CloseCause>,
    // the carrier whose window the last events were judged by
    carrying: CarrierId,
}

impl Driver {
    fn can_read_app(&self) -> bool {
        let tx = self.slots[self.core.active().idx()].tx.as_ref();
        !self.paused
            && tx
                .and_then(|t| t.window.as_ref())
                .is_none_or(|w| self.core.unacked_len() < w.limit)
    }

    fn window(&mut self) -> Option<&mut SendWindow> {
        let tx = self.slots[self.core.active().idx()].tx.as_mut()?;
        tx.window.as_mut()
    }

    fn app(&mut self, bytes: Vec<u8>) {
        if self.core.unacked_len() == 0
            && let Some(window) = self.window()
        {
            window.fill(Instant::now());
        }
        self.feed(Ev::App(bytes));
    }

    fn receive(&mut self, c: CarrierId, seg: Vec<u8>) {
        let before = self.core.unacked_len();
        self.feed(Ev::Seg(c, seg));
        let taken = before.saturating_sub(self.core.unacked_len());
        let rtt_us = self.core.status().rtt_us;
        if taken > 0
            && self.core.active() == c
            && let Some(window) = self.window()
        {
            window.acknowledge(Instant::now(), before, taken, rtt_us);
        }
    }

    fn feed(&mut self, ev: Ev) {
        self.run_events(VecDeque::from([ev]));
    }

    fn run_events(&mut self, mut queue: VecDeque<Ev>) {
        loop {
            while let Some(ev) = queue.pop_front() {
                self.core.on(Ev::Tick(Instant::now()), &mut self.acts);
                self.core.on(ev, &mut self.acts);
                self.exec(&mut queue);
            }
            self.pull(&mut queue);
            if queue.is_empty() {
                break;
            }
        }
        // a window that sat out while the other carrier was used starts its sample over
        let on = self.core.active();
        if on != self.carrying {
            self.carrying = on;
            if let Some(window) = self.window() {
                window.restart();
            }
        }
    }

    fn exec(&mut self, queue: &mut VecDeque<Ev>) {
        let mut acts = std::mem::take(&mut self.acts);
        for a in acts.drain(..) {
            match a {
                Act::Send(c, seg) => {
                    let slot = &mut self.slots[c.idx()];
                    if slot.tx.as_ref().is_some_and(|t| !t.control(seg)) {
                        slot.clear();
                        queue.push_back(Ev::CarrierDown(c));
                    }
                }
                Act::Deliver(b) => {
                    if !self.w_tx.as_ref().is_some_and(|w| w.send(b).is_ok()) {
                        self.closed.get_or_insert(CloseCause::AppGone);
                    }
                }
                Act::PauseApp => self.paused = true,
                Act::ResumeApp => self.paused = false,
                Act::DropCarrier(c) => self.slots[c.idx()].clear(),
                Act::Close(r) => {
                    self.closed.get_or_insert(CloseCause::from_reason(r));
                }
            }
        }
        self.acts = acts;
    }

    // the active carrier's budget and what the next data segment takes from it
    fn want(&self) -> Option<(CarrierId, Arc<Semaphore>, u32)> {
        let (c, pending) = self.core.data_pending()?;
        let tx = self.slots[c.idx()].tx.as_ref()?;
        Some((
            c,
            tx.budget.clone(),
            (pending.min(SEG_DATA_MAX) + DATA_HEAD) as u32,
        ))
    }

    // moves data onto the active carrier while its budget has room
    fn pull(&mut self, queue: &mut VecDeque<Ev>) {
        while let Some((c, budget, need)) = self.want() {
            match budget.try_acquire_many_owned(need) {
                Ok(p) => {
                    if !self.send_data(c, p) {
                        queue.push_back(Ev::CarrierDown(c));
                        return;
                    }
                }
                Err(TryAcquireError::NoPermits) => return,
                Err(TryAcquireError::Closed) => {
                    self.slots[c.idx()].clear();
                    queue.push_back(Ev::CarrierDown(c));
                    return;
                }
            }
        }
    }

    // false when the carrier turned out to be gone; its slot is cleared then
    fn send_data(&mut self, c: CarrierId, permit: OwnedSemaphorePermit) -> bool {
        let max = permit.num_permits().saturating_sub(DATA_HEAD);
        let Some(seg) = self.core.next_data(c, max) else {
            return true;
        };
        let slot = &mut self.slots[c.idx()];
        if slot
            .tx
            .as_ref()
            .is_some_and(|t| t.data.send((seg, permit)).is_ok())
        {
            return true;
        }
        slot.clear();
        false
    }

    // budget a waiting pull asked for came free, or the carrier went away while it waited
    fn granted(&mut self, c: CarrierId, permit: Option<OwnedSemaphorePermit>) {
        let mut queue = VecDeque::new();
        let ok = match permit {
            Some(p) => self.send_data(c, p),
            None => {
                self.slots[c.idx()].clear();
                false
            }
        };
        if !ok {
            queue.push_back(Ev::CarrierDown(c));
        }
        self.run_events(queue);
    }

    fn attach(&mut self, id: CarrierId, link: Link, evt: &mpsc::Sender<In>) {
        let had = self.slots[id.idx()].tx.is_some();
        self.slots[id.idx()].clear();
        if had {
            self.feed(Ev::CarrierDown(id));
        }
        let slot = &mut self.slots[id.idx()];
        slot.epoch += 1;
        let epoch = slot.epoch;
        slot.tx = Some(link.tx);
        let evt = evt.clone();
        let mut rx = link.rx;
        slot.reader = Some(tokio::spawn(async move {
            while let Some(seg) = rx.recv().await {
                if evt.send(In::Seg(id, epoch, seg)).await.is_err() {
                    return;
                }
            }
            let _ = evt.send(In::Down(id, epoch)).await;
        }));
        self.feed(Ev::CarrierUp(id));
    }
}

async fn room(
    want: Option<(CarrierId, Arc<Semaphore>, u32)>,
) -> (CarrierId, Option<OwnedSemaphorePermit>) {
    match want {
        Some((c, budget, need)) => (c, budget.acquire_many_owned(need).await.ok()),
        None => std::future::pending().await,
    }
}

async fn write_app(
    mut w: AsyncPairWrite,
    mut rx: mpsc::UnboundedReceiver<Delivery>,
    taken: Arc<Taken>,
) {
    while let Some(b) = rx.recv().await {
        let bytes = b.as_ref();
        if w.write_all(bytes).await.is_err() {
            return;
        }
        taken.bytes.fetch_add(bytes.len() as u64, Ordering::AcqRel);
        let _ = taken.wake.try_send(());
    }
    let _ = w.shutdown().await;
}

async fn wait(deadline: Option<Instant>) {
    match deadline {
        Some(d) => sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

// runs one session until it closes. the app end sees EOF when the session ends for any reason.
pub async fn run(app: AsyncPair, carriers: Carriers, role: PathRole) -> CloseCause {
    let Carriers { mut attach, status } = carriers;
    let (mut app_r, app_w) = app.into_split();
    let (w_tx, w_rx) = mpsc::unbounded_channel();
    let (took_tx, mut took_rx) = mpsc::channel(1);
    let taken = Arc::new(Taken {
        bytes: AtomicU64::new(0),
        wake: took_tx,
    });
    let writer = tokio::spawn(write_app(app_w, w_rx, taken.clone()));
    let (evt_tx, mut evt_rx) = mpsc::channel::<In>(LINK_IN_FRAMES);
    let mut d = Driver {
        core: PathCore::new(role),
        slots: Default::default(),
        acts: Vec::new(),
        w_tx: Some(w_tx),
        paused: false,
        closed: None,
        carrying: CarrierId::Relay,
    };
    let mut buf = vec![0u8; SEG_DATA_MAX];
    let mut attach_open = true;
    let mut eof = false;
    let mut shown = PathStatus::default();

    let cause = loop {
        if let Some(c) = d.closed {
            break c;
        }
        let deadline = d.core.next_deadline();
        let want = d.want();
        tokio::select! {
            a = attach.recv(), if attach_open => match a {
                Some((id, link)) => d.attach(id, link, &evt_tx),
                None => attach_open = false,
            },
            Some(i) = evt_rx.recv() => match i {
                In::Seg(c, epoch, seg) => {
                    if d.slots[c.idx()].epoch == epoch && d.slots[c.idx()].tx.is_some() {
                        d.receive(c, seg);
                    }
                }
                In::Down(c, epoch) => {
                    let slot = &mut d.slots[c.idx()];
                    if slot.epoch == epoch && slot.tx.is_some() {
                        slot.clear();
                        d.feed(Ev::CarrierDown(c));
                    }
                }
            },
            Some(()) = took_rx.recv() => {
                let n = taken.bytes.swap(0, Ordering::AcqRel);
                if n > 0 {
                    d.feed(Ev::Taken(n));
                }
            },
            (c, p) = room(want) => d.granted(c, p),
            r = app_r.read(&mut buf), if !eof && d.can_read_app() => match r {
                Ok(n) if n > 0 => d.app(buf[..n].to_vec()),
                _ => {
                    eof = true;
                    d.feed(Ev::AppEof);
                }
            },
            () = wait(deadline) => d.feed(Ev::Tick(Instant::now())),
        }
        let now = d.core.status();
        if now != shown {
            shown = now;
            status.send_replace(now);
        }
    };

    d.w_tx = None;
    for s in &mut d.slots {
        s.tx = None;
        if let Some(r) = s.reader.take() {
            r.abort();
        }
    }
    let _ = timeout(FLUSH_WAIT, writer).await;
    cause
}

// for callers on plain threads: hands the std end to the runtime and drives the session there
pub fn spawn_session(
    app: PairStream,
    carriers: Carriers,
    role: PathRole,
) -> io::Result<JoinHandle<CloseCause>> {
    app.set_nonblocking(true)?;
    let h = rt::handle()?;
    let _guard = h.enter();
    let app = AsyncPair::from_std(app)?;
    Ok(h.spawn(run(app, carriers, role)))
}

pub fn stream_link<R, W>(mut r: R, mut w: W) -> Link
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (
        link,
        LinkPorts {
            out: mut out_rx,
            inn: in_tx,
        },
    ) = Link::windowed();
    tokio::spawn(async move {
        loop {
            let mut len = [0u8; 4];
            if r.read_exact(&mut len).await.is_err() {
                return;
            }
            let n = u32::from_be_bytes(len) as usize;
            if n == 0 || n > SEG_MAX {
                return;
            }
            let mut seg = vec![0u8; n];
            if r.read_exact(&mut seg).await.is_err() || in_tx.send(seg).await.is_err() {
                return;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(seg) = out_rx.recv().await {
            let mut frame = Vec::with_capacity(4 + seg.len());
            frame.extend_from_slice(&(seg.len() as u32).to_be_bytes());
            frame.extend_from_slice(&seg);
            if w.write_all(&frame).await.is_err() {
                return;
            }
        }
        let _ = w.shutdown().await;
    });
    link
}

// direct carrier: one quic bidi stream, segments length-prefixed
pub fn quic_link(send: quinn::SendStream, recv: quinn::RecvStream) -> Link {
    stream_link(recv, send)
}

pub struct WsPorts {
    pub link: Link,
    pub text_tx: mpsc::UnboundedSender<String>,
    pub text_rx: mpsc::Receiver<String>,
}

// the "t" of a json text frame
pub fn frame_kind(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    Some(v.get("t")?.as_str()?.to_owned())
}

// a cand or path frame over SIGNAL_MAX; only frames that long are parsed to find out
pub fn oversized_signal(text: &str) -> bool {
    text.len() > SIGNAL_MAX && frame_kind(text).is_some_and(|k| k == "cand" || k == "path")
}

// binary messages are path segments; text messages are json signalling on the same socket
pub fn ws_ports<S>(ws: WebSocketStream<S>) -> WsPorts
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (
        link,
        LinkPorts {
            out: mut seg_out_rx,
            inn: seg_in_tx,
        },
    ) = Link::windowed();
    let (txt_out_tx, mut txt_out_rx) = mpsc::unbounded_channel::<String>();
    let (txt_in_tx, txt_in_rx) = mpsc::channel::<String>(TEXT_QUEUE);
    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _done = done_tx;
        while let Some(m) = stream.next().await {
            match m {
                Ok(Message::Binary(b)) => {
                    if b.len() > SEG_MAX || seg_in_tx.send(b.into()).await.is_err() {
                        return;
                    }
                }
                Ok(Message::Text(t)) => {
                    if !oversized_signal(t.as_str()) {
                        let _ = txt_in_tx.try_send(t.as_str().to_owned());
                    }
                }
                Ok(Message::Close(_)) | Err(_) => return,
                Ok(_) => {}
            }
        }
    });
    tokio::spawn(async move {
        let mut ping = interval_at(tokio::time::Instant::now() + WS_PING_EVERY, WS_PING_EVERY);
        let mut text_open = true;
        loop {
            let m = tokio::select! {
                s = seg_out_rx.recv() => match s {
                    Some(s) => Message::binary(s),
                    None => break,
                },
                t = txt_out_rx.recv(), if text_open => match t {
                    Some(t) => Message::text(t),
                    None => {
                        text_open = false;
                        continue;
                    }
                },
                _ = ping.tick() => Message::Ping(Vec::<u8>::new().into()),
                _ = &mut done_rx => break,
            };
            if sink.send(m).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    WsPorts {
        link,
        text_tx: txt_out_tx,
        text_rx: txt_in_rx,
    }
}

#[derive(Debug)]
pub enum WsError {
    // the upgrade was refused with this http status (401, 402, 421, ...)
    Status(u16),
    // a 429 whose body says `too_many_sessions`; any other 429 is a rate limit, which passes
    Full,
    Timeout,
    Other(String),
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WsError::Status(s) => write!(f, "server refused the connection (HTTP {s})"),
            WsError::Full => f.write_str("the server has no room for one more session"),
            WsError::Timeout => write!(f, "connecting timed out"),
            WsError::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for WsError {}

fn refused(resp: &tungstenite::http::Response<Option<Vec<u8>>>) -> WsError {
    let status = resp.status().as_u16();
    let code = || {
        let text = std::str::from_utf8(resp.body().as_deref()?).ok()?;
        let json = text.get(text.find('{')?..=text.rfind('}')?)?;
        let v: serde_json::Value = serde_json::from_str(json).ok()?;
        Some(v.get("error")?.as_str()? == "too_many_sessions")
    };
    if status == 429 && code() == Some(true) {
        WsError::Full
    } else {
        WsError::Status(status)
    }
}

// url is ws:// or wss://; the machine token goes in the bearer header of the upgrade request
pub async fn ws_connect(url: &str, bearer: &str) -> Result<WsPorts, WsError> {
    let mut req = url
        .into_client_request()
        .map_err(|e| WsError::Other(e.to_string()))?;
    let auth = HeaderValue::from_str(&format!("Bearer {bearer}"))
        .map_err(|_| WsError::Other("token contains invalid characters".into()))?;
    req.headers_mut().insert(AUTHORIZATION, auth);
    let connect = tokio_tungstenite::connect_async_with_config(req, None, true);
    match timeout(WS_CONNECT_TIMEOUT, connect).await {
        Err(_) => Err(WsError::Timeout),
        Ok(Err(tungstenite::Error::Http(resp))) => Err(refused(&resp)),
        Ok(Err(e)) => Err(WsError::Other(e.to_string())),
        Ok(Ok((ws, _))) => Ok(ws_ports(ws)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::path::{CarrierId::*, PathRole, UNACKED_CAP};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const WAIT: Duration = Duration::from_secs(20);

    #[test]
    fn only_a_429_that_says_too_many_sessions_means_a_full_project() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", l.local_addr().unwrap());
        let ask = |status: u16, body: &str| {
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            std::thread::scope(|sc| {
                sc.spawn(|| {
                    let (mut s, _) = l.accept().unwrap();
                    let mut req = Vec::new();
                    let mut b = [0u8; 1024];
                    while !req.ends_with(b"\r\n\r\n") {
                        let n = s.read(&mut b).unwrap();
                        req.extend_from_slice(&b[..n]);
                    }
                    s.write_all(reply.as_bytes()).unwrap();
                });
                match crate::cloud::rt::block_on(ws_connect(&url, "t")).unwrap() {
                    Err(e) => e,
                    Ok(_) => panic!("the upgrade was refused"),
                }
            })
        };
        let full = r#"{"error":"too_many_sessions","message":"too many open sessions"}"#;
        assert!(matches!(ask(429, full), WsError::Full));
        for (status, body) in [
            (
                429,
                r#"{"error":"rate_limited","message":"too_many_sessions"}"#,
            ),
            (
                429,
                "<html><body><h1>429 Too Many Requests</h1></body></html>",
            ),
            (429, ""),
            (503, full),
        ] {
            assert!(
                matches!(ask(status, body), WsError::Status(s) if s == status),
                "{status} {body}"
            );
        }
    }

    #[test]
    fn the_window_tracks_delivery_without_treating_queue_delay_as_distance() {
        let mut w = SendWindow::new();
        let now = Instant::now();
        w.acknowledge(now, UNACKED_CAP, SEG_DATA_MAX, Some(40_000));
        w.acknowledge(
            now + Duration::from_millis(100),
            UNACKED_CAP,
            9 * SEG_DATA_MAX,
            Some(2_300_000),
        );
        assert!((8 * SEG_DATA_MAX..=10 * SEG_DATA_MAX).contains(&w.limit));
        w.acknowledge(
            now + Duration::from_millis(150),
            UNACKED_CAP + 1,
            UNACKED_CAP,
            Some(40_000),
        );
        assert_eq!(w.limit, UNACKED_CAP);
        w.acknowledge(now + Duration::from_secs(2), UNACKED_CAP, 1, Some(40_000));
        assert_eq!(w.limit, 4 * SEG_DATA_MAX);
    }

    // a window that has grown to `limit` over a fast link, with its sample just closed at `now`
    fn grown(now: Instant, limit: usize) -> SendWindow {
        let mut w = SendWindow::new();
        w.limit = limit;
        w.base_rtt = Some(Duration::from_millis(40));
        w.since = Some(now);
        w
    }

    #[test]
    fn a_sample_the_app_limited_never_shrinks_the_window() {
        let now = Instant::now();
        let mut w = grown(now, 4 << 20);
        for i in 1..=50 {
            let at = now + Duration::from_millis(100 * i);
            w.acknowledge(at, 2 << 10, 1 << 10, Some(40_000));
        }
        assert_eq!(w.limit, 4 << 20);
        // the same rate with the window full is the link itself
        let at = now + Duration::from_millis(5_100);
        w.acknowledge(at, 4 << 20, 1 << 10, Some(40_000));
        assert_eq!(w.limit, 4 * SEG_DATA_MAX);
    }

    #[test]
    fn an_app_limited_sample_still_grows_the_window() {
        let now = Instant::now();
        let mut w = grown(now, 8 * SEG_DATA_MAX);
        let at = now + Duration::from_millis(100);
        w.acknowledge(at, 4 << 10, 8 << 20, Some(40_000));
        assert!(w.limit > 4 << 20, "{}", w.limit);
    }

    #[test]
    fn an_idle_gap_restarts_the_sample_instead_of_counting_against_the_link() {
        let now = Instant::now();
        let mut w = grown(now, 4 << 20);
        w.acknowledge(now + Duration::from_millis(10), 4 << 20, 4 << 20, None);
        let later = now + Duration::from_secs(30);
        w.fill(later);
        // the burst fills the window, and its first ack only starts the clock
        let first = later + Duration::from_millis(40);
        w.acknowledge(first, 4 << 20, SEG_DATA_MAX, None);
        assert_eq!(w.limit, 4 << 20);
        let next = first + Duration::from_millis(50);
        w.acknowledge(next, 4 << 20, 4 << 20, None);
        assert!(w.limit >= 4 << 20, "{}", w.limit);
    }

    #[test]
    fn a_pipe_that_drains_for_a_moment_keeps_its_sample() {
        let now = Instant::now();
        let mut w = grown(now, 4 << 20);
        w.acknowledge(now + Duration::from_millis(10), 64 << 10, 64 << 10, None);
        w.fill(now + Duration::from_millis(11));
        assert_eq!(w.since, Some(now));
        assert_eq!(w.delivered, 64 << 10);
    }

    #[test]
    fn a_sample_covers_at_least_a_round_trip() {
        let now = Instant::now();
        let mut w = grown(now, 8 * SEG_DATA_MAX);
        w.base_rtt = Some(Duration::from_millis(200));
        let at = now + Duration::from_millis(100);
        w.acknowledge(at, 8 * SEG_DATA_MAX, SEG_DATA_MAX, None);
        assert_eq!(w.limit, 8 * SEG_DATA_MAX);
        assert_eq!(w.since, Some(now));
    }

    // a stream carrier, which is what a quic one is, takes a window from the app and then waits for acks
    #[tokio::test(flavor = "current_thread")]
    async fn a_stream_carrier_holds_only_a_window_in_flight() {
        use crate::cloud::path::{Seg, parse};
        let (handle, carriers) = channel();
        let (drv, app) = async_pair();
        let driver = tokio::spawn(run(drv, carriers, PathRole::Guest));
        let (near, far) = tokio::io::duplex(1 << 20);
        let (near_r, near_w) = tokio::io::split(near);
        handle.attach(Relay, stream_link(near_r, near_w));
        let (_app_r, mut app_w) = app.into_split();
        let taken = Arc::new(AtomicUsize::new(0));
        let writer = tokio::spawn({
            let taken = taken.clone();
            async move {
                let part = pattern(SEG_DATA_MAX);
                while app_w.write_all(&part).await.is_ok() {
                    taken.fetch_add(part.len(), Ordering::Relaxed);
                }
            }
        });

        let (mut far_r, mut far_w) = tokio::io::split(far);
        let limit = SendWindow::new().limit;
        let mut sent = 0;
        loop {
            let mut len = [0u8; 4];
            let quiet = Duration::from_millis(if sent < limit { 20_000 } else { 500 });
            let Ok(n) = timeout(quiet, far_r.read_exact(&mut len)).await else {
                break;
            };
            n.unwrap();
            let mut seg = vec![0; u32::from_be_bytes(len) as usize];
            far_r.read_exact(&mut seg).await.unwrap();
            match parse(&seg) {
                Some(Seg::Sync(_)) => {
                    let answer = Seg::Sync(0).encode();
                    far_w
                        .write_all(&(answer.len() as u32).to_be_bytes())
                        .await
                        .unwrap();
                    far_w.write_all(&answer).await.unwrap();
                }
                Some(Seg::Data { bytes, .. }) => sent += bytes.len(),
                _ => {}
            }
        }
        assert!(
            (limit..limit + SEG_DATA_MAX).contains(&sent),
            "{sent} bytes in flight"
        );
        // the app is held up too, once what the system buffers for it is full
        let held = taken.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(taken.load(Ordering::Relaxed), held);
        assert!(!writer.is_finished());
        writer.abort();
        driver.abort();
    }

    fn pattern(n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        getrandom::fill(&mut v).unwrap();
        v
    }

    // forwards both ways until `kill_after` guest-to-host bytes pass, then drops everything in flight
    fn mem_carrier(kill_after: Option<usize>, killed: Arc<AtomicBool>) -> (Link, Link) {
        let (
            a_link,
            LinkPorts {
                out: mut a_out_rx,
                inn: a_in_tx,
            },
        ) = Link::open();
        let (
            b_link,
            LinkPorts {
                out: mut b_out_rx,
                inn: b_in_tx,
            },
        ) = Link::open();
        tokio::spawn(async move {
            let mut moved = 0usize;
            loop {
                tokio::select! {
                    m = a_out_rx.recv() => {
                        let Some(m) = m else { break };
                        moved += m.len();
                        if kill_after.is_some_and(|k| moved > k) || b_in_tx.send(m).await.is_err() {
                            break;
                        }
                    }
                    m = b_out_rx.recv() => {
                        let Some(m) = m else { break };
                        if a_in_tx.send(m).await.is_err() {
                            break;
                        }
                    }
                }
            }
            killed.store(true, Ordering::SeqCst);
        });
        (a_link, b_link)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn link_budgets_data_by_bytes_lets_control_pass_and_bounds_frames_in() {
        use crate::cloud::path::Seg;
        let (mut link, mut ports) = Link::open();
        let mut queued = 0;
        while queued + SEG_MAX <= LINK_OUT_BYTES {
            link.tx.send(vec![0; SEG_MAX]).await.unwrap();
            queued += SEG_MAX;
        }
        {
            let late = link.tx.send(vec![7; SEG_MAX]);
            tokio::pin!(late);
            assert!(
                timeout(Duration::from_millis(100), &mut late)
                    .await
                    .is_err(),
                "a full budget makes data wait"
            );
            assert!(link.tx.control(Seg::Ack(1).encode()));
            assert!(link.tx.control(Seg::Ping(5).encode()));
            assert!(link.tx.control(Seg::Ack(2).encode()));
            assert_eq!(
                ports.out.recv().await.unwrap(),
                Seg::Ack(2).encode(),
                "control first, newest ack only"
            );
            assert_eq!(ports.out.recv().await.unwrap(), Seg::Ping(5).encode());
            assert_eq!(ports.out.recv().await.unwrap(), vec![0; SEG_MAX]);
            timeout(WAIT, late).await.unwrap().unwrap();
        }

        for _ in 0..LINK_IN_FRAMES {
            ports.inn.try_send(vec![1]).unwrap();
        }
        assert!(matches!(
            ports.inn.try_send(vec![1]),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        let inn = ports.inn.clone();
        let mut waiting = tokio::spawn(async move { inn.send(vec![2]).await.is_ok() });
        assert!(
            timeout(Duration::from_millis(100), &mut waiting)
                .await
                .is_err()
        );
        assert_eq!(link.rx.recv().await.unwrap(), vec![1]);
        assert!(timeout(WAIT, waiting).await.unwrap().unwrap());

        drop(ports);
        assert!(link.tx.is_closed());
        assert!(!link.tx.control(Seg::Ack(3).encode()));
        assert!(link.tx.send(vec![1]).await.is_err());
    }

    // naps `nap` after every `burst` bytes and stalls while `hold` is set
    fn slow_carrier(
        burst: usize,
        nap: Duration,
        hold: Arc<AtomicBool>,
        dead: Arc<AtomicBool>,
    ) -> (Link, Link, [JoinHandle<()>; 2]) {
        async fn pipe(
            mut from: SegRx,
            to: Segs,
            burst: usize,
            nap: Duration,
            hold: Arc<AtomicBool>,
            dead: Arc<AtomicBool>,
        ) {
            let mut since = 0;
            while let Some(seg) = from.recv().await {
                while hold.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                since += seg.len();
                if since >= burst {
                    since = 0;
                    tokio::time::sleep(nap).await;
                }
                if to.send(seg).await.is_err() {
                    break;
                }
            }
            dead.store(true, Ordering::SeqCst);
        }
        let (
            a,
            LinkPorts {
                out: a_out,
                inn: a_in,
            },
        ) = Link::open();
        let (
            b,
            LinkPorts {
                out: b_out,
                inn: b_in,
            },
        ) = Link::open();
        let ab = tokio::spawn(pipe(a_out, b_in, burst, nap, hold.clone(), dead.clone()));
        let ba = tokio::spawn(pipe(b_out, a_in, burst, nap, hold, dead));
        (a, b, [ab, ba])
    }

    // writes `data` in `chunk`-byte writes and records how far it ever ran ahead of what the reader took
    async fn send_all(
        mut w: AsyncPairWrite,
        data: Vec<u8>,
        chunk: usize,
        written: Arc<AtomicUsize>,
        read: Arc<AtomicUsize>,
    ) -> (AsyncPairWrite, usize) {
        let mut ahead = 0;
        for mut c in data.chunks(chunk) {
            // a carrier can stall halfway through a large write
            while !c.is_empty() {
                let sent = w.write(c).await.unwrap();
                assert!(sent > 0);
                let n = written.fetch_add(sent, Ordering::SeqCst) + sent;
                ahead = ahead.max(n.saturating_sub(read.load(Ordering::SeqCst)));
                c = &c[sent..];
            }
        }
        (w, ahead)
    }

    async fn recv_all(
        mut r: crate::sys::ipc::AsyncPairRead,
        len: usize,
        chunk: usize,
        read: Arc<AtomicUsize>,
    ) -> Vec<u8> {
        let mut got = Vec::with_capacity(len);
        let mut buf = vec![0u8; chunk];
        while got.len() < len {
            let n = r.read(&mut buf).await.unwrap();
            assert!(n > 0, "eof after {} of {len} bytes", got.len());
            got.extend_from_slice(&buf[..n]);
            read.fetch_add(n, Ordering::SeqCst);
        }
        got
    }

    // the most that may sit between writer and reader: the window, one app read and buffer slack
    const AHEAD_MAX: usize = UNACKED_CAP + (4 << 20);
    const BIG: Duration = Duration::from_secs(90);

    #[tokio::test(flavor = "current_thread")]
    async fn a_throttled_carrier_moves_more_than_a_window_each_way_without_being_dropped() {
        let p = pair();
        let (hold, dead) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (g, h, _tasks) = slow_carrier(
            256 << 10,
            Duration::from_millis(1),
            hold.clone(),
            dead.clone(),
        );
        p.guest.attach(Relay, g);
        p.host.attach(Relay, h);

        let n = UNACKED_CAP + (4 << 20);
        let (up, down) = (pattern(n), pattern(n));
        let (g_r, g_w) = p.app_g.into_split();
        let (h_r, h_w) = p.app_h.into_split();
        let counters = || (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let ((up_w, up_r), (down_w, down_r)) = (counters(), counters());
        // guest to host: short writes, full-size reads; host to guest: big writes, short reads
        let send_up = tokio::spawn(send_all(g_w, up.clone(), 1000, up_w, up_r.clone()));
        let send_down = tokio::spawn(send_all(h_w, down.clone(), 1 << 20, down_w, down_r.clone()));
        let recv_up = tokio::spawn(recv_all(h_r, n, 1 << 20, up_r));
        let recv_down = tokio::spawn(recv_all(g_r, n, 777, down_r.clone()));

        // one long stall partway through
        timeout(BIG, async {
            while down_r.load(Ordering::SeqCst) < 4 << 20 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        hold.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
        hold.store(false, Ordering::SeqCst);

        let ((_g_w, up_ahead), (_h_w, down_ahead)) = timeout(BIG, async {
            (send_up.await.unwrap(), send_down.await.unwrap())
        })
        .await
        .unwrap();
        let (got_up, got_down) = timeout(BIG, async {
            (recv_up.await.unwrap(), recv_down.await.unwrap())
        })
        .await
        .unwrap();
        assert!(got_up == up, "guest-to-host stream differs");
        assert!(got_down == down, "host-to-guest stream differs");
        assert!(!dead.load(Ordering::SeqCst), "the carrier was dropped");
        assert!(p.guest.status().relay_up && p.host.status().relay_up);
        assert!(up_ahead <= AHEAD_MAX, "guest ran {up_ahead} bytes ahead");
        assert!(down_ahead <= AHEAD_MAX, "host ran {down_ahead} bytes ahead");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_app_that_stops_reading_does_not_stop_the_session_answering_pings() {
        let p = pair();
        let dead = Arc::new(AtomicBool::new(false));
        let (g, h, _tasks) = slow_carrier(
            usize::MAX,
            Duration::ZERO,
            Arc::new(AtomicBool::new(false)),
            dead.clone(),
        );
        p.guest.attach(Direct, g);
        p.host.attach(Direct, h);
        wait_via(&p.guest, Some(Direct)).await;

        let n = UNACKED_CAP + (2 << 20);
        let down = pattern(n);
        let (g_r, _g_w) = p.app_g.into_split();
        let (_h_r, h_w) = p.app_h.into_split();
        let (written, read) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let send_down = tokio::spawn(send_all(
            h_w,
            down.clone(),
            1 << 20,
            written.clone(),
            read.clone(),
        ));
        // the guest app reads nothing for twice the direct carrier's missed-pong limit
        tokio::time::sleep(crate::cloud::path::PING_DIRECT * crate::cloud::path::MISSED_PONGS * 2)
            .await;
        assert!(
            !dead.load(Ordering::SeqCst),
            "the carrier was dropped while the app was not reading"
        );
        assert_eq!(p.guest.status().via, Some(Direct));
        let ahead = written.load(Ordering::SeqCst);
        assert!(
            ahead <= AHEAD_MAX,
            "the sender ran {ahead} bytes ahead of a reader that took nothing"
        );
        assert!(
            ahead >= UNACKED_CAP / 2,
            "the window filled ({ahead} bytes)"
        );

        let got = timeout(BIG, recv_all(g_r, n, 1 << 16, read)).await.unwrap();
        assert!(got == down);
        timeout(BIG, send_down).await.unwrap().unwrap();
        assert!(!dead.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_drop_with_a_full_window_resumes_on_a_new_carrier_paced_by_its_budget() {
        let p = pair();
        let hold = Arc::new(AtomicBool::new(false));
        let (g1, h1, first) = slow_carrier(
            256 << 10,
            Duration::from_millis(1),
            hold.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        p.guest.attach(Relay, g1);
        p.host.attach(Relay, h1);

        let n = UNACKED_CAP * 2;
        let down = pattern(n);
        let (g_r, _g_w) = p.app_g.into_split();
        let (_h_r, h_w) = p.app_h.into_split();
        let (written, read) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let send_down = tokio::spawn(send_all(
            h_w,
            down.clone(),
            1 << 20,
            written.clone(),
            read.clone(),
        ));
        let recv_down = tokio::spawn(recv_all(g_r, n, 1 << 16, read.clone()));

        // stall the carrier until the host has a full window outstanding, then cut it
        timeout(BIG, async {
            while read.load(Ordering::SeqCst) < 1 << 20 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        hold.store(true, Ordering::SeqCst);
        let mut last = 0;
        timeout(BIG, async {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let now = written.load(Ordering::SeqCst);
                if now == last {
                    return;
                }
                last = now;
            }
        })
        .await
        .unwrap();
        let outstanding = written.load(Ordering::SeqCst) - read.load(Ordering::SeqCst);
        assert!(
            outstanding >= UNACKED_CAP - (1 << 20),
            "only {outstanding} bytes were outstanding"
        );
        for t in first {
            t.abort();
        }

        let dead = Arc::new(AtomicBool::new(false));
        let (g2, h2, _second) = slow_carrier(
            256 << 10,
            Duration::from_millis(1),
            Arc::new(AtomicBool::new(false)),
            dead.clone(),
        );
        p.guest.attach(Relay, g2);
        p.host.attach(Relay, h2);

        let got = timeout(BIG, recv_down).await.unwrap().unwrap();
        assert!(got == down, "the stream differs after the resume");
        let (_h_w, ahead) = timeout(BIG, send_down).await.unwrap().unwrap();
        assert!(ahead <= AHEAD_MAX, "the host ran {ahead} bytes ahead");
        assert!(
            !dead.load(Ordering::SeqCst),
            "the replay overflowed the new carrier"
        );
        assert_eq!(p.guest.status().via, Some(Relay));
    }

    async fn wait_via(h: &PathHandle, want: Option<CarrierId>) {
        let mut w = h.watch();
        timeout(WAIT, async {
            loop {
                if w.borrow().via == want {
                    return;
                }
                if w.changed().await.is_err() {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("path never reached via {want:?}, now {:?}", h.status()));
        assert_eq!(h.status().via, want);
    }

    fn async_pair() -> (AsyncPair, AsyncPair) {
        let (a, b) = crate::sys::ipc::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        (
            AsyncPair::from_std(a).unwrap(),
            AsyncPair::from_std(b).unwrap(),
        )
    }

    struct Pair {
        guest: PathHandle,
        host: PathHandle,
        app_g: AsyncPair,
        app_h: AsyncPair,
        jg: JoinHandle<CloseCause>,
        jh: JoinHandle<CloseCause>,
    }

    fn pair() -> Pair {
        let (guest, cg) = channel();
        let (host, ch) = channel();
        let (drv_g, app_g) = async_pair();
        let (drv_h, app_h) = async_pair();
        Pair {
            guest,
            host,
            app_g,
            app_h,
            jg: tokio::spawn(run(drv_g, cg, PathRole::Guest)),
            jh: tokio::spawn(run(drv_h, ch, PathRole::Host)),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn killing_direct_mid_transfer_falls_back_to_relay_and_direct_returns() {
        let p = pair();
        let relay_dead = Arc::new(AtomicBool::new(false));
        let (rg, rh) = mem_carrier(None, relay_dead.clone());
        p.guest.attach(Relay, rg);
        p.host.attach(Relay, rh);
        let direct_dead = Arc::new(AtomicBool::new(false));
        let (dg, dh) = mem_carrier(Some(1536 * 1024), direct_dead.clone());
        p.guest.attach(Direct, dg);
        p.host.attach(Direct, dh);
        wait_via(&p.guest, Some(Direct)).await;

        let up = pattern(4 << 20);
        let down = pattern(1 << 20);
        let (mut g_r, mut g_w) = p.app_g.into_split();
        let (mut h_r, mut h_w) = p.app_h.into_split();
        let (up_tx, down_tx) = (up.clone(), down.clone());
        let send_up = tokio::spawn(async move {
            g_w.write_all(&up_tx).await.unwrap();
            g_w
        });
        let send_down = tokio::spawn(async move {
            h_w.write_all(&down_tx).await.unwrap();
            h_w
        });
        let (up_len, down_len) = (up.len(), down.len());
        let recv_up = tokio::spawn(async move {
            let mut b = vec![0u8; up_len];
            h_r.read_exact(&mut b).await.unwrap();
            (b, h_r)
        });
        let recv_down = tokio::spawn(async move {
            let mut b = vec![0u8; down_len];
            g_r.read_exact(&mut b).await.unwrap();
            (b, g_r)
        });
        let (mut g_w, mut h_w) = timeout(WAIT, async {
            (send_up.await.unwrap(), send_down.await.unwrap())
        })
        .await
        .unwrap();
        let ((got_up, _h_r), (got_down, _g_r)) = timeout(WAIT, async {
            (recv_up.await.unwrap(), recv_down.await.unwrap())
        })
        .await
        .unwrap();
        assert!(got_up == up, "guest-to-host stream differs");
        assert!(got_down == down, "host-to-guest stream differs");
        assert!(
            direct_dead.load(Ordering::SeqCst),
            "direct was never killed"
        );
        assert!(!relay_dead.load(Ordering::SeqCst));
        wait_via(&p.guest, Some(Relay)).await;

        let (dg, dh) = mem_carrier(None, Arc::new(AtomicBool::new(false)));
        p.guest.attach(Direct, dg);
        p.host.attach(Direct, dh);
        wait_via(&p.guest, Some(Direct)).await;

        g_w.shutdown().await.unwrap();
        h_w.shutdown().await.unwrap();
        assert_eq!(
            timeout(WAIT, p.jg).await.unwrap().unwrap(),
            CloseCause::Normal
        );
        assert_eq!(
            timeout(WAIT, p.jh).await.unwrap().unwrap(),
            CloseCause::Normal
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn length_prefixed_stream_carrier_moves_data_both_ways() {
        let p = pair();
        let (a, b) = tokio::io::duplex(1 << 20);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        p.guest.attach(Relay, stream_link(ar, aw));
        p.host.attach(Relay, stream_link(br, bw));

        let up = pattern(900_000);
        let down = pattern(300_000);
        let (mut g_r, mut g_w) = p.app_g.into_split();
        let (mut h_r, mut h_w) = p.app_h.into_split();
        let (up_tx, down_tx) = (up.clone(), down.clone());
        // the write halves come back so neither side reaches eof, and closes the session, mid-transfer
        let send_up = tokio::spawn(async move {
            g_w.write_all(&up_tx).await.unwrap();
            g_w
        });
        let send_down = tokio::spawn(async move {
            h_w.write_all(&down_tx).await.unwrap();
            h_w
        });
        let mut got_up = vec![0u8; up.len()];
        let mut got_down = vec![0u8; down.len()];
        let (mut g_w, _h_w) = timeout(WAIT, async {
            h_r.read_exact(&mut got_up).await.unwrap();
            g_r.read_exact(&mut got_down).await.unwrap();
            (send_up.await.unwrap(), send_down.await.unwrap())
        })
        .await
        .unwrap();
        assert!(got_up == up);
        assert!(got_down == down);
        // closing is symmetric: both ends see eof once either app side is done
        g_w.shutdown().await.unwrap();
        assert_eq!(
            timeout(WAIT, p.jg).await.unwrap().unwrap(),
            CloseCause::Normal
        );
        assert_eq!(
            timeout(WAIT, p.jh).await.unwrap().unwrap(),
            CloseCause::Normal
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn app_eof_with_nothing_pending_closes_the_session_at_once() {
        let (_h, c) = channel();
        let (drv, app) = async_pair();
        let j = tokio::spawn(run(drv, c, PathRole::Guest));
        drop(app);
        assert_eq!(timeout(WAIT, j).await.unwrap().unwrap(), CloseCause::Normal);
    }
}
