// the caller's side of a peer session: requests and their replies, attached job output with credit, pulled bodies

use super::PeerError;
use super::session::{Conn, Inbound, PeerHello, Session};
use crate::crypto::trust::PeerKey;
use crate::net::conn::CloseReason;
use crate::proto::{
    Body, Bytes, CHUNK_MAX, Msg, RANGE_UNIT, ReqId,
    peer::{
        ExitInfo, INPUT_MAX, Inv, JobEvent, JobId, JobState, JobView, ObjId, Offer, PeerErr,
        PeerMsg, PeerOp, PeerReply, Sig, SpawnReq, Stream,
    },
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, unbounded};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// chunks of one pulled body waiting for its reader; a slow reader holds the session back, not memory. a whole
// range fits, so a range fetched ahead while an earlier one is read never stalls the session that carries both
const PULL_QUEUE: usize = (RANGE_UNIT as usize).div_ceil(CHUNK_MAX) + 2;
const REATTACH_TRIES: u32 = 3;
const REATTACH_GAP: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// how a client gets a live session to its target: the cached one, or a new dial
pub trait Dial: Send + Sync {
    fn session(&self, to: &PeerKey) -> Result<Arc<Caller>, PeerError>;
}

enum JobItem {
    Out {
        stream: Stream,
        off: u64,
        data: Vec<u8>,
    },
    Event(JobEvent),
    Lost,
}

struct JobSink {
    tx: Sender<JobItem>,
    // output bytes the target may still send before it needs more credit
    credit: u64,
    token: u64,
}

enum Part {
    Chunk { off: u64, last: bool, data: Vec<u8> },
    Lost,
}

pub(crate) enum Fail {
    Lost,
    Timeout,
}

// one established session from the caller's side and the thread that sorts what the target sends
pub struct Caller {
    conn: Arc<Conn>,
    hello: PeerHello,
    next: AtomicU32,
    pending: Mutex<HashMap<ReqId, Sender<Result<PeerReply, PeerErr>>>>,
    jobs: Mutex<HashMap<JobId, JobSink>>,
    pulls: Mutex<HashMap<ReqId, Sender<Part>>>,
    lost: AtomicBool,
    tokens: AtomicU64,
    used: Mutex<Instant>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn job_of(e: &JobEvent) -> JobId {
    match e {
        JobEvent::Started { job, .. }
        | JobEvent::Exited { job, .. }
        | JobEvent::Refused { job, .. } => *job,
    }
}

impl Caller {
    pub(crate) fn start(sess: Session, hello: PeerHello) -> Result<Arc<Caller>, PeerError> {
        let Session { conn, inbox } = sess;
        let c = Arc::new(Caller {
            conn,
            hello,
            next: AtomicU32::new(1),
            pending: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            pulls: Mutex::new(HashMap::new()),
            lost: AtomicBool::new(false),
            tokens: AtomicU64::new(1),
            used: Mutex::new(Instant::now()),
            thread: Mutex::new(None),
        });
        let me = c.clone();
        let h = thread::Builder::new()
            .name("proj-peer-call".into())
            .spawn(move || me.run(inbox))
            .map_err(|e| {
                c.conn.close(CloseReason::Local);
                PeerError::Offline(e.to_string())
            })?;
        *lock(&c.thread) = Some(h);
        Ok(c)
    }

    pub(crate) fn conn(&self) -> &Arc<Conn> {
        &self.conn
    }

    pub fn hello(&self) -> &PeerHello {
        &self.hello
    }

    pub fn is_live(&self) -> bool {
        !self.lost.load(Ordering::Acquire) && !self.conn.is_closed()
    }

    pub(crate) fn close(&self) {
        self.conn.close(CloseReason::Local);
    }

    pub(crate) fn join(&self) {
        if let Some(h) = lock(&self.thread).take()
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
        self.conn.join();
    }

    // how long nothing has been asked of a session that has nothing in flight
    pub(crate) fn idle_for(&self, now: Instant) -> Option<Duration> {
        let busy = !lock(&self.pending).is_empty()
            || !lock(&self.jobs).is_empty()
            || !lock(&self.pulls).is_empty();
        (!busy).then(|| now.saturating_duration_since(*lock(&self.used)))
    }

