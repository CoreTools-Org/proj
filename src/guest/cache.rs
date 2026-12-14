use super::ramcache::{RamCache, RamSlice, RamStats, read_shared};
use crate::delta;
use crate::index::persist;
use crate::net::conn::Out;
use crate::net::rpc::{ChunkSink, Rpc, RpcError};
use crate::proto::{
    BATCH_MAX, BlobItem, Body, Bytes, CHUNK_MAX, ChunkSig, DELTA_MIN, DeltaOp, FILE_MAX, Hash32,
    IndexId, Kind, Op, RANGE_FILE_MIN, RANGE_UNIT, RelPath, Reply, ReqId, Seq, VerKey, Version,
    Want, WireErr,
};
use crate::sys;
use crate::sys::fd::{AsFd, BorrowedFd, OwnedFd};
use crate::sys::fs::Errno;
use crate::sys::fs::{AtFlags, Mode, OFlags};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, VecDeque};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

const CAP_MAX: u64 = 10 << 30;
const CAP_MIN: u64 = 64 << 20;
const RECENT_PIN: Duration = Duration::from_secs(15 * 60);
pub const WAIT: Duration = Duration::from_secs(5);
// a host restart can take the container's whole stop timeout, then a reconnect and reopen
const REDIAL_WAIT: Duration = Duration::from_secs(30);
pub(crate) const DELTA_CAP: u64 = 32 << 20;
const IO_BUF: usize = 256 << 10;
const PAR_BUF: usize = 4 << 20;
const PAR_HASH_MIN: u64 = 1 << 20;
const AHEAD: u64 = 4;
const RANGE_WRITE_BATCH: usize = 8 * CHUNK_MAX;
const HINTS_MAX: usize = 1 << 16;
const EVICT_SCAN: usize = 1 << 14;
const UNIT: u64 = RANGE_UNIT as u64;
const LRU_FILE: &str = "lru.bin";
const HEX: &[u8; 16] = b"0123456789abcdef";
const LANDERS: usize = 4;
// chunk writes queued for the landing thread before the network reader waits: a few MiB at most
const LAND_QUEUE: usize = 64;
const LAND_SPLIT: usize = 16;
// one FetchMany reply is a single frame the host builds before sending, so a part stays small
const VER_PART_BYTES: u64 = 1 << 20;
// from here a file is filled in range units as it is read, unless an older version serves as a delta base
const RANGE_FILL_MIN: u64 = 8 << 20;
const VER_PART_ITEMS: usize = 512;
// parts of one listing in flight at once, so their round trips overlap
const PART_WINDOW: usize = 4;

pub type Done = Box<dyn FnOnce(Result<Reply, RpcError>) + Send>;
type LandJob = Box<dyn FnOnce() + Send>;

// the request surface the guest data path needs; Rpc is the real one, tests use fakes
pub trait Remote: Send + Sync {
    fn call(&self, op: Op, deadline: Instant) -> Result<Reply, RpcError>;
    fn call_stream(
        &self,
        op: Op,
        sink: Box<dyn ChunkSink>,
        deadline: Instant,
    ) -> Result<Reply, RpcError>;
    fn submit(&self, op: Op, done: Done) -> Result<ReqId, RpcError>;
    fn submit_stream(
        &self,
        op: Op,
        sink: Box<dyn ChunkSink>,
        done: Done,
    ) -> Result<ReqId, RpcError>;
    fn send_chunk(&self, id: ReqId, off: u64, last: bool, data: Vec<u8>) -> Result<(), RpcError>;
    fn cancel(&self, id: ReqId);
}

impl Remote for Rpc {
    fn call(&self, op: Op, deadline: Instant) -> Result<Reply, RpcError> {
        Rpc::call(self, op, deadline)
    }
    fn call_stream(
        &self,
        op: Op,
        sink: Box<dyn ChunkSink>,
        deadline: Instant,
    ) -> Result<Reply, RpcError> {
        Rpc::call_stream(self, op, sink, deadline)
    }
    fn submit(&self, op: Op, done: Done) -> Result<ReqId, RpcError> {
        Rpc::submit(self, op, done)
    }
    fn submit_stream(
        &self,
        op: Op,
        sink: Box<dyn ChunkSink>,
        done: Done,
    ) -> Result<ReqId, RpcError> {
        Rpc::submit_stream(self, op, sink, done)
    }
    fn send_chunk(&self, id: ReqId, off: u64, last: bool, data: Vec<u8>) -> Result<(), RpcError> {
        self.link()
            .send_out(Out::Chunk {
                id,
                off,
                last,
                data,
            })
            .map_err(|_| RpcError::Closed)
    }
    fn cancel(&self, id: ReqId) {
        Rpc::cancel(self, id)
    }
}

// the live connection, swapped on reconnect; the generation lets callers wait for a fresh one
#[derive(Default)]
pub struct RemoteSlot {
    cur: Mutex<Cur>,
    cv: Condvar,
}

#[derive(Default)]
struct Cur {
    generation: u64,
    link: Option<Arc<dyn Remote>>,
    // no newer link will come, so nobody waits for one
    closed: bool,
}

impl RemoteSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set(&self, r: Option<Arc<dyn Remote>>) {
        {
            let mut g = lock(&self.cur);
            g.generation = g.generation.wrapping_add(1);
            g.link = r;
        }
        self.cv.notify_all();
    }

    pub fn current(&self) -> Option<Arc<dyn Remote>> {
        lock(&self.cur).link.clone()
    }

    pub fn generation(&self) -> u64 {
        lock(&self.cur).generation
    }

    // the session is ending: the current link stays usable, waits for another one fail at once
    pub fn close(&self) {
        lock(&self.cur).closed = true;
        self.cv.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.cur).closed
    }

    pub fn get(&self, deadline: Instant) -> Result<(u64, Arc<dyn Remote>), i32> {
        self.wait(None, deadline)
    }

    pub fn newer(&self, gen_seen: u64, deadline: Instant) -> Result<(u64, Arc<dyn Remote>), i32> {
        self.wait(Some(gen_seen), deadline)
    }

    fn wait(&self, after: Option<u64>, deadline: Instant) -> Result<(u64, Arc<dyn Remote>), i32> {
        let mut g = lock(&self.cur);
        loop {
            if after != Some(g.generation)
                && let Some(r) = &g.link
            {
                return Ok((g.generation, r.clone()));
            }
            if g.closed {
                return Err(libc::EIO);
            }
            let (ng, alive) = wait_until(&self.cv, g, deadline);
            g = ng;
            if !alive {
                return Err(libc::EIO);
            }
        }
    }
}

pub fn wire_errno(e: WireErr) -> i32 {
    match e {
        WireErr::NotFound => libc::ENOENT,
        WireErr::Exists => libc::EEXIST,
        WireErr::NotEmpty => libc::ENOTEMPTY,
        WireErr::NotDir => libc::ENOTDIR,
        WireErr::IsDir => libc::EISDIR,
        WireErr::ReadOnly => libc::EROFS,
        WireErr::Ignored => libc::EPERM,
        WireErr::Invalid => libc::EINVAL,
        WireErr::TooLarge => libc::EFBIG,
        WireErr::Busy => libc::EBUSY,
        WireErr::Io => libc::EIO,
        WireErr::Denied => libc::EACCES,
        WireErr::Gone => crate::sys::errno::ESTALE,
        WireErr::GitClaimed => libc::EBUSY,
    }
}

// a request whose link dropped under it: asked again on the next link, never shown to a reader
const DROPPED: i32 = libc::ENOTCONN;

fn fill_errno(e: &RpcError) -> i32 {
    match e {
        RpcError::Closed => DROPPED,
        e => rpc_errno(e),
    }
}

// a request that lost its link gets a fresh wait for the next one, so a host restart is not a read error
fn redial(deadline: Instant) -> Instant {
    deadline.max(Instant::now() + REDIAL_WAIT)
}

pub fn rpc_errno(e: &RpcError) -> i32 {
    match e {
        RpcError::Wire(w) => wire_errno(*w),
        RpcError::Closed | RpcError::Timeout => libc::EIO,
        RpcError::Busy => libc::EAGAIN,
    }
}

pub(crate) fn io_errno(e: &io::Error) -> i32 {
    crate::sys::errno::of_io(e)
}

fn os(e: Errno) -> i32 {
    e.raw_os_error()
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// the bool is false once the deadline has passed
fn wait_until<'a, T>(
    cv: &Condvar,
    g: MutexGuard<'a, T>,
    deadline: Instant,
) -> (MutexGuard<'a, T>, bool) {
    let now = Instant::now();
    if now >= deadline {
        return (g, false);
    }
    let g = match cv.wait_timeout(g, deadline - now) {
        Ok((g, _)) => g,
        Err(e) => e.into_inner().0,
    };
    (g, Instant::now() < deadline)
}

pub(crate) fn pwrite_all(fd: BorrowedFd<'_>, mut data: &[u8], mut off: u64) -> io::Result<()> {
    while !data.is_empty() {
        match crate::sys::fs::pwrite(fd, data, off) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = data.get(n..).unwrap_or_default();
                off += n as u64;
            }
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub(crate) fn pread_full(fd: BorrowedFd<'_>, buf: &mut [u8], off: u64) -> io::Result<usize> {
    let mut n = 0;
    while let Some(rest) = buf.get_mut(n..).filter(|r| !r.is_empty()) {
        match crate::sys::fs::pread(fd, rest, off + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(n)
}

pub(crate) fn read_len(fd: BorrowedFd<'_>, len: u64, cap: u64) -> Result<Vec<u8>, i32> {
    if len > cap {
        return Err(libc::EFBIG);
    }
    let n = usize::try_from(len).map_err(|_| libc::EFBIG)?;
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| libc::ENOMEM)?;
    v.resize(n, 0);
    if pread_full(fd, &mut v, 0).map_err(|e| io_errno(&e))? != n {
        return Err(libc::EIO);
    }
    Ok(v)
}

pub(crate) fn hash_fd(fd: BorrowedFd<'_>, len: u64) -> Result<Hash32, i32> {
    // big blobs are hashed on all cores; below the cutoff threading costs more than it saves
    hash_fd_while(fd, len, len >= PAR_HASH_MIN, &|| true)?.ok_or(libc::EIO)
}

// None once go returns false between reads
fn hash_fd_while(
    fd: BorrowedFd<'_>,
    len: u64,
    par: bool,
    go: &dyn Fn() -> bool,
) -> Result<Option<Hash32>, i32> {
    let mut h = blake3::Hasher::new();
    let cap = if par { PAR_BUF } else { IO_BUF };
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(cap).clamp(1, cap)];
    let mut off = 0u64;
    while off < len {
        if !go() {
            return Ok(None);
        }
        let want = (buf.len() as u64).min(len - off) as usize;
        let b = buf.get_mut(..want).ok_or(libc::EIO)?;
        if pread_full(fd, b, off).map_err(|e| io_errno(&e))? != want {
            return Err(libc::EIO);
        }
        if par {
            h.update_rayon(b);
        } else {
            h.update(b);
        }
        off += want as u64;
    }
    Ok(Some(*h.finalize().as_bytes()))
}

fn copy_range(
    src: BorrowedFd<'_>,
    mut at: u64,
    dst: BorrowedFd<'_>,
    mut to: u64,
    mut len: u64,
    buf: &mut [u8],
) -> Result<(), i32> {
    while len > 0 {
        let n = (buf.len() as u64).min(len) as usize;
        let b = buf.get_mut(..n).ok_or(libc::EIO)?;
        if pread_full(src, b, at).map_err(|e| io_errno(&e))? != n {
            return Err(libc::EIO);
        }
        pwrite_all(dst, b, to).map_err(|e| io_errno(&e))?;
        at += n as u64;
        to += n as u64;
        len -= n as u64;
    }
    Ok(())
}

// rebuilds a delta target from the base blob and the literal bytes that streamed into `lit`
fn apply_files(
    old: BorrowedFd<'_>,
    lit: BorrowedFd<'_>,
    out: BorrowedFd<'_>,
    ops: &[DeltaOp],
) -> Result<(), i32> {
    let mut buf = vec![0u8; IO_BUF];
    let (mut pos, mut loff) = (0u64, 0u64);
    for op in ops {
        let (src, at, len) = match *op {
            DeltaOp::Copy { off, len } => (old, off, u64::from(len)),
            DeltaOp::Data { len } => {
                let at = loff;
                loff += u64::from(len);
                (lit, at, u64::from(len))
            }
        };
        copy_range(src, at, out, pos, len, &mut buf)?;
        pos += len;
    }
    Ok(())
}

fn empty_hash() -> Hash32 {
    *blake3::hash(&[]).as_bytes()
}

fn fill_deadline(size: u64) -> Instant {
    Instant::now() + Duration::from_secs(30) + Duration::from_millis(size >> 12)
}

fn hex(h: &Hash32) -> [u8; 64] {
    let mut o = [0u8; 64];
    for ([hi, lo], b) in o.as_chunks_mut::<2>().0.iter_mut().zip(h) {
        *hi = HEX[usize::from(b >> 4)];
        *lo = HEX[usize::from(b & 15)];
    }
    o
}

fn hex_str(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or("")
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

fn unhex(s: &[u8]) -> Option<Hash32> {
    if s.len() != 64 {
        return None;
    }
    let mut h = [0u8; 32];
    for (o, [a, b]) in h.iter_mut().zip(s.as_chunks::<2>().0) {
        *o = (nibble(*a)? << 4) | nibble(*b)?;
    }
    Some(h)
}

fn bit(v: &[u64], i: u64) -> bool {
    v.get((i / 64) as usize)
        .is_some_and(|w| (w >> (i % 64)) & 1 == 1)
}

fn set_bit(v: &mut [u64], i: u64, on: bool) {
    if let Some(w) = v.get_mut((i / 64) as usize) {
        if on {
            *w |= 1 << (i % 64);
        } else {
            *w &= !(1 << (i % 64));
        }
    }
}

#[derive(Clone, Debug)]
pub struct CacheConfig {
    pub dir: PathBuf,
    pub cap: Option<u64>,
}

// foreground fetch counter; the prefetch thread parks on it while any foreground fetch runs
#[derive(Default)]
pub struct Gate {
    st: Mutex<(usize, bool)>,
    cv: Condvar,
    waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

pub struct GateGuard<'a>(&'a Gate);

impl Gate {
    pub fn enter(&self) -> GateGuard<'_> {
        lock(&self.st).0 += 1;
        GateGuard(self)
    }

    pub fn busy(&self) -> bool {
        lock(&self.st).0 > 0
    }

    // called once the gate goes idle after a failed idle_or_arm
    pub fn set_waker(&self, f: Box<dyn Fn() + Send + Sync>) {
        let _ = self.waker.set(f);
    }

    pub fn idle_or_arm(&self) -> bool {
        let mut g = lock(&self.st);
        if g.0 == 0 {
            return true;
        }
        g.1 = true;
        false
    }

    pub fn wait_idle(&self) {
        let mut g = lock(&self.st);
        while g.0 > 0 {
            g.1 = true;
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.1 = false;
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut g = lock(&self.0.st);
        g.0 = g.0.saturating_sub(1);
        if g.0 == 0 && g.1 {
            g.1 = false;
            drop(g);
            self.0.cv.notify_all();
            if let Some(w) = self.0.waker.get() {
                w();
            }
        }
    }
}

// a file in tmp/ that is unlinked on drop unless it was published
pub struct TmpBlob {
    dir: Arc<OwnedFd>,
    name: String,
    fd: Arc<OwnedFd>,
    ver: Option<Version>,
    live: bool,
    // a writer's staging file read in place: it is sent from but never published
    borrowed: bool,
}

impl TmpBlob {
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn is_borrowed(&self) -> bool {
        self.borrowed
    }

    pub fn version(&self) -> Option<Version> {
        self.ver
    }
}

impl Drop for TmpBlob {
    fn drop(&mut self) {
        if self.live {
            let _ = crate::sys::fs::unlinkat(&*self.dir, self.name.as_str(), AtFlags::empty());
        }
    }
}

struct Slot {
    size: u64,
    // blobs found on disk at startup are hashed once before first use; ones landed this run were verified already
    checked: bool,
    used: u64,
    path: Option<RelPath>,
    opened: Option<Instant>,
    fd: Weak<OwnedFd>,
}

#[derive(Default)]
struct Progress {
    got: AtomicU64,
    hash: Mutex<Option<Hash32>>,
    // a write failed: got stops short, so the fill can never land
    failed: AtomicBool,
}

impl Progress {
    fn got(&self) -> u64 {
        self.got.load(Ordering::Acquire)
    }
}

struct Ranges {
    have: Vec<u64>,
    req: Vec<u64>,
    n: u64,
    have_n: u64,
    err: Option<i32>,
    verifying: bool,
}

#[derive(Default)]
struct FillState {
    mark: u64,
    done: Option<Result<(), i32>>,
    waiting: u32,
    ranges: Option<Ranges>,
}

struct Fill {
    h: Hash32,
    path: RelPath,
    size: u64,
    // none for a batch fill: its verified bytes are written straight to the final name
    fd: Option<Arc<OwnedFd>>,
    tmp: Mutex<Option<TmpBlob>>,
    st: Mutex<FillState>,
    cv: Condvar,
    batch: bool,
    // filled in range units on demand, never by one whole stream
    ranged: bool,
    // generation of the link the last request for it went out on
    link: AtomicU64,
}

impl Fill {
    fn fd(&self) -> Result<BorrowedFd<'_>, i32> {
        self.fd.as_deref().map(AsFd::as_fd).ok_or(libc::EIO)
    }
}

enum Join {
    Cached,
    Wait(Arc<Fill>),
    Lead(Arc<Fill>),
}

#[derive(Default)]
struct Inner {
    slots: FxHashMap<Hash32, Slot>,
    lru: BTreeMap<u64, Hash32>,
    pins: FxHashMap<Hash32, u32>,
    fills: FxHashMap<Hash32, Arc<Fill>>,
    hints: FxHashMap<Hash32, (RelPath, u64)>,
    recent: FxHashMap<RelPath, Hash32>,
    bytes: u64,
    tick: u64,
    dirty: bool,
}

impl Inner {
    fn touch(&mut self, h: &Hash32) {
        self.tick += 1;
        let t = self.tick;
        if let Some(s) = self.slots.get_mut(h) {
            let old = std::mem::replace(&mut s.used, t);
            self.lru.remove(&old);
            self.lru.insert(t, *h);
            self.dirty = true;
        }
    }

    fn add(&mut self, h: Hash32, size: u64, path: Option<RelPath>) {
        self.hints.remove(&h);
        if let Some(p) = &path {
            self.recent.insert(p.clone(), h);
        }
        if let Some(s) = self.slots.get_mut(&h) {
            if path.is_some() {
                s.path = path;
            }
            self.touch(&h);
            return;
        }
        self.tick += 1;
        self.lru.insert(self.tick, h);
        self.slots.insert(
            h,
            Slot {
                size,
                checked: true,
                used: self.tick,
                path,
                opened: None,
                fd: Weak::new(),
            },
        );
        self.bytes = self.bytes.saturating_add(size);
        self.dirty = true;
    }

    fn remove(&mut self, h: &Hash32) -> Option<Slot> {
        let s = self.slots.remove(h)?;
        self.lru.remove(&s.used);
        self.bytes = self.bytes.saturating_sub(s.size);
        if let Some(p) = &s.path
            && self.recent.get(p) == Some(h)
        {
            self.recent.remove(p);
        }
        self.dirty = true;
        Some(s)
    }

    fn pin(&mut self, h: &Hash32) {
        *self.pins.entry(*h).or_insert(0) += 1;
    }

    // blobs not hashed since startup, most recently used first
    fn unverified(&self) -> Vec<Hash32> {
        self.lru
            .values()
            .rev()
            .filter(|h| self.slots.get(*h).is_some_and(|s| !s.checked))
            .copied()
            .collect()
    }

    // the cached older version of path a fill of h this size can be fetched as a delta against
    fn delta_base(&self, path: &RelPath, h: &Hash32, size: u64) -> Option<Hash32> {
        if !(DELTA_MIN..=DELTA_CAP).contains(&size) {
            return None;
        }
        let o = *self.recent.get(path)?;
        let s = self.slots.get(&o)?;
        (o != *h && s.size > 0 && s.size <= DELTA_CAP).then_some(o)
    }

    fn unpin(&mut self, h: &Hash32) {
        if let Some(n) = self.pins.get_mut(h) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.pins.remove(h);
            }
        }
    }
}