    fn issued(&self, id: ReqId) -> bool {
        id != 0 && id < self.next.load(Ordering::Acquire)
    }

    fn run(self: Arc<Self>, inbox: Receiver<Inbound>) {
        for m in inbox.iter() {
            let bad = match m {
                Inbound::Closed(_) => break,
                Inbound::Msg(Msg::Peer(p)) => self.route(p),
                Inbound::Msg(_) => Some("a message outside the peer protocol"),
                Inbound::Chunk {
                    id,
                    off,
                    last,
                    data,
                } => self.chunk(id, off, last, data),
            };
            if let Some(w) = bad {
                self.conn.close(CloseReason::Protocol(w));
                break;
            }
        }
        drop(inbox);
        self.lost.store(true, Ordering::Release);
        lock(&self.pending).clear();
        for (_, s) in lock(&self.jobs).drain() {
            let _ = s.tx.send(JobItem::Lost);
        }
        for (_, s) in lock(&self.pulls).drain() {
            let _ = s.try_send(Part::Lost);
        }
    }

    fn route(&self, p: PeerMsg) -> Option<&'static str> {
        if let Err(e) = p.validate() {
            return Some(e);
        }
        match p {
            PeerMsg::Resp { id, res } => {
                match lock(&self.pending).remove(&id) {
                    Some(tx) => {
                        let _ = tx.send(res);
                    }
                    None if self.issued(id) => {}
                    None => return Some("a reply to no request"),
                }
                None
            }
            PeerMsg::Out {
                job,
                stream,
                off,
                data,
            } => {
                let mut jobs = lock(&self.jobs);
                if let Some(s) = jobs.get_mut(&job) {
                    let n = data.0.len() as u64;
                    if n > s.credit {
                        return Some("output past the credit");
                    }
                    s.credit -= n;
                    let _ = s.tx.send(JobItem::Out {
                        stream,
                        off,
                        data: data.0,
                    });
                }
                None
            }
            PeerMsg::Event(e) => {
                if let Some(s) = lock(&self.jobs).get(&job_of(&e)) {
                    let _ = s.tx.send(JobItem::Event(e));
                }
                None
            }
            PeerMsg::Hello { .. } => Some("a second hello"),
            PeerMsg::Req { .. } | PeerMsg::Credit { .. } => Some("a request sent to the caller"),
        }
    }

    fn chunk(&self, id: ReqId, off: u64, last: bool, data: Vec<u8>) -> Option<&'static str> {
        if !self.issued(id) {
            return Some("a body chunk for no request");
        }
        let tx = {
            let mut pulls = lock(&self.pulls);
            if last {
                pulls.remove(&id)
            } else {
                pulls.get(&id).cloned()
            }
        };
        if let Some(tx) = tx {
            let _ = tx.send(Part::Chunk { off, last, data });
        }
        None
    }

    fn touch(&self) {
        *lock(&self.used) = Instant::now();
    }

    // `before` runs with the request id before the request leaves, so nothing it registers can be missed
    pub(crate) fn request(
        &self,
        op: PeerOp,
        wait: Duration,
        before: impl FnOnce(ReqId),
    ) -> Result<Result<PeerReply, PeerErr>, Fail> {
        let id = self.next.fetch_add(1, Ordering::AcqRel);
        let (tx, rx) = bounded(1);
        lock(&self.pending).insert(id, tx);
        before(id);
        self.touch();
        if !self.is_live() || !self.conn.send(Msg::Peer(PeerMsg::Req { id, op })) {
            lock(&self.pending).remove(&id);
            return Err(Fail::Lost);
        }
        let r = match rx.recv_timeout(wait) {
            Ok(r) => Ok(r),
            Err(RecvTimeoutError::Disconnected) => Err(Fail::Lost),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                Err(Fail::Timeout)
            }
        };
        self.touch();
        r
    }

    // a request whose reply nobody waits for
    fn tell(&self, op: PeerOp) {
        let id = self.next.fetch_add(1, Ordering::AcqRel);
        let _ = self.conn.send(Msg::Peer(PeerMsg::Req { id, op }));
    }

    fn credit(&self, job: JobId, bytes: u32) {
        if let Some(s) = lock(&self.jobs).get_mut(&job) {
            s.credit += u64::from(bytes);
        }
        let _ = self.conn.send(Msg::Peer(PeerMsg::Credit { job, bytes }));
    }

    fn add_job(&self, job: JobId, tx: Sender<JobItem>, credit: u32) -> Option<u64> {
        let token = self.tokens.fetch_add(1, Ordering::Relaxed);
        lock(&self.jobs).insert(
            job,
            JobSink {
                tx,
                credit: credit.into(),
                token,
            },
        );
        if !self.is_live() {
            lock(&self.jobs).remove(&job);
            return None;
        }
        Some(token)
    }

    fn drop_job(&self, job: JobId, token: u64) {
        let mut jobs = lock(&self.jobs);
        if jobs.get(&job).is_some_and(|s| s.token == token) {
            jobs.remove(&job);
        }
    }

    fn add_pull(&self, id: ReqId, tx: Sender<Part>) {
        lock(&self.pulls).insert(id, tx);
        if !self.is_live() {
            lock(&self.pulls).remove(&id);
        }
    }

    fn drop_pull(&self, id: ReqId) {
        lock(&self.pulls).remove(&id);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spawned {
    pub job: JobId,
    pub state: JobState,
}

fn unexpected() -> PeerError {
    PeerError::Protocol("an unexpected reply".into())
}

fn lost() -> PeerError {
    PeerError::Offline("the session to the target was lost".into())
}

pub const RESTARTED: &str =
    "the machine restarted while this started; run it again to start a fresh one";

// whether an op whose session dropped before its reply may be sent again
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retry {
    Never,
    // safe on any session, the target's next run included
    Always,
    // only to the node process that may already have it: a spawn sent again to a restarted target
    // could run twice, or once for a job the restart already ended
    SameRun,
}

fn resend(retry: Retry, was: [u8; 16], now: [u8; 16]) -> Result<(), PeerError> {
    if retry == Retry::SameRun && was != now {
        return Err(PeerError::Offline(RESTARTED.into()));
    }
    Ok(())
}

// a typed, blocking client of one target; it redials with ik when its session drops
#[derive(Clone)]
pub struct PeerClient {
    dial: Arc<dyn Dial>,
    to: PeerKey,
    wait: Duration,
}

impl PeerClient {
    pub(crate) fn new(dial: Arc<dyn Dial>, to: PeerKey, wait: Duration) -> Self {
        Self { dial, to, wait }
    }

    pub fn target(&self) -> PeerKey {
        self.to
    }

    // what the target said about itself in its hello
    pub fn hello(&self) -> Result<PeerHello, PeerError> {
        Ok(self.dial.session(&self.to)?.hello().clone())
    }

    // sent again at most once, on a new session, when the old one dropped before its reply
    fn call(&self, op: PeerOp, retry: Retry, wait: Duration) -> Result<PeerReply, PeerError> {
        let mut sent_to: Option<[u8; 16]> = None;
        loop {
            let s = self.dial.session(&self.to)?;
            let now = s.hello().instance;
            if let Some(was) = sent_to {
                resend(retry, was, now)?;
            }
            let tried = sent_to.replace(now).is_some();
            match s.request(op.clone(), wait, |_| {}) {
                Ok(Ok(r)) => return Ok(r),
                Ok(Err(e)) => return Err(e.into()),
                Err(Fail::Lost) if retry != Retry::Never && !tried => {}
                Err(Fail::Lost) => return Err(lost()),
                Err(Fail::Timeout) => return Err(PeerError::Timeout),
            }
        }
    }

    fn done(&self, op: PeerOp, retry: Retry) -> Result<(), PeerError> {
        match self.call(op, retry, self.wait)? {
            PeerReply::Done => Ok(()),
            _ => Err(unexpected()),
        }
    }

    pub fn inventory(&self) -> Result<Inv, PeerError> {
        match self.call(PeerOp::Inventory, Retry::Always, self.wait)? {
            PeerReply::Inventory(i) => Ok(i),
            _ => Err(unexpected()),
        }
    }

    pub fn jobs(&self, mine: bool) -> Result<Vec<JobView>, PeerError> {
        match self.call(PeerOp::Jobs { mine }, Retry::Always, self.wait)? {
            PeerReply::Jobs(j) => Ok(j),
            _ => Err(unexpected()),
        }
    }

    // a retry after a dropped session carries the same nonce, so the target hands back the same job; a
    // target that restarted meanwhile is not asked again
    pub fn spawn(&self, req: SpawnReq) -> Result<Spawned, PeerError> {
        match self.call(PeerOp::Spawn(req), Retry::SameRun, self.wait)? {
            PeerReply::Spawned { job, state } => Ok(Spawned { job, state }),
            _ => Err(unexpected()),
        }
    }

    pub fn attach(
        &self,
        job: JobId,
        from: u64,
        credit: u32,
        input: bool,
    ) -> Result<JobStream, PeerError> {
        let mut s = JobStream {
            client: self.clone(),
            job,
            credit,
            input,
            caller: None,
            token: 0,
            rx: None,
            next: from,
            used: 0,
            queued: VecDeque::new(),
            done: false,
        };
        let mut tried = false;
        loop {
            match s.attach_once() {
                Ok(()) => return Ok(s),
                Err(None) if !tried => tried = true,
                Err(None) => return Err(lost()),
                Err(Some(e)) => return Err(e),
            }
        }
    }

    pub fn detach(&self, job: JobId) -> Result<(), PeerError> {
        self.done(PeerOp::Detach { job }, Retry::Always)
    }

    // larger input goes in pieces the protocol allows, the end of input on the last one
    pub fn input(&self, job: JobId, data: &[u8], eof: bool) -> Result<(), PeerError> {
        let mut parts: Vec<&[u8]> = data.chunks(INPUT_MAX).collect();
        if parts.is_empty() {
            parts.push(&[]);
        }
        let n = parts.len();
        for (i, p) in parts.into_iter().enumerate() {
            self.done(
                PeerOp::Input {
                    job,
                    data: Bytes(p.to_vec()),
                    eof: eof && i + 1 == n,
                },
                Retry::Never,
            )?;
        }
        Ok(())
    }

    pub fn signal(&self, job: JobId, sig: Sig) -> Result<(), PeerError> {
        self.done(PeerOp::Signal { job, sig }, Retry::Never)
    }

    pub fn resize(&self, job: JobId, rows: u16, cols: u16) -> Result<(), PeerError> {
        self.done(PeerOp::Resize { job, rows, cols }, Retry::Always)
    }

    // `None` when the job was still running when `timeout` lapsed
    pub fn wait(&self, job: JobId, timeout: Duration) -> Result<Option<ExitInfo>, PeerError> {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let op = PeerOp::Wait {
            job,
            timeout_ms: ms,
        };
        match self.call(op, Retry::Always, timeout + self.wait)? {
            PeerReply::Waited(e) => Ok(e),
            _ => Err(unexpected()),
        }
    }

    pub fn forget(&self, job: JobId) -> Result<(), PeerError> {
        self.done(PeerOp::Forget { job }, Retry::Always)
    }

    pub fn shared_list(&self) -> Result<Vec<Offer>, PeerError> {
        match self.call(PeerOp::SharedList, Retry::Always, self.wait)? {
            PeerReply::SharedList(o) => Ok(o),
            _ => Err(unexpected()),
        }
    }

    pub fn shared_stat(&self, id: ObjId) -> Result<Offer, PeerError> {
        match self.call(PeerOp::SharedStat { id }, Retry::Always, self.wait)? {
            PeerReply::SharedStat(o) => Ok(o),
            _ => Err(unexpected()),
        }
    }

    pub fn shared_delete(&self, id: ObjId) -> Result<(), PeerError> {
        self.done(PeerOp::SharedDelete { id }, Retry::Always)
    }

    // the body as the target sends it; nothing is verified here, the caller checks its blake3
    pub fn shared_pull(&self, id: ObjId, range: Option<(u64, u32)>) -> Result<Pull, PeerError> {
        let caller = self.dial.session(&self.to)?;
        let (tx, rx) = bounded(PULL_QUEUE);
        let mut rid = 0;
        let res = caller.request(PeerOp::SharedPull { id, range }, self.wait, |r| {
            rid = r;
            caller.add_pull(r, tx);
        });
        let reply = match res {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                caller.drop_pull(rid);
                return Err(e.into());
            }
            Err(Fail::Lost) => return Err(lost()),
            Err(Fail::Timeout) => {
                caller.drop_pull(rid);
                return Err(PeerError::Timeout);
            }
        };
        let PeerReply::SharedBody { offer, body } = reply else {
            caller.drop_pull(rid);
            return Err(unexpected());
        };
        let kind = match body {
            Body::Stream { len } if len > 0 => {
                let limit = range.map_or(offer.size, |(_, n)| u64::from(n));
                if len > limit {
                    caller.drop_pull(rid);
                    caller
                        .conn
                        .close(CloseReason::Protocol("a body past its range"));
                    return Err(PeerError::Protocol("a body longer than asked for".into()));
                }
                BodyKind::Stream {
                    rx,
                    caller: caller.clone(),
                    id: rid,
                    next: range.map_or(0, |(off, _)| off),
                    left: len,
                    buf: Vec::new(),
                    at: 0,
                }
            }
            Body::Stream { .. } | Body::Empty => {
                caller.drop_pull(rid);
                BodyKind::Bytes(io::Cursor::new(Vec::new()))
            }
            Body::Inline(b) => {
                caller.drop_pull(rid);
                BodyKind::Bytes(io::Cursor::new(b.0))
            }
            Body::Delta { .. } => {
                caller.drop_pull(rid);
                return Err(unexpected());
            }
        };
        Ok(Pull {
            offer,
            body: PullBody { kind },
        })
    }
}