struct Shared {
    dir: PathBuf,
    _root: OwnedFd,
    _lock: crate::sys::DirLock,
    tmp: Arc<OwnedFd>,
    shards: Vec<OwnedFd>,
    cap: u64,
    inner: Mutex<Inner>,
    remote: Arc<RemoteSlot>,
    gate: Gate,
    names: AtomicU64,
    pid: u32,
    // the memory tier in front of blobs/, set once when the session enables it
    ram: OnceLock<Arc<RamCache>>,
    lander: Lander,
}

// writes, hashes and publishes streamed fills in arrival order, so the network reader only hands bytes over
struct Lander {
    tx: crossbeam_channel::Sender<LandJob>,
    thread: std::thread::ThreadId,
}

impl Lander {
    fn start() -> io::Result<Self> {
        let (tx, rx) = crossbeam_channel::bounded::<LandJob>(LAND_QUEUE);
        let h = std::thread::Builder::new()
            .name("proj-land".into())
            .spawn(move || {
                for job in rx.iter() {
                    job();
                }
            })?;
        Ok(Self {
            tx,
            thread: h.thread().id(),
        })
    }

    // waits while the queue is full, which holds the reader back instead of buffering without bound
    fn run(&self, job: LandJob) {
        if let Err(e) = self.tx.send(job) {
            (e.0)();
        }
    }