pub struct Pull {
    pub offer: Offer,
    pub body: PullBody,
}

enum BodyKind {
    Bytes(io::Cursor<Vec<u8>>),
    Stream {
        rx: Receiver<Part>,
        caller: Arc<Caller>,
        id: ReqId,
        // the offset the next chunk must start at
        next: u64,
        left: u64,
        buf: Vec<u8>,
        at: usize,
    },
}

// reads a pulled body; chunks must arrive in order and end exactly at the stated length
pub struct PullBody {
    kind: BodyKind,
}

fn bad_body(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

impl Read for PullBody {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &mut self.kind {
            BodyKind::Bytes(c) => c.read(out),
            BodyKind::Stream {
                rx,
                next,
                left,
                buf,
                at,
                ..
            } => loop {
                if *at < buf.len() {
                    let n = out.len().min(buf.len() - *at);
                    out[..n].copy_from_slice(&buf[*at..*at + n]);
                    *at += n;
                    return Ok(n);
                }
                if *left == 0 {
                    return Ok(0);
                }
                match rx.recv() {
                    Ok(Part::Chunk { off, last, data }) => {
                        let n = data.len() as u64;
                        if off != *next || n > *left || last != (n == *left) {
                            return Err(bad_body(
                                "the body arrived out of order or the wrong length",
                            ));
                        }
                        *next += n;
                        *left -= n;
                        *buf = data;
                        *at = 0;
                    }
                    Ok(Part::Lost) | Err(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "the session to the target was lost mid-body",
                        ));
                    }
                }
            },
        }
    }
}

impl Drop for PullBody {
    fn drop(&mut self) {
        if let BodyKind::Stream { caller, id, .. } = &self.kind {
            caller.drop_pull(*id);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobOut {
    Data {
        stream: Stream,
        off: u64,
        data: Vec<u8>,
    },
    // output the target's ring had already dropped before it could be read
    Dropped(u64),
    Event(JobEvent),
}

// attached output of one job; reading it hands the target more credit, and a dropped session re-attaches
// from the first byte not yet received
pub struct JobStream {
    client: PeerClient,
    job: JobId,
    credit: u32,
    input: bool,
    caller: Option<Arc<Caller>>,
    token: u64,
    rx: Option<Receiver<JobItem>>,
    next: u64,
    used: u64,
    queued: VecDeque<JobOut>,
    done: bool,
}

impl JobStream {
    pub fn job(&self) -> JobId {
        self.job
    }

    // the offset of the next byte this stream expects
    pub fn offset(&self) -> u64 {
        self.next
    }

    // `Err(None)` when the session was lost before the target answered
    fn attach_once(&mut self) -> Result<(), Option<PeerError>> {
        let caller = self.client.dial.session(&self.client.to).map_err(Some)?;
        let (tx, rx) = unbounded();
        let token = caller.add_job(self.job, tx, self.credit).ok_or(None)?;
        let op = PeerOp::Attach {
            job: self.job,
            from: self.next,
            credit: self.credit,
            input: self.input,
        };
        let res = caller.request(op, self.client.wait, |_| {});
        let fail = |e: Option<PeerError>| {
            caller.drop_job(self.job, token);
            e
        };
        match res {
            Ok(Ok(PeerReply::Attached {
                job,
                first,
                dropped,
                ..
            })) if job == self.job => {
                if first > self.next {
                    self.next = first;
                }
                if dropped > 0 {
                    self.queued.push_back(JobOut::Dropped(dropped));
                }
            }
            Ok(Ok(_)) => return Err(fail(Some(unexpected()))),
            Ok(Err(e)) => return Err(fail(Some(e.into()))),
            Err(Fail::Lost) => return Err(fail(None)),
            Err(Fail::Timeout) => return Err(fail(Some(PeerError::Timeout))),
        }
        if let Some(old) = self.caller.take() {
            old.drop_job(self.job, self.token);
        }
        self.caller = Some(caller);
        self.token = token;
        self.rx = Some(rx);
        self.used = 0;
        Ok(())
    }

    fn reattach(&mut self) -> Result<(), PeerError> {
        let mut last = lost();
        for n in 0..REATTACH_TRIES {
            if n > 0 {
                thread::sleep(REATTACH_GAP * n);
            }
            match self.attach_once() {
                Ok(()) => return Ok(()),
                Err(None) => {}
                Err(Some(e @ (PeerError::Offline(_) | PeerError::Timeout))) => last = e,
                Err(Some(e)) => return Err(e),
            }
        }
        Err(last)
    }

    fn take(&mut self, stream: Stream, off: u64, data: Vec<u8>) {
        let n = data.len() as u64;
        self.used += n;
        if self.credit > 0 && self.used >= u64::from(self.credit / 2) {
            if let Some(c) = &self.caller {
                c.credit(self.job, self.used.min(u64::from(u32::MAX)) as u32);
            }
            self.used = 0;
        }
        let end = off + n;
        if end <= self.next {
            return;
        }
        let (off, data) = if off < self.next {
            let skip = (self.next - off) as usize;
            (self.next, data[skip..].to_vec())
        } else {
            (off, data)
        };
        if off > self.next {
            self.queued.push_back(JobOut::Dropped(off - self.next));
        }
        self.next = end;
        self.queued.push_back(JobOut::Data { stream, off, data });
    }
}

impl Iterator for JobStream {
    type Item = Result<JobOut, PeerError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(o) = self.queued.pop_front() {
                return Some(Ok(o));
            }
            if self.done {
                return None;
            }
            let item = match &self.rx {
                Some(rx) => rx.recv().unwrap_or(JobItem::Lost),
                None => JobItem::Lost,
            };
            match item {
                JobItem::Out { stream, off, data } => self.take(stream, off, data),
                JobItem::Event(e) => {
                    if matches!(e, JobEvent::Exited { .. } | JobEvent::Refused { .. }) {
                        self.done = true;
                    }
                    self.queued.push_back(JobOut::Event(e));
                }
                JobItem::Lost => {
                    if let Err(e) = self.reattach() {
                        self.done = true;
                        return Some(Err(e));
                    }
                }
            }
        }
    }
}

impl Drop for JobStream {
    fn drop(&mut self) {
        if let Some(c) = self.caller.take() {
            c.drop_job(self.job, self.token);
            if !self.done && c.is_live() {
                c.tell(PeerOp::Detach { job: self.job });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spawn_is_sent_again_only_to_the_node_run_that_may_have_it() {
        let (a, b) = ([1; 16], [2; 16]);
        assert!(resend(Retry::SameRun, a, a).is_ok());
        match resend(Retry::SameRun, a, b) {
            Err(PeerError::Offline(why)) => assert_eq!(why, RESTARTED),
            r => panic!("a restarted target was asked again: {r:?}"),
        }
        assert!(resend(Retry::Always, a, b).is_ok());
    }
}