    // returns once every job queued before it has run
    fn flush(&self) {
        if std::thread::current().id() == self.thread {
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        if self
            .tx
            .send(Box::new(move || {
                let _ = tx.send(());
            }))
            .is_ok()
        {
            let _ = rx.recv();
        }
    }
}

// the part of a stream sink that runs on the landing thread, one chunk after another
struct FillWriter {
    fill: Arc<Fill>,
    p: Arc<Progress>,
    marks: bool,
    hasher: Option<Box<blake3::Hasher>>,
}

impl FillWriter {
    fn write(&mut self, at: u64, data: &[u8], last: bool) {
        if self.p.failed.load(Ordering::Acquire) {
            return;
        }
        let end = at + data.len() as u64;
        let wrote = self
            .fill
            .fd()
            .map_err(io::Error::from_raw_os_error)
            .and_then(|fd| pwrite_all(fd, data, at));
        if wrote.is_err() {
            self.p.failed.store(true, Ordering::Release);
            return;
        }
        if let Some(h) = self.hasher.as_mut() {
            h.update(data);
        }
        self.p.got.store(end, Ordering::Release);
        if last && let Some(h) = self.hasher.take() {
            *lock(&self.p.hash) = Some(*h.finalize().as_bytes());
        }
        if self.marks {
            let mut st = lock(&self.fill.st);
            st.mark = end;
            let wake = st.waiting > 0;
            drop(st);
            if wake {
                self.fill.cv.notify_all();
            }
        }
    }
}

struct FillSink {
    size: u64,
    got: u64,
    p: Arc<Progress>,
    w: Arc<Mutex<FillWriter>>,
    land: crossbeam_channel::Sender<LandJob>,
}

impl FillSink {
    fn new(s: &Shared, fill: Arc<Fill>, p: Arc<Progress>, marks: bool) -> Self {
        Self {
            size: fill.size,
            got: 0,
            p: p.clone(),
            w: Arc::new(Mutex::new(FillWriter {
                fill,
                p,
                marks,
                hasher: Some(Box::new(blake3::Hasher::new())),
            })),
            land: s.lander.tx.clone(),
        }
    }
}

impl ChunkSink for FillSink {
    // bounds are checked here; the bytes are copied to the landing thread, which writes and hashes them in order
    fn chunk(&mut self, _off: u64, data: &[u8], last: bool) -> io::Result<()> {
        if self.p.failed.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Other.into());
        }
        let end = self
            .got
            .checked_add(data.len() as u64)
            .filter(|&e| e <= self.size)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let at = std::mem::replace(&mut self.got, end);
        let (w, data) = (self.w.clone(), data.to_vec());
        self.land
            .send(Box::new(move || lock(&w).write(at, &data, last)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

// range offsets on the wire may be relative or absolute
struct RangeSink {
    fill: Arc<Fill>,
    landed: Arc<AtomicU64>,
    base: u64,
    limit: u64,
    written: u64,
    pending: Vec<u8>,
}

impl ChunkSink for RangeSink {
    fn chunk(&mut self, _off: u64, data: &[u8], last: bool) -> io::Result<()> {
        let size = self.pending.len() + data.len();
        let end = self.written + size as u64;
        if end > self.limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if size > self.pending.capacity() {
            let capacity = (RANGE_WRITE_BATCH + CHUNK_MAX - 1).min(self.limit as usize);
            self.pending
                .try_reserve_exact(capacity.max(size) - self.pending.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        self.pending.extend_from_slice(data);
        if last || size >= RANGE_WRITE_BATCH {
            let fd = self.fill.fd().map_err(io::Error::from_raw_os_error)?;
            pwrite_all(fd, &self.pending, self.base + self.written)?;
            self.written = end;
            self.pending.clear();
            self.landed.store(end, Ordering::Release);
        }
        Ok(())
    }
}

impl Shared {
    fn shard(&self, h: &Hash32) -> Result<&OwnedFd, i32> {
        self.shards.get(usize::from(h[0])).ok_or(libc::EIO)
    }

    fn tmp_name(&self) -> String {
        let n = self.names.fetch_add(1, Ordering::Relaxed);
        format!("{:x}-{n:x}", self.pid)
    }

    fn new_tmp(&self) -> Result<TmpBlob, i32> {
        let name = self.tmp_name();
        let fd = crate::sys::fs::openat(
            &*self.tmp,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(os)?;
        Ok(TmpBlob {
            dir: self.tmp.clone(),
            name,
            fd: Arc::new(fd),
            ver: None,
            live: true,
            borrowed: false,
        })
    }

    fn borrow(&self, fd: Arc<OwnedFd>, v: Version) -> TmpBlob {
        TmpBlob {
            dir: self.tmp.clone(),
            name: String::new(),
            fd,
            ver: Some(v),
            live: false,
            borrowed: true,
        }
    }

    // a released staging file holding v becomes the blob; one that cannot be linked is copied
    fn adopt(&self, fd: BorrowedFd<'_>, v: Version, path: Option<&RelPath>) -> Result<(), i32> {
        if lock(&self.inner).slots.contains_key(&v.hash) {
            lock(&self.inner).add(v.hash, v.size, path.cloned());
            return Ok(());
        }
        let name = self.tmp_name();
        #[cfg(target_os = "linux")]
        let linked = {
            let proc = format!("/proc/self/fd/{}", fd.as_raw_fd());
            rustix::fs::linkat(
                rustix::fs::CWD,
                proc.as_str(),
                &*self.tmp,
                name.as_str(),
                AtFlags::SYMLINK_FOLLOW,
            )
        };
        // the staging file is anonymous here, so a copy-on-write clone stands in for linking it
        #[cfg(target_os = "macos")]
        let linked = sys::fs_unix::clone_fd_at(fd, self.tmp.as_fd(), name.as_str());
        #[cfg(windows)]
        let linked = sys::windows::fs::link_handle(fd, self.tmp.as_fd(), name.as_str());
        let t = match linked {
            Ok(()) => {
                let own = crate::sys::fs::openat(
                    &*self.tmp,
                    name.as_str(),
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let mut t = TmpBlob {
                    dir: self.tmp.clone(),
                    name,
                    fd: Arc::new(own.map_err(os)?),
                    ver: Some(v),
                    live: true,
                    borrowed: false,
                };
                if sys::stat_key(t.fd.as_fd()).map_err(|e| io_errno(&e))?.size != v.size {
                    t.ver = None;
                    return Err(libc::EIO);
                }
                t
            }
            Err(_) => {
                let mut t = self.new_tmp()?;
                sys::clone_or_copy(fd, t.fd.as_fd()).map_err(|e| io_errno(&e))?;
                t.ver = Some(v);
                t
            }
        };
        self.publish_tmp(t, path)
    }

    fn open_blob(&self, h: &Hash32) -> Result<OwnedFd, i32> {
        let name = hex(h);
        crate::sys::fs::openat(
            self.shard(h)?,
            hex_str(&name),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(os)
    }

    fn rename_in(&self, t: &mut TmpBlob, h: &Hash32) -> Result<(), i32> {
        let name = hex(h);
        crate::sys::fs::renameat(&*self.tmp, t.name.as_str(), self.shard(h)?, hex_str(&name))
            .map_err(os)?;
        t.live = false;
        Ok(())
    }

    fn unpin(&self, h: &Hash32) {
        lock(&self.inner).unpin(h);
    }

    // memory entries go whenever their disk entry does; the epoch read under the lock lets a load that began first be refused
    fn ram_drop(&self, hs: &[Hash32]) {
        if let Some(r) = self.ram.get() {
            r.invalidate(hs);
        }
    }

    fn get(self: &Arc<Self>, h: &Hash32) -> Option<BlobRef> {
        let (size, fd, checked, epoch) = {
            let mut guard = lock(&self.inner);
            let g = &mut *guard;
            let slot = g.slots.get(h)?;
            let epoch = self.ram.get().map_or(0, |r| r.epoch());
            let found = (slot.size, slot.fd.upgrade(), slot.checked, epoch);
            g.touch(h);
            g.pin(h);
            found
        };
        let fd = match fd {
            Some(f) => f,
            None => match self.open_blob(h) {
                Ok(f) => {
                    let f = Arc::new(f);
                    if let Some(s) = lock(&self.inner).slots.get_mut(h) {
                        s.fd = Arc::downgrade(&f);
                    }
                    f
                }
                Err(_) => {
                    let mut g = lock(&self.inner);
                    g.unpin(h);
                    g.remove(h);
                    drop(g);
                    self.ram_drop(&[*h]);
                    return None;
                }
            },
        };
        if !checked {
            if hash_fd(fd.as_fd(), size).ok() != Some(*h) {
                self.drop_unchecked(h, true);
                return None;
            }
            self.mark_checked(h);
        }
        Some(BlobRef {
            s: self.clone(),
            h: *h,
            size,
            fd,
            complete: true,
            epoch,
        })
    }

    // a torn or tampered blob is dropped so the caller fetches it again
    fn drop_unchecked(&self, h: &Hash32, unpin: bool) {
        let mut g = lock(&self.inner);
        if unpin {
            g.unpin(h);
        }
        if g.slots.get(h).is_some_and(|s| !s.checked) {
            g.remove(h);
            drop(g);
            self.ram_drop(&[*h]);
            let name = hex(h);
            if let Ok(dir) = self.shard(h) {
                let _ = crate::sys::fs::unlinkat(dir, hex_str(&name), AtFlags::empty());
            }
        }
    }

    fn mark_checked(&self, h: &Hash32) {
        if let Some(s) = lock(&self.inner).slots.get_mut(h) {
            s.checked = true;
        }
    }

    // the same check get() makes, ahead of time on a background thread; a blob that changed meanwhile is left to get()
    fn verify_idle(&self, h: &Hash32, stop: &AtomicBool) {
        let (size, fd) = {
            let g = lock(&self.inner);
            let Some(s) = g.slots.get(h).filter(|s| !s.checked) else {
                return;
            };
            (s.size, s.fd.upgrade())
        };
        let fd = match fd {
            Some(f) => f,
            None => match self.open_blob(h) {
                Ok(f) => Arc::new(f),
                Err(_) => return,
            },
        };
        match hash_fd_while(fd.as_fd(), size, false, &|| !stop.load(Ordering::Relaxed)) {
            Ok(None) => {}
            Ok(Some(got)) if got == *h => self.mark_checked(h),
            _ => self.drop_unchecked(h, false),
        }
    }

    fn publish_tmp(&self, mut t: TmpBlob, path: Option<&RelPath>) -> Result<(), i32> {
        if t.borrowed {
            return Err(libc::EINVAL);
        }
        let v = t.ver.ok_or(libc::EINVAL)?;
        if !lock(&self.inner).slots.contains_key(&v.hash) {
            self.rename_in(&mut t, &v.hash)?;
        }
        lock(&self.inner).add(v.hash, v.size, path.cloned());
        Ok(())
    }

    fn insert_bytes(&self, h: &Hash32, data: &[u8], path: Option<&RelPath>) -> Result<(), i32> {
        if data.len() as u64 > FILE_MAX {
            return Err(libc::EFBIG);
        }
        if blake3::hash(data).as_bytes() != h {
            return Err(libc::EIO);
        }
        if lock(&self.inner).slots.contains_key(h) {
            return Ok(());
        }
        let mut t = self.new_tmp()?;
        pwrite_all(t.fd.as_fd(), data, 0).map_err(|e| io_errno(&e))?;
        t.ver = Some(Version {
            hash: *h,
            size: data.len() as u64,
        });
        self.publish_tmp(t, path)
    }

    // one request on the live link, repeated on each fresh link while one dropped under it; Gone is ESTALE, anything else EIO
    fn call(&self, op: Op, deadline: Instant) -> Result<Reply, i32> {
        let mut deadline = deadline;
        let (mut gen_seen, mut remote) = self.remote.get(deadline)?;
        let mut redialed = false;
        loop {
            match remote.call(op.clone(), deadline) {
                Ok(reply) => return Ok(reply),
                Err(RpcError::Closed) => {
                    if !redialed {
                        deadline = redial(deadline);
                        redialed = true;
                    }
                    (gen_seen, remote) = self.remote.newer(gen_seen, deadline)?;
                }
                Err(RpcError::Wire(WireErr::Gone)) => return Err(crate::sys::errno::ESTALE),
                Err(_) => return Err(libc::EIO),
            }
        }
    }

    // every op asked with up to `window` in flight on the live link, each reply handed to got, which may queue more;
    // one the link could not take or dropped is asked again with call, which waits for a fresh link
    fn call_window<T>(
        &self,
        mut queue: VecDeque<(T, Op)>,
        window: usize,
        deadline: Instant,
        got: &mut impl FnMut(T, Result<Reply, i32>, &mut Queue<T>),
    ) {
        let remote = self.remote.current();
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<Reply, RpcError>)>();
        let mut flying: Flying<T> = FxHashMap::default();
        let mut next = 0usize;
        loop {
            while flying.len() < window.max(1)
                && let Some((t, op)) = queue.pop_front()
            {
                let k = next;
                next += 1;
                let sent = remote.as_ref().map(|r| {
                    let tx = tx.clone();
                    let done: Done = Box::new(move |res| {
                        let _ = tx.send((k, res));
                    });
                    r.submit(op.clone(), done)
                });
                match sent {
                    Some(Ok(id)) => {
                        flying.insert(k, (t, op, id));
                    }
                    _ => {
                        let r = self.call(op, deadline);
                        got(t, r, &mut queue);
                    }
                }
            }
            if flying.is_empty() {
                return;
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok((k, res)) => {
                    let Some((t, op, _)) = flying.remove(&k) else {
                        continue;
                    };
                    let r = match res {
                        Ok(reply) => Ok(reply),
                        Err(RpcError::Closed) => self.call(op, deadline),
                        Err(RpcError::Wire(WireErr::Gone)) => Err(crate::sys::errno::ESTALE),
                        Err(_) => Err(libc::EIO),
                    };
                    got(t, r, &mut queue);
                }
                // past the deadline: what is still out is cancelled and nothing more is asked
                Err(_) => {
                    let mut late: Vec<_> = flying.drain().collect();
                    late.sort_unstable_by_key(|(k, _)| *k);
                    let mut rest = VecDeque::new();
                    for (_, (t, _, id)) in late {
                        if let Some(r) = remote.as_ref() {
                            r.cancel(id);
                        }
                        got(t, Err(libc::EIO), &mut rest);
                    }
                    rest.append(&mut queue);
                    for (t, _) in rest {
                        got(t, Err(libc::EIO), &mut VecDeque::new());
                    }
                    return;
                }
            }
        }
    }

    // stores the bytes of a version-addressed reply only if they hash to what the host claims
    fn land_ver(
        &self,
        path: &RelPath,
        key: &VerKey,
        r: Result<(Hash32, Bytes), WireErr>,
    ) -> Result<Version, i32> {
        let (hash, bytes) = r.map_err(wire_errno)?;
        if bytes.0.len() as u64 != key.size {
            return Err(libc::EIO);
        }
        self.insert_bytes(&hash, &bytes.0, Some(path))?;
        Ok(Version {
            hash,
            size: key.size,
        })
    }

    fn many_ver_op(part: &[(RelPath, VerKey)]) -> Op {
        Op::FetchMany {
            items: part
                .iter()
                .map(|(p, k)| (p.clone(), Want::Ver(*k)))
                .collect(),
        }
    }

    // the reply to a part's FetchMany; the host may answer only a prefix when the reply frame fills up
    fn many_ver(
        &self,
        part: &[(RelPath, VerKey)],
        reply: Result<Reply, i32>,
    ) -> Result<Vec<Result<Version, i32>>, i32> {
        let Reply::Blobs { items } = reply? else {
            return Err(libc::EIO);
        };
        if items.len() > part.len() {
            return Err(libc::EIO);
        }
        Ok(part
            .iter()
            .zip(items)
            .map(|((path, key), (got, r))| {
                if got != *path {
                    return Err(libc::EIO);
                }
                self.land_ver(path, key, r)
            })
            .collect())
    }

    fn tmp_from_bytes(&self, data: &[u8]) -> Result<(TmpBlob, Version), i32> {
        if data.len() as u64 > FILE_MAX {
            return Err(libc::EFBIG);
        }
        let mut t = self.new_tmp()?;
        pwrite_all(t.fd.as_fd(), data, 0).map_err(|e| io_errno(&e))?;
        let v = Version {
            hash: *blake3::hash(data).as_bytes(),
            size: data.len() as u64,
        };
        t.ver = Some(v);
        Ok((t, v))
    }

    // the hash is taken from the written copy, so what gets published is exactly what was verified
    fn snapshot(&self, src: BorrowedFd<'_>) -> Result<(TmpBlob, Version), i32> {
        let mut t = self.copy_tmp(src)?;
        let size = sys::stat_key(t.fd.as_fd()).map_err(|e| io_errno(&e))?.size;
        if size > FILE_MAX {
            return Err(libc::EFBIG);
        }
        let v = Version {
            hash: hash_fd(t.fd.as_fd(), size)?,
            size,
        };
        t.ver = Some(v);
        Ok((t, v))
    }

    // a private writable copy of src in tmp/, cloned copy-on-write where the filesystem can
    fn copy_tmp(&self, src: BorrowedFd<'_>) -> Result<TmpBlob, i32> {
        #[cfg(target_os = "macos")]
        {
            if let Some(t) = self.clone_tmp(src) {
                return Ok(t);
            }
        }
        let t = self.new_tmp()?;
        sys::clone_or_copy(src, t.fd.as_fd()).map_err(|e| io_errno(&e))?;
        Ok(t)
    }

    // an open fd cannot be the target of a clone, so macos clones into a new name and opens that
    #[cfg(target_os = "macos")]
    fn clone_tmp(&self, src: BorrowedFd<'_>) -> Option<TmpBlob> {
        let name = self.tmp_name();
        sys::fs_unix::clone_fd_at(src, self.tmp.as_fd(), name.as_str()).ok()?;
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match crate::sys::fs::openat(&*self.tmp, name.as_str(), flags, Mode::empty()) {
            Ok(fd) => Some(TmpBlob {
                dir: self.tmp.clone(),
                name,
                fd: Arc::new(fd),
                ver: None,
                live: true,
                borrowed: false,
            }),
            Err(_) => {
                let _ = crate::sys::fs::unlinkat(&*self.tmp, name.as_str(), AtFlags::empty());
                None
            }
        }
    }

    // an anonymous staging file already holding the bytes of base
    fn staging_from(&self, base: BorrowedFd<'_>) -> Result<OwnedFd, i32> {
        #[cfg(target_os = "macos")]
        {
            if let Some(t) = self.clone_tmp(base) {
                let fd = t.fd.clone();
                drop(t);
                if let Ok(fd) = Arc::try_unwrap(fd) {
                    return Ok(fd);
                }
            }
        }
        let fd = self.staging()?;
        sys::clone_or_copy(base, fd.as_fd()).map_err(|e| io_errno(&e))?;
        Ok(fd)
    }

    fn staging(&self) -> Result<OwnedFd, i32> {
        let mode = Mode::from_bits_truncate(0o600);
        #[cfg(target_os = "linux")]
        {
            match crate::sys::fs::openat(
                &*self.tmp,
                ".",
                OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC,
                mode,
            ) {
                Ok(fd) => Ok(fd),
                Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL | Errno::NOENT) => {
                    self.staging_unlinked(mode)
                }
                Err(e) => Err(os(e)),
            }
        }
        // macos has no tmpfile open
        #[cfg(not(target_os = "linux"))]
        {
            self.staging_unlinked(mode)
        }
    }

    fn staging_unlinked(&self, mode: Mode) -> Result<OwnedFd, i32> {
        let name = format!(
            "s{:x}-{:x}",
            self.pid,
            self.names.fetch_add(1, Ordering::Relaxed)
        );
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = crate::sys::fs::openat(&*self.tmp, name.as_str(), flags, mode).map_err(os)?;
        crate::sys::fs::unlinkat(&*self.tmp, name.as_str(), AtFlags::empty()).map_err(os)?;
        Ok(fd)
    }

    fn join(self: &Arc<Self>, h: &Hash32) -> Result<Join, i32> {
        let (path, size, ranged) = {
            let mut g = lock(&self.inner);
            if g.slots.contains_key(h) {
                return Ok(Join::Cached);
            }
            if let Some(f) = g.fills.get(h).cloned() {
                g.pin(h);
                return Ok(Join::Wait(f));
            }
            let (path, size) = g.hints.get(h).cloned().ok_or(libc::EIO)?;
            let ranged = size >= RANGE_FILE_MIN
                || (size >= RANGE_FILL_MIN && g.delta_base(&path, h, size).is_none());
            (path, size, ranged)
        };
        if size > FILE_MAX {
            return Err(libc::EFBIG);
        }
        let tmp = self.new_tmp()?;
        let mut st = FillState::default();
        if ranged {
            crate::sys::fs::ftruncate(&*tmp.fd, size).map_err(os)?;
            let n = size.div_ceil(UNIT);
            let words = usize::try_from(n.div_ceil(64)).map_err(|_| libc::EFBIG)?;
            st.ranges = Some(Ranges {
                have: vec![0; words],
                req: vec![0; words],
                n,
                have_n: 0,
                err: None,
                verifying: false,
            });
        }
        let fill = Arc::new(Fill {
            h: *h,
            path,
            size,
            fd: Some(tmp.fd.clone()),
            tmp: Mutex::new(Some(tmp)),
            st: Mutex::new(st),
            cv: Condvar::new(),
            batch: false,
            ranged,
            link: AtomicU64::new(0),
        });
        let mut g = lock(&self.inner);
        if g.slots.contains_key(h) {
            return Ok(Join::Cached);
        }
        if let Some(f) = g.fills.get(h).cloned() {
            g.pin(h);
            return Ok(Join::Wait(f));
        }
        g.fills.insert(*h, fill.clone());
        g.pin(h);
        Ok(Join::Lead(fill))
    }

    fn fetch(
        self: &Arc<Self>,
        h: &Hash32,
        off: u64,
        len: u32,
        whole: bool,
        deadline: Instant,
    ) -> Result<BlobRef, i32> {
        let mut deadline = deadline;
        let mut redialed = false;
        loop {
            if let Some(r) = self.get(h) {
                return Ok(r);
            }
            let _busy = self.gate.enter();
            let fill = match self.join(h)? {
                Join::Cached => continue,
                Join::Wait(f) => f,
                Join::Lead(f) => {
                    self.evict();
                    self.start(&f, deadline);
                    f
                }
            };
            return match self.wait_fill(&fill, off, len, whole, deadline) {
                Ok(true) => {
                    let r = self.get(h).ok_or(libc::EIO);
                    self.unpin(h);
                    r
                }
                Ok(false) => match fill.fd.clone() {
                    Some(fd) => Ok(BlobRef {
                        s: self.clone(),
                        h: *h,
                        size: fill.size,
                        fd,
                        complete: false,
                        epoch: 0,
                    }),
                    None => {
                        self.unpin(h);
                        Err(libc::EIO)
                    }
                },
                Err(e) => {
                    self.unpin(h);
                    // a failed or slow prefetch batch is not this reader's failure: fresh wait, own fetch
                    if fill.batch {
                        // a batch the host never answers would hold its fill forever; the retry leads its own
                        let mut g = lock(&self.inner);
                        if g.fills.get(h).is_some_and(|f| Arc::ptr_eq(f, &fill)) {
                            g.fills.remove(h);
                        }
                        drop(g);
                        if !redialed {
                            deadline = redial(deadline);
                            redialed = true;
                        }
                        if Instant::now() < deadline {
                            continue;
                        }
                    }
                    if e == DROPPED {
                        if !redialed {
                            deadline = redial(deadline);
                            redialed = true;
                        }
                        if self
                            .remote
                            .newer(fill.link.load(Ordering::Acquire), deadline)
                            .is_ok()
                        {
                            continue;
                        }
                        return Err(libc::EIO);
                    }
                    Err(e)
                }
            };
        }
    }

    fn begin_batch(&self, items: &[(RelPath, Hash32, u64)]) -> Vec<Arc<Fill>> {
        let mut out = Vec::with_capacity(items.len());
        let mut g = lock(&self.inner);
        for (path, h, size) in items {
            if *size == 0
                || *size >= RANGE_FILE_MIN
                || g.slots.contains_key(h)
                || g.fills.contains_key(h)
            {
                continue;
            }
            let fill = Arc::new(Fill {
                h: *h,
                path: path.clone(),
                size: *size,
                fd: None,
                tmp: Mutex::new(None),
                st: Mutex::new(FillState::default()),
                cv: Condvar::new(),
                batch: true,
                ranged: false,
                link: AtomicU64::new(0),
            });
            g.fills.insert(*h, fill.clone());
            out.push(fill);
        }
        out
    }

    // never lets bytes reach blobs/ unless they hash to what the fill was registered for
    fn land_one(&self, fill: &Arc<Fill>, data: &[u8]) -> bool {
        // a fill a reader gave up on may have a fetch of its own by now, which owns the final name
        let ours = lock(&self.inner)
            .fills
            .get(&fill.h)
            .is_some_and(|f| Arc::ptr_eq(f, fill));
        let r = if !ours
            || data.len() as u64 != fill.size
            || blake3::hash(data).as_bytes() != &fill.h
        {
            Err(libc::EIO)
        } else {
            self.write_final(&fill.h, data)
        };
        self.complete(fill, r);
        lock(&fill.st).done == Some(Ok(()))
    }

    // verified bytes go straight to the final name: a torn file left by a crash fails the startup size or hash check
    fn write_final(&self, h: &Hash32, data: &[u8]) -> Result<(), i32> {
        let name = hex(h);
        let dir = self.shard(h)?;
        let create = || {
            crate::sys::fs::openat(
                dir,
                hex_str(&name),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
        };
        let fd = match create() {
            Ok(fd) => fd,
            Err(Errno::EXIST) => {
                if lock(&self.inner).slots.contains_key(h) {
                    return Ok(());
                }
                // only one fill per hash runs, so a name nobody published is a leftover
                let _ = crate::sys::fs::unlinkat(dir, hex_str(&name), AtFlags::empty());
                create().map_err(os)?
            }
            Err(e) => return Err(os(e)),
        };
        if let Err(e) = pwrite_all(fd.as_fd(), data, 0) {
            drop(fd);
            let _ = crate::sys::fs::unlinkat(dir, hex_str(&name), AtFlags::empty());
            return Err(io_errno(&e));
        }
        Ok(())
    }

    fn start(self: &Arc<Self>, fill: &Arc<Fill>, deadline: Instant) {
        if fill.size == 0 {
            let r = if fill.h == empty_hash() {
                Ok(())
            } else {
                Err(libc::EIO)
            };
            return self.complete(fill, r);
        }
        if fill.ranged {
            return;
        }
        if let Some(old) = self.delta_base(fill) {
            let r = self.fetch_delta(fill, &old, deadline);
            return self.complete(fill, r);
        }
        self.fetch_stream(fill, deadline);
    }

    fn delta_base(self: &Arc<Self>, fill: &Fill) -> Option<BlobRef> {
        let old = lock(&self.inner).delta_base(&fill.path, &fill.h, fill.size)?;
        self.get(&old)
    }

    fn fetch_delta(
        self: &Arc<Self>,
        fill: &Arc<Fill>,
        old: &BlobRef,
        deadline: Instant,
    ) -> Result<(), i32> {
        let have = delta::sigs(&old.read_all(DELTA_CAP)?);
        if have.is_empty() {
            return self.fetch_blocking(fill, None, deadline);
        }
        self.fetch_blocking(fill, Some((have, old)), deadline)
    }

    // runs on the calling thread; used for delta fetches and when the in-flight table is full
    fn fetch_blocking(
        self: &Arc<Self>,
        fill: &Arc<Fill>,
        have: Option<(Vec<ChunkSig>, &BlobRef)>,
        deadline: Instant,
    ) -> Result<(), i32> {
        let mut deadline = deadline;
        let mut long = deadline.max(fill_deadline(fill.size));
        let (mut sigs, old) = match have {
            Some((s, o)) => (Some(s), Some(o)),
            None => (None, None),
        };
        let marks = old.is_none();
        let (mut gen_seen, mut remote) = self.remote.get(deadline)?;
        let mut redialed = false;
        loop {
            fill.link.store(gen_seen, Ordering::Release);
            let p = Arc::new(Progress::default());
            let sink = Box::new(FillSink::new(self, fill.clone(), p.clone(), marks));
            let op = Op::Fetch {
                path: fill.path.clone(),
                want: Some(Want::Hash(fill.h)),
                have: sigs.take(),
                range: None,
            };
            match remote.call_stream(op, sink, long) {
                Ok(reply) => {
                    self.lander.flush();
                    return self.land(fill, &p, reply, old);
                }
                Err(RpcError::Closed) => {
                    if !redialed {
                        deadline = redial(deadline);
                        long = long.max(deadline);
                        redialed = true;
                    }
                    (gen_seen, remote) = self.remote.newer(gen_seen, deadline)?;
                }
                Err(e) => return Err(rpc_errno(&e)),
            }
        }
    }

    fn fetch_stream(self: &Arc<Self>, fill: &Arc<Fill>, deadline: Instant) {
        let mut deadline = deadline;
        let mut cur = match self.remote.get(deadline) {
            Ok(r) => r,
            Err(e) => return self.complete(fill, Err(e)),
        };
        let mut redialed = false;
        loop {
            let (gen_seen, remote) = cur;
            fill.link.store(gen_seen, Ordering::Release);
            let p = Arc::new(Progress::default());
            let sink = Box::new(FillSink::new(self, fill.clone(), p.clone(), true));
            let op = Op::Fetch {
                path: fill.path.clone(),
                want: Some(Want::Hash(fill.h)),
                have: None,
                range: None,
            };
            let (s, f) = (self.clone(), fill.clone());
            // queued behind the fill's own chunk writes, so it sees all of them
            let done: Done = Box::new(move |r: Result<Reply, RpcError>| {
                let ls = s.clone();
                s.lander.run(Box::new(move || {
                    let r = r
                        .map_err(|e| fill_errno(&e))
                        .and_then(|reply| ls.land(&f, &p, reply, None));
                    ls.complete(&f, r);
                }));
            });
            match remote.submit_stream(op, sink, done) {
                Ok(_) => return,
                Err(RpcError::Busy) => {
                    let r = self.fetch_blocking(fill, None, deadline);
                    return self.complete(fill, r);
                }
                Err(RpcError::Closed) => {
                    if !redialed {
                        deadline = redial(deadline);
                        redialed = true;
                    }
                    match self.remote.newer(gen_seen, deadline) {
                        Ok(n) => cur = n,
                        Err(e) => return self.complete(fill, Err(e)),
                    }
                }
                Err(e) => return self.complete(fill, Err(rpc_errno(&e))),
            }
        }
    }

    // checks a fetch reply against the wanted hash; never lets unverified bytes reach blobs/
    fn land(
        &self,
        fill: &Fill,
        p: &Progress,
        reply: Reply,
        old: Option<&BlobRef>,
    ) -> Result<(), i32> {
        let Reply::Blob { body, .. } = reply else {
            return Err(libc::EIO);
        };
        let fd = fill.fd()?;
        let got = match body {
            Body::Empty if fill.size == 0 => empty_hash(),
            Body::Inline(b) if b.0.len() as u64 == fill.size => {
                pwrite_all(fd, &b.0, 0).map_err(|e| io_errno(&e))?;
                *blake3::hash(&b.0).as_bytes()
            }
            Body::Stream { len } if len == fill.size && p.got() == len => {
                if len == 0 {
                    empty_hash()
                } else {
                    lock(&p.hash).take().ok_or(libc::EIO)?
                }
            }
            Body::Delta { ops, data_len } => {
                let old = old.ok_or(libc::EIO)?;
                if p.got() != data_len {
                    return Err(libc::EIO);
                }
                let total =
                    delta::check(&ops, old.size, data_len, fill.size).map_err(|_| libc::EIO)?;
                if total != fill.size {
                    return Err(libc::EIO);
                }
                let mut out = self.new_tmp()?;
                apply_files(old.fd(), fd, out.fd(), &ops)?;
                if hash_fd(out.fd(), fill.size)? != fill.h {
                    return Err(libc::EIO);
                }
                out.ver = Some(Version {
                    hash: fill.h,
                    size: fill.size,
                });
                *lock(&fill.tmp) = Some(out);
                return Ok(());
            }
            _ => return Err(libc::EIO),
        };
        if got == fill.h {
            Ok(())
        } else {
            Err(libc::EIO)
        }
    }

    fn publish_fill(&self, fill: &Arc<Fill>) -> Result<(), i32> {
        let t = lock(&fill.tmp).take();
        match t {
            Some(mut t) => self.rename_in(&mut t, &fill.h)?,
            // a batch fill wrote its final name already
            None if fill.fd.is_none() => {}
            None => return Err(libc::EIO),
        }
        let mut g = lock(&self.inner);
        g.add(fill.h, fill.size, Some(fill.path.clone()));
        if g.fills.get(&fill.h).is_some_and(|f| Arc::ptr_eq(f, fill)) {
            g.fills.remove(&fill.h);
        }
        Ok(())
    }

    fn complete(&self, fill: &Arc<Fill>, r: Result<(), i32>) {
        if lock(&fill.st).done.is_some() {
            return;
        }
        let r = r.and_then(|()| self.publish_fill(fill));
        if r.is_err() {
            let dead = lock(&fill.tmp).take();
            {
                let mut g = lock(&self.inner);
                if g.fills.get(&fill.h).is_some_and(|f| Arc::ptr_eq(f, fill)) {
                    g.fills.remove(&fill.h);
                }
            }
            drop(dead);
        }
        let mut st = lock(&fill.st);
        if st.done.is_none() {
            st.done = Some(r);
        }
        let wake = st.waiting > 0;
        drop(st);
        if wake {
            fill.cv.notify_all();
        }
    }

    // Ok(false): the asked range is readable from the fill file; Ok(true): the blob is published
    fn wait_fill(
        self: &Arc<Self>,
        fill: &Arc<Fill>,
        off: u64,
        len: u32,
        whole: bool,
        deadline: Instant,
    ) -> Result<bool, i32> {
        let (start, end) = if whole {
            (0, fill.size)
        } else {
            (
                off.min(fill.size),
                off.saturating_add(u64::from(len)).min(fill.size),
            )
        };
        let mut asked = false;
        let mut st = lock(&fill.st);
        loop {
            if let Some(r) = st.done {
                return r.map(|()| true);
            }
            let mark = st.mark;
            match st.ranges.as_mut() {
                None => {
                    if !whole && fill.fd.is_some() && (start >= end || end <= mark) {
                        return Ok(false);
                    }
                }
                Some(rg) => {
                    if rg.have_n == rg.n {
                        if !rg.verifying {
                            rg.verifying = true;
                            drop(st);
                            let r = fill
                                .fd()
                                .and_then(|fd| hash_fd(fd, fill.size))
                                .and_then(|h| if h == fill.h { Ok(()) } else { Err(libc::EIO) });
                            self.complete(fill, r);
                            st = lock(&fill.st);
                            continue;
                        }
                    } else if start < end {
                        let (u0, u1) = (start / UNIT, (end - 1) / UNIT);
                        if !whole && (u0..=u1).all(|u| bit(&rg.have, u)) {
                            return Ok(false);
                        }
                        let mut need = Vec::new();
                        for u in u0..=u1 {
                            if !bit(&rg.have, u) && !bit(&rg.req, u) {
                                if asked {
                                    return Err(rg.err.unwrap_or(libc::EIO));
                                }
                                set_bit(&mut rg.req, u, true);
                                need.push(u);
                            }
                        }
                        let own = !need.is_empty();
                        // sequential readers find the next units already on the way
                        if !whole && rg.err.is_none() {
                            for u in u1 + 1..rg.n.min(u1 + 1 + AHEAD) {
                                if !bit(&rg.have, u) && !bit(&rg.req, u) {
                                    set_bit(&mut rg.req, u, true);
                                    need.push(u);
                                }
                            }
                        }
                        if !need.is_empty() {
                            asked |= own;
                            drop(st);
                            for u in need {
                                self.request_unit(fill, u, deadline);
                            }
                            st = lock(&fill.st);
                            continue;
                        }
                    } else {
                        return Ok(false);
                    }
                }
            }
            st.waiting += 1;
            let (g, alive) = wait_until(&fill.cv, st, deadline);
            st = g;
            st.waiting -= 1;
            if !alive {
                return Err(libc::EIO);
            }
        }
    }

    fn request_unit(self: &Arc<Self>, fill: &Arc<Fill>, u: u64, deadline: Instant) {
        let uoff = u * UNIT;
        let ulen = fill.size.saturating_sub(uoff).min(UNIT);
        let op = || Op::Fetch {
            path: fill.path.clone(),
            want: Some(Want::Hash(fill.h)),
            have: None,
            range: Some((uoff, ulen as u32)),
        };
        let stream = || {
            let landed = Arc::new(AtomicU64::new(0));
            let sink = Box::new(RangeSink {
                fill: fill.clone(),
                landed: landed.clone(),
                base: uoff,
                limit: ulen,
                written: 0,
                pending: Vec::new(),
            });
            (landed, sink)
        };
        let issued = (|| -> Result<Option<Result<(), i32>>, i32> {
            let (gen_seen, remote) = self.remote.get(deadline)?;
            fill.link.store(gen_seen, Ordering::Release);
            let (landed, sink) = stream();
            let (s, f) = (self.clone(), fill.clone());
            let done: Done = Box::new(move |r: Result<Reply, RpcError>| {
                let r = s.unit_result(&f, uoff, ulen, &landed, r);
                s.unit_landed(&f, u, r);
            });
            match remote.submit_stream(op(), sink, done) {
                Ok(_) => Ok(None),
                Err(RpcError::Busy) => {
                    let (landed, sink) = stream();
                    let r = remote.call_stream(op(), sink, deadline.max(fill_deadline(ulen)));
                    Ok(Some(self.unit_result(fill, uoff, ulen, &landed, r)))
                }
                Err(e) => Err(fill_errno(&e)),
            }
        })();
        match issued {
            Ok(None) => {}
            Ok(Some(r)) => self.unit_landed(fill, u, r),
            Err(e) => self.unit_landed(fill, u, Err(e)),
        }
    }

    fn unit_result(
        &self,
        fill: &Fill,
        uoff: u64,
        ulen: u64,
        landed: &AtomicU64,
        r: Result<Reply, RpcError>,
    ) -> Result<(), i32> {
        match r.map_err(|e| fill_errno(&e))? {
            Reply::Blob {
                body: Body::Stream { len },
                ..
            } if len == ulen && landed.load(Ordering::Acquire) == ulen => Ok(()),
            Reply::Blob {
                body: Body::Inline(b),
                ..
            } if b.0.len() as u64 == ulen => fill
                .fd()
                .and_then(|fd| pwrite_all(fd, &b.0, uoff).map_err(|e| io_errno(&e))),
            _ => Err(libc::EIO),
        }
    }

    fn unit_landed(&self, fill: &Fill, u: u64, r: Result<(), i32>) {
        let mut st = lock(&fill.st);
        if let Some(rg) = st.ranges.as_mut() {
            set_bit(&mut rg.req, u, false);
            match r {
                Ok(()) => {
                    if !bit(&rg.have, u) {
                        set_bit(&mut rg.have, u, true);
                        rg.have_n += 1;
                    }
                    if rg.err == Some(DROPPED) {
                        rg.err = None;
                    }
                }
                Err(e) => rg.err = Some(e),
            }
        }
        let wake = st.waiting > 0;
        drop(st);
        if wake {
            fill.cv.notify_all();
        }
    }

    // victims move aside by rename under the lock and are unlinked after it, so a re-fetch of the hash cannot lose its new file
    fn evict(&self) -> u64 {
        let mut doomed: Vec<String> = Vec::new();
        let mut dropped: Vec<Arc<Fill>> = Vec::new();
        let mut gone: Vec<Hash32> = Vec::new();
        let freed = {
            let mut guard = lock(&self.inner);
            let g = &mut *guard;
            if g.bytes <= self.cap {
                return 0;
            }
            let target = self.cap - self.cap / 20;
            let now = Instant::now();
            let mut victims = Vec::new();
            let mut left = g.bytes;
            // recently opened blobs go only when nothing else gets the cache under its cap
            for recent in [false, true] {
                for h in g.lru.values().take(EVICT_SCAN) {
                    if left <= target {
                        break;
                    }
                    if g.pins.contains_key(h) {
                        continue;
                    }
                    let Some(s) = g.slots.get(h) else { continue };
                    let fresh = s
                        .opened
                        .is_some_and(|o| now.saturating_duration_since(o) < RECENT_PIN);
                    if fresh != recent {
                        continue;
                    }
                    left = left.saturating_sub(s.size);
                    victims.push(*h);
                }
            }
            let mut freed = 0;
            for h in &victims {
                let name = hex(h);
                let Ok(dir) = self.shard(h) else { continue };
                let aside = self.tmp_name();
                match crate::sys::fs::renameat(dir, hex_str(&name), &*self.tmp, aside.as_str()) {
                    Ok(()) => doomed.push(aside),
                    Err(Errno::NOENT) => {}
                    Err(_) => continue,
                }
                if let Some(s) = g.remove(h) {
                    freed += s.size;
                    gone.push(*h);
                }
            }
            // partial range fills hold disk too; idle ones go once slots alone cannot get under the cap
            if g.bytes > target {
                let idle: Vec<Hash32> = g
                    .fills
                    .iter()
                    .filter(|(h, f)| {
                        f.ranged && !g.pins.contains_key(*h) && Arc::strong_count(f) == 1
                    })
                    .map(|(h, _)| *h)
                    .collect();
                for h in idle {
                    dropped.extend(g.fills.remove(&h));
                }
            }
            freed
        };
        drop(dropped);
        if !gone.is_empty() {
            self.ram_drop(&gone);
        }
        for name in &doomed {
            let _ = crate::sys::fs::unlinkat(&*self.tmp, name.as_str(), AtFlags::empty());
        }
        freed
    }

    fn save(&self) -> io::Result<()> {
        let entries: Vec<(Hash32, u64, u64)> = {
            let mut g = lock(&self.inner);
            if !g.dirty {
                return Ok(());
            }
            g.dirty = false;
            g.lru
                .iter()
                .filter_map(|(&t, h)| g.slots.get(h).map(|s| (*h, s.size, t)))
                .collect()
        };
        let r = persist::save_lru(&self.dir.join(LRU_FILE), &entries);
        if r.is_err() {
            lock(&self.inner).dirty = true;
        }
        r
    }
}

fn subdir(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    match crate::sys::fs::mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(crate::sys::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn sweep(dir: &OwnedFd) -> io::Result<()> {
    let mut ents = Vec::new();
    sys::read_dir_plus(dir.as_fd(), &mut ents)?;
    for e in ents {
        let _ = crate::sys::fs::unlinkat(dir, e.name.as_str(), AtFlags::empty());
    }
    Ok(())
}

fn auto_cap(root: &OwnedFd, used: u64) -> u64 {
    match crate::sys::capacity::avail_bytes_fd(root.as_fd()) {
        Ok(avail) => {
            let room = avail.saturating_add(used);
            // on a filesystem smaller than the usual floor the cap stays well inside it, or fills would hit ENOSPC
            (room / 5).clamp(CAP_MIN.min(room / 2), CAP_MAX)
        }
        Err(_) => CAP_MIN,
    }
}

// a FetchMany in flight; dropping it unlanded fails its fills so waiting readers fetch on their own
pub struct Batch {
    s: Arc<Shared>,
    fills: Vec<Arc<Fill>>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.fills.is_empty()
    }

    pub fn len(&self) -> usize {
        self.fills.len()
    }

    pub fn request(&self) -> Vec<(RelPath, Want)> {
        self.fills
            .iter()
            .map(|f| (f.path.clone(), Want::Hash(f.h)))
            .collect()
    }

    // the host answers in request order and may stop early; anything unanswered or mismatched fails
    pub fn land(mut self, items: Vec<BlobItem>) -> usize {
        let fills = std::mem::take(&mut self.fills);
        let mut got = items.into_iter();
        let mut ok = Vec::with_capacity(fills.len());
        for f in fills {
            match got.next() {
                Some((p, Ok((h, b)))) if p == f.path && h == f.h => ok.push((f, b)),
                _ => self.s.complete(&f, Err(libc::EIO)),
            }
        }
        let s = &*self.s;
        let land = |part: &[(Arc<Fill>, Bytes)]| -> usize {
            part.iter()
                .map(|(f, b)| usize::from(s.land_one(f, &b.0)))
                .sum()
        };
        // hashing and writing a batch is the warm-up's critical path: big ones spread over short-lived scoped threads
        let n = ok.len().div_ceil(LANDERS).max(LAND_SPLIT);
        let mut parts = ok.chunks(n);
        let Some(first) = parts.next() else { return 0 };
        std::thread::scope(|sc| {
            let others: Vec<_> = parts
                .map(|p| {
                    (
                        p,
                        std::thread::Builder::new()
                            .name("proj-land".into())
                            .spawn_scoped(sc, move || land(p)),
                    )
                })
                .collect();
            let mut landed = land(first);
            for (p, h) in others {
                landed += match h {
                    Ok(h) => h.join().unwrap_or(0),
                    Err(_) => land(p),
                };
            }
            landed
        })
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        for f in std::mem::take(&mut self.fills) {
            self.s.complete(&f, Err(libc::EIO));
        }
    }
}

// holds a pin for as long as it lives, so eviction never removes a blob that is being read
pub struct BlobRef {
    s: Arc<Shared>,
    h: Hash32,
    size: u64,
    fd: Arc<OwnedFd>,
    complete: bool,
    // the memory tier's epoch when the blob was found in the index
    epoch: u64,
}

impl BlobRef {
    pub fn hash(&self) -> &Hash32 {
        &self.h
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn shared_fd(&self) -> Arc<OwnedFd> {
        self.fd.clone()
    }

    // false while the blob is still filling: only the range that was waited for is valid, never use it for passthrough
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn read_at(&self, buf: &mut [u8], off: u64) -> Result<usize, i32> {
        let room = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        let b = buf.get_mut(..room).unwrap_or_default();
        pread_full(self.fd(), b, off).map_err(|e| io_errno(&e))
    }

    pub fn read_all(&self, cap: u64) -> Result<Vec<u8>, i32> {
        if !self.complete {
            return Err(libc::EAGAIN);
        }
        read_len(self.fd(), self.size, cap)
    }

    // the bytes of off..off+len from the memory tier, loading the blob into it on a first read; None means read the disk tier
    pub fn ram_slice(&self, off: u64, len: usize) -> Option<RamSlice> {
        if !self.complete {
            return None;
        }
        let ram = self.s.ram.get()?;
        let data = ram.fetch(&self.h, self.size, self.epoch, || {
            read_shared(self.fd(), self.size).ok()
        })?;
        Some(RamSlice::new(data, off, len))
    }
}

impl Clone for BlobRef {
    fn clone(&self) -> Self {
        lock(&self.s.inner).pin(&self.h);
        Self {
            s: self.s.clone(),
            h: self.h,
            size: self.size,
            fd: self.fd.clone(),
            complete: self.complete,
            epoch: self.epoch,
        }
    }
}

impl Drop for BlobRef {
    fn drop(&mut self) {
        self.s.unpin(&self.h);
    }
}

pub struct Pin {
    s: Arc<Shared>,
    h: Hash32,
}

impl Drop for Pin {
    fn drop(&mut self) {
        self.s.unpin(&self.h);
    }
}

pub struct BlobCache {
    s: Arc<Shared>,
    _verifier: Option<Verifier>,
}

// what was handed to the landing thread is on disk before the cache is let go
impl Drop for BlobCache {
    fn drop(&mut self) {
        self.s.lander.flush();
    }
}

// requests waiting for a place in the window
type Queue<T> = VecDeque<(T, Op)>;

// requests of a window that have been sent and not answered, by position
type Flying<T> = FxHashMap<usize, (T, Op, ReqId)>;

// hashes the blobs found on disk at startup, most recently used first, so opens find them verified
struct Verifier {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Verifier {
    fn start(s: &Arc<Shared>) -> Option<Self> {
        let todo = lock(&s.inner).unverified();
        if todo.is_empty() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (weak, st) = (Arc::downgrade(s), stop.clone());
        let join = std::thread::Builder::new()
            .name("proj-verify".into())
            .spawn(move || {
                super::prefetch::lower_priority();
                for h in todo {
                    if st.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(s) = weak.upgrade() else { return };
                    s.verify_idle(&h, &st);
                }
            })
            .ok()?;
        Some(Self {
            stop,
            join: Some(join),
        })
    }
}

impl Drop for Verifier {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl BlobCache {
    pub fn open(cfg: &CacheConfig, remote: Arc<RemoteSlot>) -> io::Result<Self> {
        crate::sys::private::create_dir(&cfg.dir)?;
        let root = crate::sys::fs::open(
            cfg.dir.as_path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let lock = crate::sys::lock_dir(root.as_fd()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "the blob cache is in use by another proj process",
            )
        })?;
        let tmp = subdir(&root, "tmp")?;
        let blobs = subdir(&root, "blobs")?;
        sweep(&tmp)?;
        let mut shards = Vec::with_capacity(256);
        for i in 0..=255u8 {
            let name = [HEX[usize::from(i >> 4)], HEX[usize::from(i & 15)]];
            shards.push(subdir(&blobs, hex_str(&name))?);
        }
        let known: FxHashMap<Hash32, (u64, u64)> = persist::load_lru(&cfg.dir.join(LRU_FILE))
            .unwrap_or_default()
            .into_iter()
            .map(|(h, s, u)| (h, (s, u)))
            .collect();
        let mut found: Vec<(u64, Hash32, u64)> = Vec::new();
        let mut ents = Vec::new();
        for (i, dir) in shards.iter().enumerate() {
            ents.clear();
            sys::read_dir_plus(dir.as_fd(), &mut ents)?;
            for e in &ents {
                let h = unhex(e.name.as_str().as_bytes())
                    .filter(|h| usize::from(h[0]) == i && e.kind == Some(Kind::File));
                // a size that disagrees with the persisted lru means a torn write: drop it rather than serve it
                let keep = h.and_then(|h| match known.get(&h) {
                    Some(&(size, used)) if size == e.stat.size => Some((used, h, size)),
                    Some(_) => None,
                    None => Some((0, h, e.stat.size)),
                });
                match keep {
                    Some(k) => found.push(k),
                    None => {
                        let _ = crate::sys::fs::unlinkat(dir, e.name.as_str(), AtFlags::empty());
                    }
                }
            }
        }
        found.sort_unstable_by_key(|k| k.0);
        let mut inner = Inner::default();
        for (_, h, size) in found {
            inner.tick += 1;
            inner.lru.insert(inner.tick, h);
            inner.slots.insert(
                h,
                Slot {
                    size,
                    checked: false,
                    used: inner.tick,
                    path: None,
                    opened: None,
                    fd: Weak::new(),
                },
            );
            inner.bytes = inner.bytes.saturating_add(size);
        }
        let cap = cfg.cap.unwrap_or_else(|| auto_cap(&root, inner.bytes));
        let s = Shared {
            dir: cfg.dir.clone(),
            _root: root,
            _lock: lock,
            tmp: Arc::new(tmp),
            shards,
            cap,
            inner: Mutex::new(inner),
            remote,
            gate: Gate::default(),
            names: AtomicU64::new(0),
            pid: std::process::id(),
            ram: OnceLock::new(),
            lander: Lander::start()?,
        };
        let s = Arc::new(s);
        let _verifier = Verifier::start(&s);
        Ok(Self { s, _verifier })
    }

    // turns the memory tier on with this cap; a second call returns the tier already running
    pub fn enable_ram(&self, cap: u64) -> Arc<RamCache> {
        self.s.ram.get_or_init(|| RamCache::new(cap)).clone()
    }

    pub fn ram_stats(&self) -> Option<RamStats> {
        self.s.ram.get().map(|r| r.stats())
    }

    // frees every memory entry; the disk tier is untouched
    pub fn drop_ram(&self) {
        if let Some(r) = self.s.ram.get() {
            r.clear();
        }
    }

    pub fn get(&self, h: &Hash32) -> Option<BlobRef> {
        self.s.get(h)
    }

    // needs a prior note() (or use fetch_at) so the cache knows which path serves the hash
    pub fn fetch_or_wait(
        &self,
        h: &Hash32,
        off: u64,
        len: u32,
        deadline: Instant,
    ) -> Result<BlobRef, i32> {
        self.s.fetch(h, off, len, false, deadline)
    }

    pub fn pin(&self, h: &Hash32) -> bool {
        let mut g = lock(&self.s.inner);
        if g.slots.contains_key(h) || g.fills.contains_key(h) {
            g.pin(h);
            true
        } else {
            false
        }
    }

    pub fn unpin(&self, h: &Hash32) {
        self.s.unpin(h);
    }

    pub fn note(&self, h: &Hash32, path: &RelPath, size: u64) {
        let mut g = lock(&self.s.inner);
        if g.slots.contains_key(h) {
            return;
        }
        if g.hints.len() >= HINTS_MAX && !g.hints.contains_key(h) {
            g.hints.clear();
        }
        g.hints.insert(*h, (path.clone(), size));
    }

    pub fn fetch_at(
        &self,
        h: &Hash32,
        path: &RelPath,
        size: u64,
        off: u64,
        len: u32,
        deadline: Instant,
    ) -> Result<BlobRef, i32> {
        if let Some(r) = self.s.get(h) {
            return Ok(r);
        }
        self.note(h, path, size);
        self.s.fetch(h, off, len, false, deadline)
    }

    pub fn fetch_whole(
        &self,
        h: &Hash32,
        path: &RelPath,
        size: u64,
        deadline: Instant,
    ) -> Result<BlobRef, i32> {
        if let Some(r) = self.s.get(h) {
            return Ok(r);
        }
        self.note(h, path, size);
        if size >= RANGE_FILL_MIN {
            let mut off = 0;
            while off < size {
                let r = self.s.fetch(h, off, RANGE_UNIT, false, deadline)?;
                if r.is_complete() {
                    return Ok(r);
                }
                off += UNIT;
            }
        }
        self.s.fetch(h, 0, 0, true, deadline)
    }

    // a verified blob pinned and marked opened under one lock without opening its file: page-cache hits never read
    pub fn open_hit(&self, h: &Hash32) -> Option<Pin> {
        let mut guard = lock(&self.s.inner);
        let g = &mut *guard;
        let s = g.slots.get_mut(h).filter(|s| s.checked)?;
        s.opened = Some(Instant::now());
        g.touch(h);
        g.pin(h);
        Some(Pin {
            s: self.s.clone(),
            h: *h,
        })
    }

    // marks the read_ver blob of an open so eviction keeps it for the atomic-save merge window
    pub fn note_open(&self, h: &Hash32) {
        if let Some(s) = lock(&self.s.inner).slots.get_mut(h) {
            s.opened = Some(Instant::now());
        }
    }

    pub fn contains(&self, h: &Hash32) -> bool {
        lock(&self.s.inner).slots.contains_key(h)
    }

    // whether get() would hand out the blob: a verified one is answered under the lock without opening its file
    pub fn has_verified(&self, h: &Hash32) -> bool {
        let checked = lock(&self.s.inner).slots.get(h).map(|s| s.checked);
        match checked {
            Some(true) => true,
            Some(false) => self.s.get(h).is_some(),
            None => false,
        }
    }

    // cached, or a fill for it is already on its way
    pub fn held(&self, h: &Hash32) -> bool {
        let g = lock(&self.s.inner);
        g.slots.contains_key(h) || g.fills.contains_key(h)
    }

    pub fn insert_bytes(&self, h: &Hash32, data: &[u8], path: Option<&RelPath>) -> Result<(), i32> {
        self.s.insert_bytes(h, data, path)
    }

    // names the version a pending host entry holds; inline bytes are stored only if they hash to the claimed hash
    pub fn resolve(
        &self,
        path: &RelPath,
        at: VerKey,
        inline: bool,
        deadline: Instant,
    ) -> Result<Version, i32> {
        let op = Op::Resolve {
            path: path.clone(),
            at,
            inline,
        };
        let Reply::Blob { meta, body } = self.s.call(op, deadline)? else {
            return Err(libc::EIO);
        };
        let hash = meta.hash.ok_or(libc::EIO)?;
        if meta.kind != Kind::File || meta.size != at.size {
            return Err(libc::EIO);
        }
        match body {
            Body::Inline(b) if b.0.len() as u64 == at.size => {
                self.s.insert_bytes(&hash, &b.0, Some(path))?;
            }
            Body::Empty if at.size == 0 => self.s.insert_bytes(&hash, &[], Some(path))?,
            // not inlined: only the hash is learned and the bytes are fetched by it later
            Body::Empty => {}
            _ => return Err(libc::EIO),
        }
        Ok(Version {
            hash,
            size: at.size,
        })
    }

    pub fn pull_hashes(
        &self,
        index: IndexId,
        items: &[(RelPath, Seq)],
        deadline: Instant,
    ) -> Result<Vec<Option<Hash32>>, i32> {
        let parts: Vec<_> = items.chunks(BATCH_MAX).collect();
        let mut got: Vec<Option<Result<Vec<Option<Hash32>>, i32>>> =
            parts.iter().map(|_| None).collect();
        let queue = parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                let op = Op::Hashes {
                    index,
                    items: part.to_vec(),
                };
                (i, op)
            })
            .collect();
        self.s
            .call_window(queue, PART_WINDOW, deadline, &mut |i, r, _| {
                got[i] = Some(r.and_then(|reply| match reply {
                    Reply::Hashes { items } if items.len() == parts[i].len() => Ok(items),
                    _ => Err(libc::EIO),
                }));
            });
        let mut out = Vec::with_capacity(items.len());
        for r in got {
            out.extend(r.unwrap_or(Err(libc::EIO))?);
        }
        Ok(out)
    }

    // every blob is stored only after its bytes hash to what the host sent; one result per item, in order
    pub fn fetch_many_ver(
        &self,
        items: &[(RelPath, VerKey)],
        deadline: Instant,
    ) -> Vec<(RelPath, Result<Version, i32>)> {
        let mut parts = VecDeque::new();
        let mut a = 0;
        while a < items.len() {
            let (mut n, mut bytes) = (0, 0u64);
            for (_, k) in &items[a..] {
                let full = n >= VER_PART_ITEMS || bytes.saturating_add(k.size) > VER_PART_BYTES;
                if n > 0 && full {
                    break;
                }
                n += 1;
                bytes = bytes.saturating_add(k.size);
            }
            parts.push_back(((a, a + n), Shared::many_ver_op(&items[a..a + n])));
            a += n;
        }
        let mut got: Vec<Option<Result<Version, i32>>> = items.iter().map(|_| None).collect();
        let s = &self.s;
        s.call_window(parts, PART_WINDOW, deadline, &mut |(a, b), r, more| {
            let part = &items[a..b];
            match s.many_ver(part, r) {
                // an early stop leaves the unanswered items for another request
                Ok(results) if !results.is_empty() => {
                    let done = a + results.len();
                    for (slot, r) in got[a..done].iter_mut().zip(results) {
                        *slot = Some(r);
                    }
                    if done < b {
                        more.push_back(((done, b), Shared::many_ver_op(&items[done..b])));
                    }
                }
                Ok(_) => got[a..b].fill(Some(Err(libc::EIO))),
                Err(e) => got[a..b].fill(Some(Err(e))),
            }
        });
        items
            .iter()
            .zip(got)
            .map(|((p, _), r)| (p.clone(), r.unwrap_or(Err(libc::EIO))))
            .collect()
    }

    // an anonymous O_TMPFILE on the cache filesystem: nothing is left on disk once the last fd closes
    pub fn staging(&self) -> Result<OwnedFd, i32> {
        self.s.staging()
    }

    // the same anonymous staging file, already holding the bytes of base
    pub fn staging_from(&self, base: BorrowedFd<'_>) -> Result<OwnedFd, i32> {
        self.s.staging_from(base)
    }

    pub fn snapshot(&self, src: BorrowedFd<'_>) -> Result<(TmpBlob, Version), i32> {
        self.s.snapshot(src)
    }

    pub fn tmp_from_bytes(&self, data: &[u8]) -> Result<(TmpBlob, Version), i32> {
        self.s.tmp_from_bytes(data)
    }

    pub fn publish(&self, t: TmpBlob, path: Option<&RelPath>) -> Result<(), i32> {
        self.s.publish_tmp(t, path)
    }

    pub fn borrow(&self, fd: Arc<OwnedFd>, v: Version) -> TmpBlob {
        self.s.borrow(fd, v)
    }

    // on a full disk a passthrough write may have been cut short unseen; such a file must not commit
    pub fn room_for(&self, size: u64) -> bool {
        crate::sys::capacity::avail_bytes_fd(self.s.tmp.as_fd()).is_ok_and(|avail| avail >= size)
    }

    pub fn adopt(&self, fd: BorrowedFd<'_>, v: Version, path: Option<&RelPath>) -> Result<(), i32> {
        self.s.adopt(fd, v, path)
    }

    pub fn evict(&self) -> u64 {
        self.s.evict()
    }

    pub fn save(&self) -> io::Result<()> {
        self.s.save()
    }

    pub fn usage(&self) -> (u64, u64) {
        (lock(&self.s.inner).bytes, self.s.cap)
    }

    pub fn gate(&self) -> &Gate {
        &self.s.gate
    }

    pub fn remote(&self) -> &Arc<RemoteSlot> {
        &self.s.remote
    }

    pub fn dir(&self) -> &Path {
        &self.s.dir
    }

    // registers fills for the items not cached or in flight, so readers wait on the batch instead of fetching again
    pub fn begin_batch(&self, items: &[(RelPath, Hash32, u64)]) -> Batch {
        Batch {
            fills: self.s.begin_batch(items),
            s: self.s.clone(),
        }
    }

    #[cfg(test)]
    fn waiting(&self, h: &Hash32) -> u32 {
        let f = lock(&self.s.inner).fills.get(h).cloned();
        f.map_or(0, |f| lock(&f.st).waiting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Bytes, INLINE_MAX, Meta};
    use std::sync::atomic::AtomicUsize;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmpdir(tag: &str) -> Dir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "proj-cache-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        Dir(p)
    }

    fn names(p: &Path) -> usize {
        std::fs::read_dir(p).unwrap().count()
    }

    fn blob_path(root: &Path, h: &Hash32) -> PathBuf {
        let x = hex(h);
        let name = hex_str(&x);
        root.join("blobs").join(&name[..2]).join(name)
    }

    fn file_meta(size: u64) -> Meta {
        Meta {
            kind: Kind::File,
            perm: 0o644,
            size,
            mtime_ns: 0,
            ctime_ns: 0,
            hash: None,
            link: None,
            git_ro: false,
        }
    }

    fn wait_for(f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < end, "condition not reached");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    const FAKE_INDEX: IndexId = 77;

    // one host index entry as the fake host answers for it
    #[derive(Clone)]
    struct HostFile {
        path: RelPath,
        ver: Seq,
        data: Vec<u8>,
        known: Option<Hash32>,
        // bytes sent in place of data while the claimed hash stays the one of data
        forged: Option<Vec<u8>>,
        // size the reply meta claims instead of the real one
        meta_size: Option<u64>,
    }

    fn host_file(path: &str, ver: Seq, data: &[u8]) -> HostFile {
        HostFile {
            path: RelPath::new(path).unwrap(),
            ver,
            data: data.to_vec(),
            known: None,
            forged: None,
            meta_size: None,
        }
    }

    fn key_of(f: &HostFile) -> VerKey {
        VerKey {
            index: FAKE_INDEX,
            ver: f.ver,
            size: f.data.len() as u64,
        }
    }

    fn hash_of(data: &[u8]) -> Hash32 {
        *blake3::hash(data).as_bytes()
    }

    fn dl() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[derive(Default)]
    struct Fake {
        calls: AtomicUsize,
        rounds: AtomicUsize,
        parked: Mutex<Vec<(Box<dyn ChunkSink>, Done)>>,
        inline: Mutex<Option<Vec<u8>>>,
        files: Mutex<Vec<HostFile>>,
        // a FetchMany reply stops after this many items, as a full reply frame does
        many_limit: Mutex<Option<usize>>,
        streamed: Mutex<Vec<Op>>,
        // submitted requests wait here for the test to answer them, as a host with them all in flight
        windowed: std::sync::atomic::AtomicBool,
        queued: Mutex<Vec<(Op, Done)>>,
    }

    impl Fake {
        // answers whatever is queued until done, each batch in reverse so replies arrive out of order
        fn serve_queued(&self, done: &dyn Fn() -> bool) -> usize {
            let mut most = 0;
            let end = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < end, "requests never finished");
                let batch: Vec<_> = lock(&self.queued).drain(..).collect();
                most = most.max(batch.len());
                for (op, d) in batch.into_iter().rev() {
                    d(self.call(op, dl()));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            most
        }
    }

    impl Fake {
        // the entry only while index, ver and (when asked) size still match: anything else is a stale reference
        fn find(
            &self,
            path: &RelPath,
            index: IndexId,
            ver: Seq,
            size: Option<u64>,
        ) -> Option<HostFile> {
            lock(&self.files)
                .iter()
                .find(|f| {
                    f.path == *path
                        && index == FAKE_INDEX
                        && f.ver == ver
                        && size.is_none_or(|s| s == f.data.len() as u64)
                })
                .cloned()
        }
    }

    impl Remote for Fake {
        fn call(&self, op: Op, _d: Instant) -> Result<Reply, RpcError> {
            self.rounds.fetch_add(1, Ordering::SeqCst);
            match op {
                Op::Resolve { path, at, inline } => {
                    let f = self
                        .find(&path, at.index, at.ver, Some(at.size))
                        .ok_or(RpcError::Wire(WireErr::Gone))?;
                    let mut meta = file_meta(f.meta_size.unwrap_or(f.data.len() as u64));
                    meta.hash = Some(hash_of(&f.data));
                    let body = if inline && !f.data.is_empty() && f.data.len() <= INLINE_MAX {
                        Body::Inline(Bytes(f.forged.unwrap_or(f.data)))
                    } else {
                        Body::Empty
                    };
                    Ok(Reply::Blob { meta, body })
                }
                Op::Hashes { index, items } => Ok(Reply::Hashes {
                    items: items
                        .iter()
                        .map(|(p, v)| self.find(p, index, *v, None).and_then(|f| f.known))
                        .collect(),
                }),
                Op::FetchMany { items } => {
                    let limit = (*lock(&self.many_limit)).unwrap_or(usize::MAX);
                    let items = items
                        .into_iter()
                        .take(limit)
                        .map(|(p, w)| {
                            let r = match w {
                                Want::Ver(k) => self
                                    .find(&p, k.index, k.ver, Some(k.size))
                                    .map(|f| (hash_of(&f.data), Bytes(f.forged.unwrap_or(f.data))))
                                    .ok_or(WireErr::Gone),
                                Want::Hash(_) => Err(WireErr::Invalid),
                            };
                            (p, r)
                        })
                        .collect();
                    Ok(Reply::Blobs { items })
                }
                _ => Err(RpcError::Closed),
            }
        }
        fn call_stream(
            &self,
            _op: Op,
            _sink: Box<dyn ChunkSink>,
            _d: Instant,
        ) -> Result<Reply, RpcError> {
            Err(RpcError::Closed)
        }
        fn submit(&self, op: Op, done: Done) -> Result<ReqId, RpcError> {
            if !self.windowed.load(Ordering::SeqCst) {
                return Err(RpcError::Closed);
            }
            let mut q = lock(&self.queued);
            q.push((op, done));
            Ok(q.len() as ReqId)
        }
        fn submit_stream(
            &self,
            op: Op,
            sink: Box<dyn ChunkSink>,
            done: Done,
        ) -> Result<ReqId, RpcError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            lock(&self.streamed).push(op);
            if let Some(b) = lock(&self.inline).clone() {
                done(Ok(Reply::Blob {
                    meta: file_meta(b.len() as u64),
                    body: Body::Inline(Bytes(b)),
                }));
                return Ok(1);
            }
            lock(&self.parked).push((sink, done));
            Ok(1)
        }
        fn send_chunk(
            &self,
            _id: ReqId,
            _off: u64,
            _last: bool,
            _data: Vec<u8>,
        ) -> Result<(), RpcError> {
            Ok(())
        }
        fn cancel(&self, _id: ReqId) {}
    }

    fn open(d: &Dir, cap: u64, fake: &Arc<Fake>) -> BlobCache {
        let slot = RemoteSlot::new();
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        BlobCache::open(
            &CacheConfig {
                dir: d.0.clone(),
                cap: Some(cap),
            },
            slot,
        )
        .unwrap()
    }

    #[test]
    fn publish_is_atomic_and_rejects_hash_mismatch() {
        let d = tmpdir("pub");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let data = b"hello blob".to_vec();
        let h = *blake3::hash(&data).as_bytes();
        let wrong = *blake3::hash(b"tampered").as_bytes();
        let other = *blake3::hash(b"something else").as_bytes();

        assert_eq!(c.insert_bytes(&other, &data, None), Err(libc::EIO));
        assert!(!c.contains(&other));
        assert!(!blob_path(&d.0, &other).exists());
        assert_eq!(names(&d.0.join("tmp")), 0);

        // the host answers with bytes that do not hash to the requested id
        *lock(&fake.inline) = Some(b"TAMPERED".to_vec());
        let p = RelPath::new("a.txt").unwrap();
        let r = c.fetch_at(&wrong, &p, 8, 0, 8, Instant::now() + Duration::from_secs(5));
        assert_eq!(r.err(), Some(libc::EIO));
        assert!(!c.contains(&wrong));
        assert!(!blob_path(&d.0, &wrong).exists());
        assert_eq!(names(&d.0.join("tmp")), 0);

        c.insert_bytes(&h, &data, Some(&p)).unwrap();
        let b = c.get(&h).unwrap();
        assert!(b.is_complete());
        assert_eq!(b.read_all(1 << 20).unwrap(), data);
        assert_eq!(std::fs::read(blob_path(&d.0, &h)).unwrap(), data);
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn eviction_never_removes_pinned_blobs() {
        let d = tmpdir("evict");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 3000, &fake);
        let put = |i: u8| {
            let b = vec![i; 1000];
            let h = *blake3::hash(&b).as_bytes();
            c.insert_bytes(&h, &b, None).unwrap();
            h
        };
        let hs: Vec<Hash32> = (0..5).map(&put).collect();
        assert!(c.pin(&hs[0]));
        c.evict();
        assert!(c.contains(&hs[0]) && blob_path(&d.0, &hs[0]).exists());
        assert!(!c.contains(&hs[1]) && !c.contains(&hs[2]) && !c.contains(&hs[3]));
        assert!(!blob_path(&d.0, &hs[1]).exists());
        assert!(c.contains(&hs[4]));
        assert!(c.usage().0 <= 3000);

        c.unpin(&hs[0]);
        let held = c.get(&hs[4]).unwrap();
        let more: Vec<Hash32> = (5..7).map(&put).collect();
        c.evict();
        assert!(!c.contains(&hs[0]));
        assert!(c.contains(&hs[4]));
        assert_eq!(held.read_all(4096).unwrap(), vec![4u8; 1000]);
        assert!(c.contains(&more[1]));
        assert!(c.usage().0 <= 3000);
    }

    #[test]
    fn eviction_leaves_no_aside_files_and_an_evicted_blob_can_return() {
        let d = tmpdir("evict-aside");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 3000, &fake);
        let put = |i: u8| {
            let b = vec![i; 1000];
            let h = *blake3::hash(&b).as_bytes();
            c.insert_bytes(&h, &b, None).unwrap();
            h
        };
        let hs: Vec<Hash32> = (0..5).map(&put).collect();
        assert!(c.evict() > 0);
        assert!(!c.contains(&hs[0]) && !blob_path(&d.0, &hs[0]).exists());
        assert_eq!(names(&d.0.join("tmp")), 0);
        put(0);
        assert!(c.contains(&hs[0]));
        assert_eq!(
            std::fs::read(blob_path(&d.0, &hs[0])).unwrap(),
            vec![0u8; 1000]
        );
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn concurrent_readers_share_one_fetch() {
        let d = tmpdir("dedup");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let h = *blake3::hash(&data).as_bytes();
        let size = data.len() as u64;
        let p = RelPath::new("big.bin").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let spawn = |off: u64| {
            let (c, p) = (c.clone(), p.clone());
            std::thread::spawn(move || {
                c.fetch_at(&h, &p, size, off, 4096, deadline).map(|r| {
                    let mut b = vec![0; 4096];
                    let n = r.read_at(&mut b, off).unwrap();
                    b.truncate(n);
                    b
                })
            })
        };
        let a = spawn(0);
        wait_for(|| fake.calls.load(Ordering::SeqCst) == 1 && c.waiting(&h) == 1);
        let b = spawn(150_000);
        wait_for(|| c.waiting(&h) == 2);
        let (mut sink, done) = lock(&fake.parked).pop().unwrap();
        let mut off = 0u64;
        for part in data.chunks(64_000) {
            let last = off + part.len() as u64 == size;
            sink.chunk(off, part, last).unwrap();
            off += part.len() as u64;
        }
        drop(sink);
        done(Ok(Reply::Blob {
            meta: file_meta(size),
            body: Body::Stream { len: size },
        }));
        assert_eq!(a.join().unwrap().unwrap(), &data[..4096]);
        assert_eq!(b.join().unwrap().unwrap(), &data[150_000..154_096]);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        // the reply is landed off the reader, after the chunk writes queued ahead of it
        c.s.lander.flush();
        assert!(c.contains(&h));
        assert_eq!(std::fs::read(blob_path(&d.0, &h)).unwrap(), data);
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn a_mid_size_file_is_read_by_range_units_unless_an_older_version_is_a_delta_base() {
        let d = tmpdir("mid-range");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let path = RelPath::new("mid.bin").unwrap();
        let size = RANGE_FILL_MIN + UNIT + 5;
        assert!(size < RANGE_FILE_MIN);
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let h = hash_of(&data);
        // a read far into the file waits for its own unit, not for a stream to get there
        let off = RANGE_FILL_MIN + 100;
        let reader = {
            let (c, path) = (c.clone(), path.clone());
            std::thread::spawn(move || {
                let r = c.fetch_at(&h, &path, size, off, 4096, dl())?;
                let mut b = vec![0; 4096];
                let n = r.read_at(&mut b, off)?;
                b.truncate(n);
                Ok::<_, i32>((b, r.is_complete()))
            })
        };
        let u = off / UNIT;
        wait_for(|| lock(&fake.parked).len() == 2);
        let asked: Vec<_> = lock(&fake.streamed)
            .iter()
            .map(|op| match op {
                Op::Fetch { range, .. } => *range,
                _ => panic!("unexpected op"),
            })
            .collect();
        assert_eq!(
            asked,
            vec![
                Some((u * UNIT, RANGE_UNIT)),
                Some(((u + 1) * UNIT, (size - (u + 1) * UNIT) as u32)),
            ]
        );
        let (mut sink, done) = lock(&fake.parked).remove(0);
        let unit = &data[(u * UNIT) as usize..((u + 1) * UNIT) as usize];
        let mut at = 0;
        for part in unit.chunks(CHUNK_MAX) {
            at += part.len();
            sink.chunk(0, part, at == unit.len()).unwrap();
        }
        drop(sink);
        done(Ok(Reply::Blob {
            meta: file_meta(size),
            body: Body::Stream { len: UNIT },
        }));
        let (got, complete) = reader.join().unwrap().unwrap();
        assert!(!complete);
        assert_eq!(got, &data[off as usize..off as usize + 4096]);

        // with the file's older version cached, the fill stays one fetch so it can come as a delta
        let old: Vec<u8> = vec![1; (DELTA_MIN + 1) as usize];
        c.insert_bytes(&hash_of(&old), &old, Some(&path)).unwrap();
        let newer = hash_of(b"newer version");
        c.note(&newer, &path, size);
        let Join::Lead(fill) = c.s.join(&newer).unwrap() else {
            panic!("expected a new fill");
        };
        assert!(!fill.ranged && lock(&fill.st).ranges.is_none());
        let other = RelPath::new("other.bin").unwrap();
        let fresh = hash_of(b"no base");
        c.note(&fresh, &other, size);
        let Join::Lead(fill) = c.s.join(&fresh).unwrap() else {
            panic!("expected a new fill");
        };
        assert!(fill.ranged && lock(&fill.st).ranges.is_some());
    }

    #[test]
    fn blobs_found_at_startup_are_verified_in_the_background_and_a_tampered_one_is_dropped() {
        let d = tmpdir("verify-bg");
        let fake = Arc::new(Fake::default());
        let good = vec![5u8; 300_000];
        let bad = vec![6u8; 1000];
        let (hg, hb) = (hash_of(&good), hash_of(&bad));
        {
            let c = open(&d, 1 << 30, &fake);
            c.insert_bytes(&hg, &good, None).unwrap();
            c.insert_bytes(&hb, &bad, None).unwrap();
            c.save().unwrap();
        }
        // same size, other bytes: only hashing can tell
        std::fs::write(blob_path(&d.0, &hb), vec![7u8; 1000]).unwrap();
        let c = open(&d, 1 << 30, &fake);
        wait_for(|| {
            let g = lock(&c.s.inner);
            g.slots.get(&hg).is_some_and(|s| s.checked) && !g.slots.contains_key(&hb)
        });
        assert!(!blob_path(&d.0, &hb).exists());
        assert!(!c.has_verified(&hb));
        // a verified blob is answered under the lock: no get(), so no lru touch and no pin
        let tick = lock(&c.s.inner).tick;
        assert!(c.has_verified(&hg));
        let g = lock(&c.s.inner);
        assert_eq!(g.tick, tick);
        assert!(g.pins.is_empty());
    }

    #[test]
    fn startup_blobs_are_verified_most_recently_used_first() {
        let mut g = Inner::default();
        let hs: Vec<Hash32> = (0..4u8).map(|i| hash_of(&[i])).collect();
        for h in &hs {
            g.add(*h, 1, None);
        }
        for h in &hs[..3] {
            g.slots.get_mut(h).unwrap().checked = false;
        }
        g.touch(&hs[0]);
        assert_eq!(g.unverified(), vec![hs[0], hs[2], hs[1]]);
    }

    #[test]
    fn stream_chunks_land_off_the_reader_in_order_and_a_full_queue_holds_the_reader_back() {
        let d = tmpdir("land");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let n = LAND_QUEUE + 8;
        let data: Vec<u8> = (0..n * CHUNK_MAX).map(|i| (i % 251) as u8).collect();
        let (h, size) = (hash_of(&data), data.len() as u64);
        let path = RelPath::new("s.bin").unwrap();
        let reader = {
            let (c, path) = (c.clone(), path.clone());
            std::thread::spawn(move || {
                let r = c.fetch_at(&h, &path, size, 0, 4096, dl())?;
                let mut b = vec![0; 4096];
                let got = r.read_at(&mut b, 0)?;
                b.truncate(got);
                Ok::<_, i32>(b)
            })
        };
        wait_for(|| lock(&fake.parked).len() == 1);
        let (mut sink, done) = lock(&fake.parked).pop().unwrap();
        let fill = lock(&c.s.inner).fills.get(&h).cloned().unwrap();
        // the landing thread is held, so whatever the reader hands over waits in the queue
        let (hold, held) = crossbeam_channel::bounded::<()>(0);
        c.s.lander.run(Box::new(move || {
            let _ = held.recv();
        }));
        sink.chunk(0, &data[..CHUNK_MAX], false).unwrap();
        assert_eq!(lock(&fill.st).mark, 0);
        let feeder = {
            let data = data.clone();
            std::thread::spawn(move || {
                for (i, part) in data.chunks(CHUNK_MAX).enumerate().skip(1) {
                    sink.chunk((i * CHUNK_MAX) as u64, part, i + 1 == n)
                        .unwrap();
                }
                drop(sink);
                done(Ok(Reply::Blob {
                    meta: file_meta(size),
                    body: Body::Stream { len: size },
                }));
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!feeder.is_finished());
        assert!(!c.contains(&h));
        hold.send(()).unwrap();
        feeder.join().unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), &data[..4096]);
        wait_for(|| c.contains(&h));
        assert_eq!(std::fs::read(blob_path(&d.0, &h)).unwrap(), data);
    }

    #[test]
    fn streamed_range_batches_do_not_make_a_partial_unit_readable() {
        let d = tmpdir("range-batch");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let path = RelPath::new("big.bin").unwrap();
        let h = hash_of(path.as_str().as_bytes());
        let base = RANGE_FILE_MIN;
        let data: Vec<_> = (0..RANGE_WRITE_BATCH + 17)
            .map(|i| (i % 251 + 1) as u8)
            .collect();
        let ulen = data.len() as u64;
        c.note(&h, &path, base + ulen);
        let Join::Lead(fill) = c.s.join(&h).unwrap() else {
            panic!("expected new range fill");
        };

        c.s.request_unit(&fill, base / UNIT, dl());
        let (mut sink, done) = lock(&fake.parked).pop().unwrap();
        sink.chunk(0, &data[..CHUNK_MAX], false).unwrap();
        let fd = fill.fd().unwrap();
        let mut first = [0; 1];
        assert_eq!(pread_full(fd, &mut first, base).unwrap(), 1);
        assert_eq!(first, [0]);

        for (i, chunk) in data[..RANGE_WRITE_BATCH]
            .chunks(CHUNK_MAX)
            .enumerate()
            .skip(1)
        {
            sink.chunk((i * CHUNK_MAX) as u64, chunk, false).unwrap();
        }
        assert_eq!(pread_full(fd, &mut first, base).unwrap(), 1);
        assert_eq!(first, [data[0]]);
        assert_eq!(lock(&fill.st).ranges.as_ref().unwrap().have_n, 0);
        sink.chunk(RANGE_WRITE_BATCH as u64, &data[RANGE_WRITE_BATCH..], true)
            .unwrap();
        assert_eq!(lock(&fill.st).ranges.as_ref().unwrap().have_n, 0);
        drop(sink);
        done(Ok(Reply::Blob {
            meta: file_meta(base + ulen),
            body: Body::Stream { len: ulen },
        }));
        assert_eq!(
            c.s.wait_fill(&fill, base, ulen as u32, false, dl()),
            Ok(false)
        );
        let mut result = vec![0; data.len()];
        assert_eq!(pread_full(fd, &mut result, base).unwrap(), data.len());
        assert_eq!(result, data);
    }

    #[test]
    fn a_reader_of_a_batch_the_host_never_answers_leads_its_own_fetch() {
        let d = tmpdir("stuck-batch");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let data = b"sibling bytes".to_vec();
        let (h, size) = (hash_of(&data), data.len() as u64);
        let path = RelPath::new("s.txt").unwrap();
        // the burst went out and its reply never comes
        let batch = c.begin_batch(&[(path.clone(), h, size)]);
        assert_eq!(batch.len(), 1);
        *lock(&fake.inline) = Some(data.clone());
        let soon = Instant::now() + Duration::from_millis(100);
        let r = c.fetch_at(&h, &path, size, 0, size as u32, soon).unwrap();
        assert_eq!(r.read_all(1 << 20).unwrap(), data);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        // the burst answering late lands nothing over the reader's own fetch
        assert_eq!(batch.land(vec![(path, Ok((h, Bytes(data.clone()))))]), 0);
        assert_eq!(std::fs::read(blob_path(&d.0, &h)).unwrap(), data);
    }

    #[test]
    fn batch_lands_only_verified_blobs_and_failures_fall_back() {
        let d = tmpdir("batch");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let item = |name: &str, body: &[u8]| {
            let p = RelPath::new(name).unwrap();
            (p, *blake3::hash(body).as_bytes(), body.len() as u64)
        };
        let (a, b, x) = (b"alpha".to_vec(), b"bravo".to_vec(), b"xray!".to_vec());
        let items = [item("a", &a), item("b", &b), item("x", &x)];
        let batch = c.begin_batch(&items);
        assert_eq!(batch.request().len(), 3);
        assert_eq!(c.begin_batch(&items).len(), 0);

        // a reader of x waits on the batch, then fetches on its own once the batch fails it
        *lock(&fake.inline) = Some(x.clone());
        let (cr, px, hx) = (c.clone(), items[2].0.clone(), items[2].1);
        let deadline = Instant::now() + Duration::from_secs(10);
        let reader = std::thread::spawn(move || {
            cr.fetch_at(&hx, &px, 5, 0, 5, deadline)
                .map(|r| r.read_all(64).unwrap())
        });
        wait_for(|| c.waiting(&hx) == 1);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);

        let landed = batch.land(vec![
            (items[0].0.clone(), Ok((items[0].1, Bytes(a.clone())))),
            (
                items[1].0.clone(),
                Ok((items[1].1, Bytes(b"BRAVO".to_vec()))),
            ),
        ]);
        assert_eq!(landed, 1);
        assert!(c.contains(&items[0].1));
        assert_eq!(std::fs::read(blob_path(&d.0, &items[0].1)).unwrap(), a);
        assert!(!c.contains(&items[1].1));
        assert!(!blob_path(&d.0, &items[1].1).exists());
        assert_eq!(reader.join().unwrap().unwrap(), x);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn a_reader_outlives_two_failed_batches_in_a_row() {
        let d = tmpdir("batch-twice");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let x = b"xray!".to_vec();
        let items = [(RelPath::new("x").unwrap(), hash_of(&x), 5)];
        let hx = items[0].1;
        *lock(&fake.inline) = Some(x.clone());
        let first = c.begin_batch(&items);
        let (cr, px) = (c.clone(), items[0].0.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        let reader = std::thread::spawn(move || {
            cr.fetch_at(&hx, &px, 5, 0, 5, deadline)
                .map(|r| r.read_all(64).unwrap())
        });
        wait_for(|| c.waiting(&hx) == 1);

        // the next prefetch round registers its batch after the first failed and before the reader looks again
        let gate = lock(&c.s.gate.st);
        drop(first);
        let second = c.begin_batch(&items);
        assert_eq!(second.len(), 1);
        drop(gate);
        wait_for(|| c.waiting(&hx) == 1);
        drop(second);

        assert_eq!(reader.join().unwrap(), Ok(x));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert!(c.contains(&hx));
    }

    #[test]
    fn big_batch_lands_in_parallel_over_a_torn_leftover() {
        let d = tmpdir("bigbatch");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let bodies: Vec<Vec<u8>> = (0..100u32)
            .map(|i| format!("body {i}").into_bytes())
            .collect();
        let items: Vec<_> = bodies
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let p = RelPath::new(&format!("f{i}")).unwrap();
                (p, *blake3::hash(b).as_bytes(), b.len() as u64)
            })
            .collect();
        std::fs::write(blob_path(&d.0, &items[7].1), b"torn").unwrap();
        let batch = c.begin_batch(&items);
        let replies = items
            .iter()
            .zip(&bodies)
            .map(|(i, b)| (i.0.clone(), Ok((i.1, Bytes(b.clone())))))
            .collect();
        assert_eq!(batch.land(replies), 100);
        for (i, b) in items.iter().zip(&bodies) {
            assert!(c.contains(&i.1));
            assert_eq!(&std::fs::read(blob_path(&d.0, &i.1)).unwrap(), b);
        }
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn tampered_inline_resolve_is_rejected_and_stores_nothing() {
        let d = tmpdir("tamper");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let mut same_len = host_file("a", 1, b"original");
        same_len.forged = Some(b"TAMPERED".to_vec());
        let mut other_len = host_file("b", 1, b"original too");
        other_len.forged = Some(b"short".to_vec());
        let files = [same_len, other_len];
        *lock(&fake.files) = files.to_vec();
        for f in &files {
            let r = c.resolve(&f.path, key_of(f), true, dl());
            assert_eq!(r, Err(libc::EIO));
            assert!(!c.contains(&hash_of(&f.data)));
            assert!(!c.contains(&hash_of(f.forged.as_ref().unwrap())));
            assert!(!blob_path(&d.0, &hash_of(&f.data)).exists());
        }
        assert_eq!(c.usage().0, 0);
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn resolve_stores_verified_inline_bytes_and_maps_stale_to_estale() {
        let d = tmpdir("resolve");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let small = host_file("small", 4, b"small body");
        let empty = host_file("empty", 5, b"");
        let big = host_file("big", 6, &[7u8; INLINE_MAX + 1]);
        *lock(&fake.files) = vec![small.clone(), empty.clone(), big.clone()];

        let v = c.resolve(&small.path, key_of(&small), true, dl()).unwrap();
        assert_eq!(
            v,
            Version {
                hash: hash_of(&small.data),
                size: 10
            }
        );
        assert_eq!(c.get(&v.hash).unwrap().read_all(64).unwrap(), small.data);

        let v = c.resolve(&empty.path, key_of(&empty), true, dl()).unwrap();
        assert_eq!(v.hash, empty_hash());
        assert!(c.contains(&v.hash));

        // not inlined: the hash is learned but nothing is stored
        let v = c.resolve(&big.path, key_of(&big), true, dl()).unwrap();
        assert_eq!(v.hash, hash_of(&big.data));
        assert!(!c.contains(&v.hash));
        let other = host_file("other", 8, b"not asked inline");
        lock(&fake.files).push(other.clone());
        let v = c.resolve(&other.path, key_of(&other), false, dl()).unwrap();
        assert!(!c.contains(&v.hash));

        let mut stale = key_of(&small);
        stale.ver += 1;
        assert_eq!(
            c.resolve(&small.path, stale, true, dl()),
            Err(crate::sys::errno::ESTALE)
        );
        let mut resized = key_of(&small);
        resized.size += 1;
        assert_eq!(
            c.resolve(&small.path, resized, true, dl()),
            Err(crate::sys::errno::ESTALE)
        );
        let mut elsewhere = key_of(&small);
        elsewhere.index += 1;
        assert_eq!(
            c.resolve(&small.path, elsewhere, true, dl()),
            Err(crate::sys::errno::ESTALE)
        );
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn resolve_rejects_a_reply_size_that_differs_from_the_asked_one() {
        let d = tmpdir("resolve-size");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let mut f = host_file("a", 1, b"twelve bytes");
        f.meta_size = Some(13);
        *lock(&fake.files) = vec![f.clone()];
        assert_eq!(c.resolve(&f.path, key_of(&f), true, dl()), Err(libc::EIO));
        assert!(!c.contains(&hash_of(&f.data)));
        assert_eq!(c.usage().0, 0);
    }

    #[test]
    fn resolve_without_a_link_fails_at_the_deadline() {
        let d = tmpdir("resolve-down");
        let c = BlobCache::open(
            &CacheConfig {
                dir: d.0.clone(),
                cap: Some(1 << 30),
            },
            RemoteSlot::new(),
        )
        .unwrap();
        let f = host_file("a", 1, b"x");
        let end = Instant::now() + Duration::from_millis(30);
        assert_eq!(c.resolve(&f.path, key_of(&f), true, end), Err(libc::EIO));
    }

    #[test]
    fn fetch_many_ver_verifies_each_item_and_the_rest_still_land() {
        let d = tmpdir("many-ver");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let good = host_file("good", 1, b"good bytes");
        let mut forged = host_file("forged", 2, b"genuine!!!");
        forged.forged = Some(b"forgeries!".to_vec());
        let mut short = host_file("short", 3, b"abcdef");
        short.forged = Some(b"abc".to_vec());
        let stale = host_file("stale", 4, b"stale bytes");
        let last = host_file("last", 5, b"last bytes");
        *lock(&fake.files) = vec![
            good.clone(),
            forged.clone(),
            short.clone(),
            stale.clone(),
            last.clone(),
        ];
        let mut old = key_of(&stale);
        old.ver -= 1;
        let missing = RelPath::new("missing").unwrap();
        let items = vec![
            (good.path.clone(), key_of(&good)),
            (forged.path.clone(), key_of(&forged)),
            (short.path.clone(), key_of(&short)),
            (stale.path.clone(), old),
            (missing.clone(), key_of(&last)),
            (last.path.clone(), key_of(&last)),
        ];
        let out = c.fetch_many_ver(&items, dl());
        let paths: Vec<&RelPath> = out.iter().map(|(p, _)| p).collect();
        assert_eq!(paths, items.iter().map(|(p, _)| p).collect::<Vec<_>>());
        let res: Vec<Result<Version, i32>> = out.into_iter().map(|(_, r)| r).collect();
        assert_eq!(
            res,
            vec![
                Ok(Version {
                    hash: hash_of(&good.data),
                    size: 10
                }),
                Err(libc::EIO),
                Err(libc::EIO),
                Err(crate::sys::errno::ESTALE),
                Err(crate::sys::errno::ESTALE),
                Ok(Version {
                    hash: hash_of(&last.data),
                    size: 10
                }),
            ]
        );
        assert!(c.contains(&hash_of(&good.data)) && c.contains(&hash_of(&last.data)));
        for f in [&forged, &short] {
            assert!(!c.contains(&hash_of(&f.data)));
            assert!(!c.contains(&hash_of(f.forged.as_ref().unwrap())));
            assert!(!blob_path(&d.0, &hash_of(&f.data)).exists());
        }
        assert_eq!(
            std::fs::read(blob_path(&d.0, &hash_of(&good.data))).unwrap(),
            good.data
        );
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn fetch_many_ver_continues_after_a_reply_that_stops_early() {
        let d = tmpdir("many-ver-early");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let files: Vec<HostFile> = (0..5u64)
            .map(|i| host_file(&format!("f{i}"), i + 1, format!("body {i}").as_bytes()))
            .collect();
        *lock(&fake.files) = files.clone();
        *lock(&fake.many_limit) = Some(2);
        let items: Vec<_> = files.iter().map(|f| (f.path.clone(), key_of(f))).collect();
        let out = c.fetch_many_ver(&items, dl());
        assert_eq!(out.len(), 5);
        for ((p, r), f) in out.iter().zip(&files) {
            assert_eq!(p, &f.path);
            assert_eq!(r.map(|v| v.hash), Ok(hash_of(&f.data)));
            assert!(c.contains(&hash_of(&f.data)));
        }
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn fetch_many_ver_splits_a_long_list_into_parts() {
        let d = tmpdir("many-ver-parts");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let files: Vec<HostFile> = (0..600u64)
            .map(|i| host_file(&format!("f{i}"), i + 1, format!("body {i}").as_bytes()))
            .collect();
        *lock(&fake.files) = files.clone();
        let items: Vec<_> = files.iter().map(|f| (f.path.clone(), key_of(f))).collect();
        let out = c.fetch_many_ver(&items, dl());
        assert_eq!(out.len(), 600);
        assert!(out.iter().all(|(_, r)| r.is_ok()));
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 2);
        assert!(c.fetch_many_ver(&[], dl()).is_empty());
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn pull_hashes_keeps_order_and_none_entries() {
        let d = tmpdir("pull");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let mut a = host_file("a", 1, b"aaa");
        a.known = Some([1; 32]);
        let b = host_file("b", 2, b"bbb");
        let mut z = host_file("z", 3, b"zzz");
        z.known = Some([3; 32]);
        *lock(&fake.files) = vec![a.clone(), b.clone(), z.clone()];
        let ask = [
            (z.path.clone(), 3),
            (b.path.clone(), 2),
            (RelPath::new("unknown").unwrap(), 9),
            (a.path.clone(), 1),
            // a ver the host no longer holds has no known hash either
            (a.path.clone(), 2),
        ];
        let got = c.pull_hashes(FAKE_INDEX, &ask, dl()).unwrap();
        assert_eq!(got, vec![Some([3; 32]), None, None, Some([1; 32]), None]);
        assert_eq!(
            c.pull_hashes(FAKE_INDEX + 1, &ask[..1], dl()).unwrap(),
            vec![None]
        );
        assert!(c.pull_hashes(FAKE_INDEX, &[], dl()).unwrap().is_empty());
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn listing_parts_are_in_flight_together_and_land_in_order() {
        let d = tmpdir("window");
        let fake = Arc::new(Fake::default());
        fake.windowed.store(true, Ordering::SeqCst);
        let c = Arc::new(open(&d, 1 << 30, &fake));
        let mut files: Vec<HostFile> = (0..3u64)
            .map(|i| host_file(&format!("f{i}"), i + 1, format!("body {i}").as_bytes()))
            .collect();
        files[0].known = Some([1; 32]);
        files[2].known = Some([3; 32]);
        *lock(&fake.files) = files.clone();

        let ask: Vec<(RelPath, Seq)> = (0..3 * BATCH_MAX + 5)
            .map(|i| (files[i % 3].path.clone(), files[i % 3].ver))
            .collect();
        let pull = {
            let (c, ask) = (c.clone(), ask.clone());
            std::thread::spawn(move || c.pull_hashes(FAKE_INDEX, &ask, dl()))
        };
        wait_for(|| lock(&fake.queued).len() == PART_WINDOW);
        assert_eq!(fake.serve_queued(&|| pull.is_finished()), PART_WINDOW);
        let got = pull.join().unwrap().unwrap();
        let want: Vec<_> = (0..ask.len()).map(|i| files[i % 3].known).collect();
        assert_eq!(got, want);

        // a short reply asks again for the rest of its part, wherever it is in the window
        *lock(&fake.many_limit) = Some(VER_PART_ITEMS / 2);
        let many: Vec<HostFile> = (0..3 * VER_PART_ITEMS as u64)
            .map(|i| host_file(&format!("m{i}"), i + 1, format!("many {i}").as_bytes()))
            .collect();
        *lock(&fake.files) = many.clone();
        let items: Vec<_> = many.iter().map(|f| (f.path.clone(), key_of(f))).collect();
        let fetch = {
            let (c, items) = (c.clone(), items.clone());
            std::thread::spawn(move || c.fetch_many_ver(&items, dl()))
        };
        wait_for(|| lock(&fake.queued).len() == 3);
        fake.serve_queued(&|| fetch.is_finished());
        let out = fetch.join().unwrap();
        assert_eq!(out.len(), many.len());
        for ((p, r), f) in out.iter().zip(&many) {
            assert_eq!(p, &f.path);
            assert_eq!(r.map(|v| v.hash), Ok(hash_of(&f.data)));
        }
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 4 + 6);
    }

    #[test]
    fn pull_hashes_splits_past_the_batch_bound() {
        let d = tmpdir("pull-many");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let mut a = host_file("a", 1, b"aaa");
        a.known = Some([1; 32]);
        *lock(&fake.files) = vec![a.clone()];
        let ask: Vec<(RelPath, Seq)> = (0..=BATCH_MAX).map(|_| (a.path.clone(), 1)).collect();
        let got = c.pull_hashes(FAKE_INDEX, &ask, dl()).unwrap();
        assert_eq!(got.len(), BATCH_MAX + 1);
        assert!(got.iter().all(|h| *h == Some([1; 32])));
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn staging_clone_adopt_and_snapshot_round_trip() {
        let d = tmpdir("adopt");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let base = b"base bytes of a file".to_vec();
        let bh = *blake3::hash(&base).as_bytes();
        c.insert_bytes(&bh, &base, None).unwrap();
        let blob = c.get(&bh).unwrap();

        let fd = c.staging_from(blob.fd()).unwrap();
        assert_eq!(names(&d.0.join("tmp")), 0);
        let mut got = vec![0u8; base.len()];
        assert_eq!(pread_full(fd.as_fd(), &mut got, 0).unwrap(), base.len());
        assert_eq!(got, base);

        let edited = b"base bytes of a file, edited".to_vec();
        pwrite_all(fd.as_fd(), &edited, 0).unwrap();
        assert_eq!(blob.read_all(1 << 20).unwrap(), base);
        assert_eq!(std::fs::read(blob_path(&d.0, &bh)).unwrap(), base);

        let v = Version {
            hash: *blake3::hash(&edited).as_bytes(),
            size: edited.len() as u64,
        };
        let p = RelPath::new("edited.txt").unwrap();
        c.adopt(fd.as_fd(), v, Some(&p)).unwrap();
        assert!(c.contains(&v.hash));
        assert_eq!(std::fs::read(blob_path(&d.0, &v.hash)).unwrap(), edited);
        assert_eq!(names(&d.0.join("tmp")), 0);

        pwrite_all(fd.as_fd(), b"LATER", 0).unwrap();
        assert_eq!(std::fs::read(blob_path(&d.0, &v.hash)).unwrap(), edited);

        let (t, sv) = c.snapshot(fd.as_fd()).unwrap();
        assert_eq!(names(&d.0.join("tmp")), 1);
        assert_eq!(sv.size, edited.len() as u64);
        assert_eq!(sv.hash, hash_fd(fd.as_fd(), sv.size).unwrap());
        drop(t);
        assert_eq!(names(&d.0.join("tmp")), 0);
    }

    #[test]
    fn closing_the_slot_ends_link_waits_and_keeps_the_current_link() {
        let fake = Arc::new(Fake::default());
        let slot = RemoteSlot::new();
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        let (seen, _) = slot.get(Instant::now()).unwrap();
        let s = slot.clone();
        let waiter = std::thread::spawn(move || {
            let t0 = Instant::now();
            (
                s.newer(seen, t0 + Duration::from_secs(30)).is_err(),
                t0.elapsed(),
            )
        });
        std::thread::sleep(Duration::from_millis(100));
        slot.close();
        let (failed, took) = waiter.join().unwrap();
        assert!(failed);
        assert!(took < Duration::from_secs(2), "waited {took:?}");
        assert!(slot.get(Instant::now()).is_ok());
        slot.set(None);
        let t0 = Instant::now();
        assert!(slot.get(t0 + Duration::from_secs(30)).is_err());
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    // the shutdown hang: prefetch batches waited out their deadline for a link the stopped dialer never brings
    #[test]
    fn a_batch_fetch_without_a_link_ends_once_the_slot_closes() {
        let d = tmpdir("slotclose");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        c.remote().set(None);
        let items = vec![(
            RelPath::new("a").unwrap(),
            VerKey {
                index: FAKE_INDEX,
                ver: 1,
                size: 4,
            },
        )];
        let c2 = c.clone();
        let waiter = std::thread::spawn(move || {
            let t0 = Instant::now();
            let got = c2.fetch_many_ver(&items, t0 + Duration::from_secs(30));
            (got.iter().all(|(_, r)| r.is_err()), t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(100));
        c.remote().close();
        let (failed, took) = waiter.join().unwrap();
        assert!(failed);
        assert!(took < Duration::from_secs(2), "waited {took:?}");
        assert_eq!(fake.rounds.load(Ordering::SeqCst), 0);
    }

    fn put_blob(c: &BlobCache, path: &str, data: &[u8]) -> Hash32 {
        let h = hash_of(data);
        c.insert_bytes(&h, data, Some(&RelPath::new(path).unwrap()))
            .unwrap();
        h
    }

    #[test]
    fn ram_tier_loads_once_shares_identical_files_and_never_mixes_versions() {
        let d = tmpdir("ram-share");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let data = b"0123456789abcdef".to_vec();
        let h = put_blob(&c, "a.txt", &data);
        assert!(
            c.get(&h).unwrap().ram_slice(0, 4).is_none(),
            "off by default"
        );
        assert!(c.ram_stats().is_none());

        c.enable_ram(64 << 20);
        assert_eq!(
            c.get(&h).unwrap().ram_slice(2, 5).unwrap().bytes(),
            &data[2..7]
        );
        assert_eq!(
            c.get(&h).unwrap().ram_slice(10, 100).unwrap().bytes(),
            &data[10..]
        );
        // the same bytes under another path are the same blob: one copy, no second load
        assert_eq!(put_blob(&c, "dir/copy.txt", &data), h);
        assert_eq!(
            c.get(&h).unwrap().ram_slice(0, 16).unwrap().bytes(),
            &data[..]
        );
        let st = c.ram_stats().unwrap();
        assert_eq!((st.hits, st.misses), (2, 1));
        assert_eq!(st.bytes, 16 + 64);

        // a new version of the path is another hash, so its reads never see the old bytes
        let newer = b"ZZZZ456789abcdef".to_vec();
        let h2 = put_blob(&c, "a.txt", &newer);
        assert_ne!(h, h2);
        assert_eq!(
            c.get(&h2).unwrap().ram_slice(0, 16).unwrap().bytes(),
            &newer[..]
        );
        assert_eq!(
            c.get(&h).unwrap().ram_slice(0, 16).unwrap().bytes(),
            &data[..]
        );
        assert_eq!(c.ram_stats().unwrap().bytes, 2 * (16 + 64));
    }

    #[test]
    fn disk_eviction_drops_the_memory_entries_too() {
        let d = tmpdir("ram-evict");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 3000, &fake);
        c.enable_ram(64 << 20);
        let hs: Vec<Hash32> = (0..5u8)
            .map(|i| put_blob(&c, "f", &vec![i; 1000]))
            .collect();
        for (i, h) in hs.iter().enumerate() {
            let b = c.get(h).unwrap();
            assert_eq!(
                b.ram_slice(0, 1000).unwrap().bytes(),
                &vec![i as u8; 1000][..]
            );
        }
        assert_eq!(c.ram_stats().unwrap().bytes, 5 * 1064);
        assert!(c.evict() > 0);
        assert!(c.get(&hs[0]).is_none() && c.get(&hs[1]).is_none() && c.get(&hs[2]).is_none());
        assert_eq!(
            c.ram_stats().unwrap().bytes,
            2 * 1064,
            "only the survivors stay in memory"
        );
        let ram = c.enable_ram(64 << 20);
        assert!(!ram.contains(&hs[0]) && !ram.contains(&hs[1]) && !ram.contains(&hs[2]));
        assert!(ram.contains(&hs[3]) && ram.contains(&hs[4]));
        // an evicted blob that returns is read from disk again, not from a stale copy
        put_blob(&c, "f", &vec![0u8; 1000]);
        let misses = ram.stats().misses;
        assert_eq!(
            c.get(&hs[0]).unwrap().ram_slice(0, 1000).unwrap().bytes(),
            &[0u8; 1000][..]
        );
        assert_eq!(ram.stats().misses, misses + 1);
    }

    #[test]
    fn a_vanished_disk_blob_leaves_no_memory_copy() {
        let d = tmpdir("ram-gone");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        let ram = c.enable_ram(64 << 20);
        let h = put_blob(&c, "a", b"payload bytes");
        assert!(c.get(&h).unwrap().ram_slice(0, 13).is_some());
        assert!(ram.contains(&h));
        std::fs::remove_file(blob_path(&d.0, &h)).unwrap();
        assert!(c.get(&h).is_none());
        assert!(
            !ram.contains(&h),
            "the disk entry is gone, so the memory entry is"
        );
    }

    #[test]
    fn dropping_the_ram_tier_frees_it_and_reads_reload_from_disk() {
        let d = tmpdir("ram-wipe");
        let fake = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &fake);
        c.enable_ram(64 << 20);
        let h = put_blob(&c, "a", b"some file");
        assert!(c.get(&h).unwrap().ram_slice(0, 9).is_some());
        assert_eq!(c.ram_stats().unwrap().bytes, 9 + 64);
        c.drop_ram();
        assert_eq!(c.ram_stats().unwrap().bytes, 0);
        assert_eq!(
            c.get(&h).unwrap().ram_slice(0, 9).unwrap().bytes(),
            b"some file"
        );
        assert_eq!(c.ram_stats().unwrap().misses, 2);
    }

    #[test]
    fn concurrent_ram_readers_see_the_right_bytes() {
        let d = tmpdir("ram-conc");
        let fake = Arc::new(Fake::default());
        let c = Arc::new(open(&d, 1 << 30, &fake));
        c.enable_ram(64 << 20);
        let hs: Vec<Hash32> = (0..16u8)
            .map(|i| put_blob(&c, "f", &vec![i; 4096]))
            .collect();
        let hs = Arc::new(hs);
        let ts: Vec<_> = (0..8)
            .map(|t| {
                let (c, hs) = (c.clone(), hs.clone());
                std::thread::spawn(move || {
                    for r in 0..100usize {
                        let i = (r + t) % 16;
                        let b = c.get(&hs[i]).unwrap();
                        // a reader that loses the race to load a blob reads the disk tier
                        let mut disk = [0u8; 200];
                        let got = match b.ram_slice(100, 200) {
                            Some(s) => s.bytes().to_vec(),
                            None => {
                                assert_eq!(b.read_at(&mut disk, 100).unwrap(), 200);
                                disk.to_vec()
                            }
                        };
                        assert!(got.len() == 200 && got.iter().all(|x| *x == i as u8));
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        let st = c.ram_stats().unwrap();
        assert_eq!(st.hits + st.misses, 800);
        assert_eq!(st.bytes, 16 * (4096 + 64));
    }

    // a host restart drops the link under a cold read: the read is asked again on the next link, never an error
    #[test]
    fn a_fetch_whose_link_drops_is_asked_again_on_the_next_link() {
        let d = tmpdir("redial");
        let first = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &first);
        let data = b"content the manifest names".to_vec();
        let h = hash_of(&data);
        let p = RelPath::new("dir/file.rs").unwrap();
        let next = Arc::new(Fake::default());
        *lock(&next.inline) = Some(data.clone());
        std::thread::scope(|s| {
            let reader = s.spawn(|| c.fetch_whole(&h, &p, data.len() as u64, dl()));
            wait_for(|| !lock(&first.parked).is_empty());
            c.remote().set(None);
            let (_, done) = lock(&first.parked).pop().unwrap();
            done(Err(RpcError::Closed));
            std::thread::sleep(Duration::from_millis(300));
            c.remote().set(Some(next.clone() as Arc<dyn Remote>));
            let b = reader
                .join()
                .unwrap()
                .expect("the read survives the dropped link");
            assert_eq!(b.read_all(1 << 20).unwrap(), data);
        });
        assert_eq!(next.calls.load(Ordering::SeqCst), 1);
        assert!(c.contains(&h));
    }

    // the reconnect wait ends with the session: with no next link the read fails as an io error, never as other content
    #[test]
    fn a_fetch_whose_link_never_returns_fails_as_an_io_error() {
        let d = tmpdir("nodial");
        let first = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &first);
        let data = b"never arrives".to_vec();
        let h = hash_of(&data);
        let p = RelPath::new("file").unwrap();
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                c.fetch_whole(
                    &h,
                    &p,
                    data.len() as u64,
                    Instant::now() + Duration::from_secs(2),
                )
            });
            wait_for(|| !lock(&first.parked).is_empty());
            c.remote().set(None);
            let (_, done) = lock(&first.parked).pop().unwrap();
            done(Err(RpcError::Closed));
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                !reader.is_finished(),
                "a dropped link is waited out, not failed at once"
            );
            c.remote().close();
            assert_eq!(reader.join().unwrap().err(), Some(libc::EIO));
        });
        assert!(!c.contains(&h));
    }

    // a reader waiting behind a prefetch batch that a restart drops reads from the next link, past its own wait
    #[test]
    fn a_reader_behind_a_batch_lost_with_its_link_reads_from_the_next_one() {
        let d = tmpdir("batchdrop");
        let first = Arc::new(Fake::default());
        let c = open(&d, 1 << 30, &first);
        let data = b"a file a scan batch was carrying".to_vec();
        let h = hash_of(&data);
        let p = RelPath::new("pkg/file.rs").unwrap();
        let next = Arc::new(Fake::default());
        *lock(&next.inline) = Some(data.clone());
        let batch = c.begin_batch(&[(p.clone(), h, data.len() as u64)]);
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                c.fetch_whole(
                    &h,
                    &p,
                    data.len() as u64,
                    Instant::now() + Duration::from_millis(200),
                )
            });
            wait_for(|| c.waiting(&h) > 0);
            std::thread::sleep(Duration::from_millis(400));
            c.remote().set(None);
            // a lost link fails every request still on it, as the rpc's fail_all does
            let lost: Vec<_> = lock(&first.parked).drain(..).collect();
            for (_, done) in lost {
                done(Err(RpcError::Closed));
            }
            drop(batch);
            std::thread::sleep(Duration::from_millis(300));
            c.remote().set(Some(next.clone() as Arc<dyn Remote>));
            let b = reader
                .join()
                .unwrap()
                .expect("the read survives the lost batch");
            assert_eq!(b.read_all(1 << 20).unwrap(), data);
        });
        assert_eq!(next.calls.load(Ordering::SeqCst), 1);
    }
}
