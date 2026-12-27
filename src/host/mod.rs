pub mod apply;
pub mod commit;
mod content;
pub mod engine;
pub(crate) mod gitguard;
pub mod hasher;
pub mod local;
pub(crate) mod peek;
pub mod serve;
mod unsaid;

use self::engine::{Admission, Admit, Approve, Ask, Attach, Engine, EngineCfg, Tap, Vouched};
use crate::cloud::{relay_host::RelayAdmit, uplink::Uplink};
use crate::crypto::approvals::{Approval, Standing, Via, key_selected};
use crate::crypto::noise::Reject;
use crate::crypto::trust::{Identity, PeerKey, PublicKeys, Trust, TrustEntry, now_unix};
use crate::ignore::{
    repo,
    rules::{Class, Rules},
};
use crate::index::{
    scan,
    tree::{Domain, StatKey, Tree},
};
use crate::net::conn::{
    CloseReason, Closed, In, Incoming, Link, Listener, NetError, PushError, Session,
};
use crate::net::discover;
use crate::peer::{
    SignalCfg,
    lan::LanHub,
    live::NodeSpec,
    seat::{NodeSeat, Seat},
};
use crate::proto::{
    BATCH_MAX, Body, Bye, Change, DeltaOp, ExcludeSrc, FILE_MAX, FRAME_MAX, FsTraits, Hash32,
    Hello, INLINE_MAX, IndexId, Kind, LinkTarget, Meta, Msg, Name, Notice, NoticeKind, Op, PROTO,
    Push, RelPath, Reply, ReqId, Seq, SnapEntry, UNACKED_PUSH_MAX, Welcome, WireErr,
    hs::{Ceiling, HsHello, PAIR_TIMEOUT_S, PairStep, Role},
    path::TMP_PREFIX,
};
use crate::sys::fd::{AsFd, BorrowedFd, OwnedFd};
use crate::sys::fs::{AtFlags, Mode, OFlags};
use crate::sys::{self, WatchEvent, wflag};
#[cfg(test)]
use crate::tui::PeerView;
use crate::tui::feed::{By, Entry, What};
use crate::tui::{AskKind, ConnState, PairPrompt, RelayAsk, UiBus, UiCmd, UiSnapshot};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, at, bounded, never, select, tick};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::{
    cell::Cell,
    collections::VecDeque,
    fs::File,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_PORT: u16 = 47_474;
pub const INDEX_FILE: &str = "index.rkyv";
// held exclusively by the engine serving a state dir for its whole life
pub const LOCK_FILE: &str = "engine.lock";

const GUESTS_MAX: usize = 16;
const EVENT_QUEUE: usize = 4_096;
const COMMIT_QUEUE: usize = 256;
const FETCH_QUEUE: usize = 1_024;
const FETCH_THREADS: usize = 4;
const LIGHT_THREADS: usize = 2;
const HASH_THREADS: usize = 2;
const VERIFY_BLOCK: usize = 4 << 20;
const PAR_VERIFY_MIN: u64 = 1 << 20;
pub(crate) const FETCH_INFLIGHT_MAX: usize = 128;
const UPLOADS_MAX: usize = 64;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(30);
// the guest answers every ping, so this long without a single frame means the peer is gone
const PEER_SILENT: Duration = PING_EVERY.saturating_mul(3);
const UPLOAD_IDLE: Duration = Duration::from_secs(60);
// an upload must end within this plus its length at the slowest accepted rate, however often chunks arrive
const UPLOAD_GRACE: Duration = Duration::from_secs(120);
const UPLOAD_MIN_RATE: u64 = 64 << 10;
// mutations parked behind the one at the front of a session's queue, by count and by the bytes they carry
const HELD_MAX: usize = 1_024;
const HELD_BYTES: u64 = 64 << 20;
const UPLOAD_REAP: Duration = Duration::from_secs(5);
const UI_EVERY: Duration = Duration::from_millis(200);
// the git claim passes on once its holder has changed nothing under .git for this long
pub(crate) const CLAIM_IDLE: Duration = Duration::from_secs(30);
// a refused guest hears who holds the claim at most this often, however many ops it retries
const CLAIM_NOTE_EVERY: Duration = Duration::from_secs(1);
// how often a claim host looks for a holder that has gone idle, so guests hear the claim freed in good time
const CLAIM_SWEEP: Duration = Duration::from_secs(2);
pub(crate) const RULE_MAX: u64 = 8 << 20;
// frame headroom: the encoder refuses anything above FRAME_MAX, so batches aim well below it
pub(crate) const PUSH_BYTES: usize = FRAME_MAX / 2;
const MDNS_HINT: &str = "mdns advertising failed: guests must join by address";
const PAIR_LIMIT_HINT: &str =
    "pairing is rate limited: too many recent pairing attempts, new requests are refused for now";
const OUTDATED_GUEST_HINT: &str =
    "a guest runs an older proj and was refused: run `proj update` on it, then connect again";
const VOUCH_QUEUE: usize = 8;
const VOUCHED_HINT: &str =
    "an editor guest vouched for a new machine and it was approved; `proj trust list` shows it";
const VOUCH_BUSY_HINT: &str =
    "a vouch arrived while another approval was open and was dropped; the guest can vouch again";
const VOUCH_RATE_HINT: &str =
    "a vouch was refused: that guest vouched for too many machines in the last minute";
// vouches one guest may send per window
const VOUCH_RATE: usize = 4;
const VOUCH_WINDOW: Duration = Duration::from_secs(60);
// a machine the user turned down is not asked about again for this long, doubling with each reject
const REJECT_COOLDOWN: Duration = Duration::from_secs(10 * 60);
// a sandbox key is approved for its project this long, renewed while it is attached
pub(crate) const BOX_APPROVAL: Duration = Duration::from_secs(24 * 60 * 60);
const BOX_RENEW_EVERY: Duration = Duration::from_secs(10 * 60);
const COOLDOWN_MAX: Duration = Duration::from_secs(24 * 60 * 60);
// the reject that becomes a deny
const REJECTS_TO_DENY: u32 = 3;
// a prompt that lapsed, or that the machine dropped, keeps that machine out briefly so it cannot hold the only prompt
const LAPSED_COOLDOWN: Duration = Duration::from_secs(60);

// the relay side of a host: the sessions its carrier already admitted, the roster and approvals that decide
// who attaches, and the keys the carrier revoked
pub struct RelayFront {
    pub incoming: Receiver<Result<Incoming, NetError>>,
    pub relay: Arc<RelayAdmit>,
    pub revoke: Receiver<PeerKey>,
}

// where guests come from: this machine's own listener, a carrier that hands over sessions it already admitted, or both
pub enum Front {
    // listens on HostCfg.listen and pairs by SAS, as a plain `proj host` does
    Lan,
    // a relay host: the roster and this machine's approvals both decide who attaches
    Cloud(RelayFront),
    // a lan host that is also a relay project; a running `Lan` host reaches this state through HostCtl::GoOnline
    Both(RelayFront),
}

pub struct HostCfg {
    pub root: PathBuf,
    pub project: Option<Name>,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub listen: SocketAddr,
    pub allow_pairing: bool,
    pub advertise: bool,
    pub all_ifaces: bool,
    pub ctl: Option<Receiver<HostCtl>>,
    pub front: Front,
    // the peer node this host runs while it serves; None runs none
    pub peer: Option<NodeSpec>,
    // what takes this lan host online and offline again; None on a host that cannot
    pub uplink: Option<Arc<Uplink>>,
}

impl HostCfg {
    // state_dir must be private to this project root: it holds the persisted index
    pub fn new(root: PathBuf, config_dir: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            root,
            project: None,
            config_dir,
            state_dir,
            listen: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DEFAULT_PORT)),
            allow_pairing: true,
            advertise: true,
            all_ifaces: false,
            ctl: None,
            front: Front::Lan,
            peer: None,
            uplink: None,
        }
    }
}

pub enum HostCtl {
    // how many peers it forgot; a relay host denies them as well
    Forget {
        selector: String,
        reply: Sender<io::Result<usize>>,
    },
    // a relay host approves a key without a code, such as a sandbox this machine created
    Approve {
        public: PublicKeys,
        ceiling: Ceiling,
        name: Name,
        reply: Sender<io::Result<()>>,
    },
    // a running lan host takes on a relay front; lan guests stay attached and nothing re-pairs
    GoOnline {
        front: RelayFront,
        reply: Sender<io::Result<()>>,
    },
    // ends only the relay front: its sessions are cut and the lan front keeps serving
    GoOffline {
        reply: Sender<io::Result<()>>,
    },
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    now_ns() / 1_000_000
}

pub(crate) fn wire(e: &io::Error) -> WireErr {
    use crate::sys::fs::Errno;
    match Errno::from_io_error(e) {
        Some(Errno::NOENT) => WireErr::NotFound,
        Some(Errno::EXIST) => WireErr::Exists,
        Some(Errno::NOTEMPTY) => WireErr::NotEmpty,
        Some(Errno::NOTDIR) => WireErr::NotDir,
        Some(Errno::ISDIR) => WireErr::IsDir,
        Some(Errno::ROFS) => WireErr::ReadOnly,
        Some(Errno::LOOP | Errno::ACCESS | Errno::PERM | Errno::XDEV) => WireErr::Denied,
        Some(Errno::NOSPC | Errno::DQUOT | Errno::FBIG | Errno::NAMETOOLONG) => WireErr::TooLarge,
        Some(Errno::BUSY | Errno::AGAIN) => WireErr::Busy,
        _ => match e.kind() {
            io::ErrorKind::NotFound => WireErr::NotFound,
            io::ErrorKind::InvalidInput => WireErr::Invalid,
            _ => WireErr::Io,
        },
    }
}

pub(crate) fn wire_errno(e: crate::sys::fs::Errno) -> WireErr {
    wire(&e.into())
}

pub(crate) fn perm_of(mode: u32) -> u16 {
    (mode & 0o7777) as u16
}

// these must build exactly what index::scan builds, or every echo of our own write would look like a change
pub(crate) fn file_meta(st: &StatKey, hash: Hash32, git_ro: bool) -> Meta {
    Meta {
        kind: Kind::File,
        perm: perm_of(st.mode),
        size: st.size,
        mtime_ns: st.mtime_ns,
        ctime_ns: st.ctime_ns,
        hash: Some(hash),
        link: None,
        git_ro,
    }
}

pub(crate) fn dir_meta(st: &StatKey, git_ro: bool) -> Meta {
    Meta {
        kind: Kind::Dir,
        perm: perm_of(st.mode),
        size: 0,
        mtime_ns: st.mtime_ns,
        ctime_ns: st.ctime_ns,
        hash: None,
        link: None,
        git_ro,
    }
}

pub(crate) fn link_meta(st: &StatKey, link: LinkTarget, git_ro: bool) -> Meta {
    let size = link.as_str().len() as u64;
    Meta {
        kind: Kind::Symlink,
        perm: perm_of(st.mode),
        size,
        mtime_ns: st.mtime_ns,
        ctime_ns: st.ctime_ns,
        hash: None,
        link: Some(link),
        git_ro,
    }
}

thread_local! {
    static HBUF: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

// hashes exactly `size` bytes from offset 0; a file that shrank underneath is an error
pub(crate) fn hash_fd(fd: BorrowedFd<'_>, size: u64) -> io::Result<Hash32> {
    let mut buf = HBUF.take();
    if buf.len() < scan::HASH_BUF {
        buf.resize(scan::HASH_BUF, 0);
    }
    let mut h = blake3::Hasher::new();
    let mut off = 0u64;
    let res = loop {
        if off >= size {
            break Ok(());
        }
        let want = (size - off).min(buf.len() as u64) as usize;
        match crate::sys::fs::pread(fd, &mut buf[..want], off) {
            Ok(0) => break Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                h.update(&buf[..n]);
                off += n as u64;
            }
            Err(crate::sys::fs::Errno::INTR) => {}
            Err(e) => break Err(e.into()),
        }
    };
    HBUF.set(buf);
    res.map(|()| *h.finalize().as_bytes())
}

thread_local! {
    static VBUF: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

#[cfg(test)]
type MidHook = Box<dyn FnOnce()>;

// a test's way to change the file after its bytes were read and before the re-stat
#[cfg(test)]
thread_local! {
    pub(crate) static MID_HASH: std::cell::RefCell<Option<MidHook>> =
        const { std::cell::RefCell::new(None) };
}

// the hash of the open file's first k1.size bytes, or None when the file is not provably the version k1 describes
pub(crate) fn hash_verified(fd: BorrowedFd<'_>, k1: &StatKey) -> io::Result<Option<Hash32>> {
    hash_verified_with(fd, k1, &mut || true, k1.size >= PAR_VERIFY_MIN)
}

// as hash_verified; pace runs before every read and returns false to give up
pub(crate) fn hash_verified_paced(
    fd: BorrowedFd<'_>,
    k1: &StatKey,
    pace: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Hash32>> {
    hash_verified_with(fd, k1, pace, false)
}

// parallel spreads each block over the rayon pool; the digest is the same either way
fn hash_verified_with(
    fd: BorrowedFd<'_>,
    k1: &StatKey,
    pace: &mut dyn FnMut() -> bool,
    parallel: bool,
) -> io::Result<Option<Hash32>> {
    let mut buf = VBUF.take();
    let first = k1.size.min(VERIFY_BLOCK as u64) as usize;
    if buf.len() < first {
        buf.resize(first, 0);
    }
    let mut h = blake3::Hasher::new();
    let mut off = 0u64;
    let read = loop {
        if off >= k1.size {
            break Ok(true);
        }
        if !pace() {
            break Ok(false);
        }
        let n = (k1.size - off).min(VERIFY_BLOCK as u64) as usize;
        match crate::sys::fs::pread(fd, &mut buf[..n], off) {
            // the file shrank under the read
            Ok(0) => break Ok(false),
            Ok(m) => {
                if parallel {
                    h.update_rayon(&buf[..m]);
                } else {
                    h.update(&buf[..m]);
                }
                off += m as u64;
            }
            Err(crate::sys::fs::Errno::INTR) => {}
            Err(e) => break Err(io::Error::from(e)),
        }
    };
    VBUF.set(buf);
    if !read? {
        return Ok(None);
    }
    #[cfg(test)]
    {
        if let Some(hook) = MID_HASH.with(|m| m.borrow_mut().take()) {
            hook();
        }
    }
    let post = sys::stat_key(fd)?;
    let same = sys::same_version(&post, k1) && post.ctime_ns == k1.ctime_ns;
    Ok(same.then(|| *h.finalize().as_bytes()))
}

pub(crate) fn read_exact_at(fd: BorrowedFd<'_>, buf: &mut [u8], mut off: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match crate::sys::fs::pread(fd, &mut buf[done..], off) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                done += n;
                off += n as u64;
            }
            Err(crate::sys::fs::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub(crate) fn write_all_at(fd: BorrowedFd<'_>, data: &[u8], mut off: u64) -> io::Result<()> {
    let mut done = 0;
    while done < data.len() {
        match crate::sys::fs::pwrite(fd, &data[done..], off) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                done += n;
                off += n as u64;
            }
            Err(crate::sys::fs::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub(crate) fn read_all(fd: BorrowedFd<'_>, size: u64) -> io::Result<Vec<u8>> {
    let n = usize::try_from(size).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let mut v = vec![0u8; n];
    read_exact_at(fd, &mut v, 0)?;
    Ok(v)
}

pub(crate) fn read_rule(root: BorrowedFd<'_>, p: &RelPath) -> Option<Vec<u8>> {
    let fd = sys::open_beneath(root, p, OFlags::RDONLY | OFlags::NONBLOCK).ok()?;
    let st = sys::stat_key(fd.as_fd()).ok()?;
    if sys::kind_of_mode(st.mode) != Some(Kind::File) {
        return None;
    }
    let mut v = Vec::new();
    File::from(fd).take(RULE_MAX + 1).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= RULE_MAX).then_some(v)
}

pub(crate) fn change_cost(c: &Change) -> usize {
    match c {
        Change::Upsert { path, meta, .. } => {
            64 + path.as_str().len() + meta.link.as_ref().map_or(0, |l| l.as_str().len())
        }
        Change::Remove { path } => 16 + path.as_str().len(),
        Change::Rename { from, to } => 16 + from.as_str().len() + to.as_str().len(),
    }
}

// wire-sized batches, each tagged with the number of changes up to and including it
pub(crate) fn batches(changes: Vec<Change>) -> Vec<(usize, Vec<Change>)> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let (mut bytes, mut done) = (0usize, 0usize);
    for c in changes {
        let k = change_cost(&c);
        if !cur.is_empty() && (cur.len() == BATCH_MAX || bytes + k > PUSH_BYTES) {
            done += cur.len();
            out.push((done, std::mem::take(&mut cur)));
            bytes = 0;
        }
        bytes += k;
        cur.push(c);
    }
    if !cur.is_empty() {
        done += cur.len();
        out.push((done, cur));
    }
    out
}

fn unnamed_guest() -> Name {
    Name::new("guest").expect("static name")
}

// a change carries no earlier state, so a file upsert cannot be told from an addition and reads as changed
fn feed_row(c: &Change, by: &By, ts_ms: u64, seq: Seq) -> Entry {
    let base = Entry {
        id: 0,
        ts_ms,
        what: What::Changed,
        by: by.clone(),
        path: RelPath::root(),
        from: None,
        size: 0,
        old: None,
        new: None,
        ver: seq,
        merged: false,
    };
    match c {
        Change::Upsert { path, meta, ver } => Entry {
            what: match meta.kind {
                Kind::File => What::Changed,
                Kind::Dir => What::DirAdded,
                Kind::Symlink => What::Link,
            },
            path: path.clone(),
            size: meta.size,
            new: meta.hash,
            ver: *ver,
            ..base
        },
        Change::Remove { path } => Entry {
            what: What::Removed,
            path: path.clone(),
            ..base
        },
        Change::Rename { from, to } => Entry {
            what: What::Renamed,
            path: to.clone(),
            from: Some(from.clone()),
            ..base
        },
    }
}

// a directory upsert is mostly its mtime moving and looks like a new directory, so it gets no row
fn shown_in_feed(c: &&Change) -> bool {
    !matches!(c, Change::Upsert { meta, .. } if meta.kind == Kind::Dir)
}

// only the newest rows are mapped; the rest become the one Burst row that the feed would have made itself
fn feed_rows(changes: &[Change], by: &By, ts_ms: u64, seq: Seq) -> Vec<Entry> {
    let total = changes.iter().filter(shown_in_feed).count();
    let skipped = peek::rows_dropped(total);
    let mut rows: Vec<Entry> = changes
        .iter()
        .rev()
        .filter(shown_in_feed)
        .take(total - skipped)
        .map(|c| feed_row(c, by, ts_ms, seq))
        .collect();
    rows.reverse();
    if skipped > 0 {
        let ver = rows.last().map_or(seq, |r| r.ver);
        rows.push(peek::burst_entry(skipped, ts_ms, by, ver));
    }
    rows
}

// a guest that just received the tree can pull every hash it lacks once the host has none pending
fn send_hashes_done(link: &Link, tree: &Tree) {
    if tree.pending() == 0 {
        let _ = link.send(Msg::Push(Push::HashesDone {
            index: tree.index_id(),
        }));
    }
}

// pushed hashes in frames that stay under BATCH_MAX items and PUSH_BYTES
fn hash_parts(items: Vec<(RelPath, Seq, Hash32)>) -> Vec<Vec<(RelPath, Seq, Hash32)>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut bytes = 0usize;
    for item in items {
        let k = 48 + item.0.as_str().len();
        if !cur.is_empty() && (cur.len() == BATCH_MAX || bytes + k > PUSH_BYTES) {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += k;
        cur.push(item);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn snap_cost(e: &SnapEntry) -> usize {
    64 + e.name.as_str().len() + e.meta.link.as_ref().map_or(0, |l| l.as_str().len())
}

pub(crate) fn send_snapshot(link: &Link, tree: &Tree) -> Result<(), Closed> {
    let (index, seq) = (tree.index_id(), tree.seq());
    let mut part = 0u32;
    let mut buf: Vec<SnapEntry> = Vec::with_capacity(tree.len().clamp(1, BATCH_MAX));
    let mut bytes = 0usize;
    let mut failed = false;
    tree.snapshot(&mut |e| {
        if failed {
            return;
        }
        let k = snap_cost(&e);
        if !buf.is_empty() && (buf.len() == BATCH_MAX || bytes + k > PUSH_BYTES) {
            let entries = std::mem::take(&mut buf);
            failed = link
                .send(Msg::Push(Push::Snapshot {
                    index,
                    seq,
                    part,
                    last: false,
                    entries,
                }))
                .is_err();
            part = part.wrapping_add(1);
            bytes = 0;
        }
        bytes += k;
        buf.push(e);
    });
    if failed {
        return Err(Closed);
    }
    link.send(Msg::Push(Push::Snapshot {
        index,
        seq,
        part,
        last: true,
        entries: buf,
    }))
}

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) fetches: AtomicU64,
    pub(crate) commits: AtomicU64,
    pub(crate) refused: AtomicU64,
    pub(crate) merged: AtomicU64,
    pub(crate) tx: AtomicU64,
    pub(crate) rx: AtomicU64,
}

struct Feed {
    sent: Seq,
    lagging: bool,
    live: bool,
    // replies that must follow the journal replay up to their seq
    replies: Vec<(Seq, ReqId, Reply)>,
}

impl Feed {
    fn release(&mut self, link: &Link) {
        let n = self.replies.iter().take_while(|r| r.0 <= self.sent).count();
        for (_, id, r) in self.replies.drain(..n) {
            let _ = link.send(Msg::Resp { id, res: Ok(r) });
        }
    }
}

pub(crate) struct Guest {
    pub(crate) id: u64,
    pub(crate) key: PeerKey,
    pub(crate) name: Name,
    pub(crate) link: Link,
    // a viewer: every mutation it asks for is refused
    pub(crate) read_only: bool,
    // admitted through a relay front, which never carries the lan hub's peer signalling
    pub(crate) relayed: bool,
    feed: Mutex<Feed>,
    // in-flight fetch ids, true once cancelled
    fetches: Mutex<FxHashMap<ReqId, bool>>,
    pub(crate) tx: AtomicU64,
    pub(crate) rx: AtomicU64,
    // when this guest was last told who holds the git claim
    claim_note: Mutex<Option<Instant>>,
}

impl Guest {
    fn new(id: u64, link: Link, name: Name) -> Self {
        let key = link.peer();
        Self {
            id,
            key,
            name,
            link,
            read_only: false,
            relayed: false,
            feed: Mutex::new(Feed {
                sent: 0,
                lagging: false,
                live: false,
                replies: Vec::new(),
            }),
            fetches: Mutex::new(FxHashMap::default()),
            tx: AtomicU64::new(0),
            rx: AtomicU64::new(0),
            claim_note: Mutex::new(None),
        }
    }

    pub(crate) fn reply(&self, id: ReqId, res: Result<Reply, WireErr>) {
        let _ = self.link.send(Msg::Resp { id, res });
    }

    // under a lock, so false when it would have had to wait
    pub(crate) fn reply_now(&self, id: ReqId, r: Reply) -> bool {
        self.link.send_now(Msg::Resp { id, res: Ok(r) })
    }

    // a reply the guest must see after every change up to seq, and before any later one
    pub(crate) fn reply_after(&self, seq: Seq, id: ReqId, r: Reply) {
        let mut f = lock(&self.feed);
        if f.lagging && f.sent < seq {
            f.replies.push((seq, id, r));
        } else {
            let _ = self.link.send(Msg::Resp { id, res: Ok(r) });
        }
    }

    fn begin_fetch(&self, id: ReqId) -> Result<(), WireErr> {
        let mut m = lock(&self.fetches);
        if m.contains_key(&id) {
            return Err(WireErr::Invalid);
        }
        if m.len() >= FETCH_INFLIGHT_MAX {
            return Err(WireErr::Busy);
        }
        m.insert(id, false);
        Ok(())
    }

    pub(crate) fn cancelled(&self, id: ReqId) -> bool {
        lock(&self.fetches).get(&id).copied().unwrap_or(true)
    }

    pub(crate) fn end_fetch(&self, id: ReqId) {
        lock(&self.fetches).remove(&id);
    }

    // fetch requests accepted from this guest and not yet answered, whether queued or running
    fn queued(&self) -> u32 {
        u32::try_from(lock(&self.fetches).len()).unwrap_or(u32::MAX)
    }

    fn cancel_fetch(&self, id: ReqId) {
        if let Some(c) = lock(&self.fetches).get_mut(&id) {
            *c = true;
        }
    }
}

#[derive(Default)]
pub(crate) struct Hub {
    guests: Mutex<Vec<Arc<Guest>>>,
}

struct Holder {
    id: u64,
    name: Name,
    last: Instant,
}

// the one session that may change .git while the claim is on; it ends on release, disconnect or idleness
pub(crate) struct GitClaim {
    holder: Mutex<Option<Holder>>,
    idle_ms: AtomicU64,
    // a holder went idle and nobody has told the guests yet
    lapsed: AtomicBool,
}

impl GitClaim {
    fn new() -> Self {
        Self {
            holder: Mutex::new(None),
            idle_ms: AtomicU64::new(CLAIM_IDLE.as_millis() as u64),
            lapsed: AtomicBool::new(false),
        }
    }

    // true once per lapse
    pub(crate) fn take_lapsed(&self) -> bool {
        self.lapsed.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn set_idle(&self, d: Duration) {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        self.idle_ms.store(ms, Ordering::Relaxed);
    }

    fn expire(&self, held: &mut Option<Holder>, now: Instant) {
        let idle = Duration::from_millis(self.idle_ms.load(Ordering::Relaxed));
        if held
            .as_ref()
            .is_some_and(|h| now.saturating_duration_since(h.last) >= idle)
        {
            *held = None;
            self.lapsed.store(true, Ordering::Release);
        }
    }

    // Ok(true) when this call took a free claim, Ok(false) when `g` already held it, Err(holder) otherwise
    pub(crate) fn acquire(&self, g: &Guest, now: Instant) -> Result<bool, Name> {
        let mut held = lock(&self.holder);
        self.expire(&mut held, now);
        match held.as_mut() {
            Some(h) if h.id == g.id => {
                h.last = now;
                Ok(false)
            }
            Some(h) => Err(h.name.clone()),
            None => {
                *held = Some(Holder {
                    id: g.id,
                    name: g.name.clone(),
                    last: now,
                });
                Ok(true)
            }
        }
    }

    pub(crate) fn release(&self, id: u64) -> bool {
        let mut held = lock(&self.holder);
        if held.as_ref().is_some_and(|h| h.id == id) {
            *held = None;
            return true;
        }
        false
    }

    pub(crate) fn holder(&self, now: Instant) -> Option<(u64, Name)> {
        let mut held = lock(&self.holder);
        self.expire(&mut held, now);
        held.as_ref().map(|h| (h.id, h.name.clone()))
    }
}

// whether a guest operation changes anything inside a .git directory
fn touches_git(rules: &Rules, op: &Op) -> bool {
    let git = |p: &RelPath| rules.classify(p, false) == Class::GitRo;
    match op {
        Op::Commit { path, .. }
        | Op::Mk { path, .. }
        | Op::Remove { path, .. }
        | Op::SetAttr { path, .. } => git(path),
        Op::Rename { from, to, .. } => git(from) || git(to),
        Op::Fetch { .. } | Op::FetchMany { .. } | Op::Resolve { .. } | Op::Hashes { .. } => false,
    }
}

// held while a request is being served, so background hashing steps aside
pub(crate) struct FgGuard<'a>(&'a AtomicUsize);

impl Drop for FgGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct Core {
    pub(crate) root: OwnedFd,
    pub(crate) root_path: PathBuf,
    pub(crate) project: Name,
    pub(crate) tree: Mutex<Tree>,
    pub(crate) rules: Arc<RwLock<Rules>>,
    pub(crate) fs: FsTraits,
    pub(crate) hub: Hub,
    pub(crate) events: Sender<Vec<WatchEvent>>,
    pub(crate) echoes: Arc<sys::Echoes>,
    // paths the committer is changing on disk right now; it records them in the tree before letting go
    pub(crate) inflight: Mutex<commit::Swaps>,
    pub(crate) told: Condvar,
    pub(crate) dirty: AtomicBool,
    pub(crate) stats: Counters,
    pub(crate) kept: serve::Kept,
    // jobs the serve pool and the committer are running right now; the hasher yields while it is above zero
    pub(crate) fg: AtomicUsize,
    pub(crate) hashing: hasher::Hub,
    ui: Option<Arc<UiBus>>,
    kick: Option<Sender<()>>,
    // sees every published batch under the tree lock, in seq order
    tap: Option<Arc<dyn Tap>>,
    // asked before a commit creates or grows a file; None admits everything
    pub(crate) admit_write: Option<engine::AdmitWrite>,
    pub(crate) content: Option<content::Content>,
    // every guest's mutations are refused while set
    pub(crate) read_only: AtomicBool,
    // only consulted when the rules have the git claim on
    pub(crate) git_claim: GitClaim,
    // when the last guest session ended
    pub(crate) last_guest: Mutex<Instant>,
    // where a relay host hears the machines its guests vouch for; empty while the host has no relay front
    pub(crate) vouch: Mutex<Option<Sender<engine::Vouched>>>,
    // a lan host's switchboard for its guests' peer nodes; unset on a relay host, whose sessions refuse signals
    pub(crate) lan: std::sync::OnceLock<LanHub>,
    tmp_seed: u64,
    tmp_n: AtomicU64,
    root_id: (u64, u64),
    lost: AtomicBool,
}

impl Core {
    pub(crate) fn new(
        root_path: PathBuf,
        project: Name,
        tree: Tree,
        rules: Arc<RwLock<Rules>>,
        events: Sender<Vec<WatchEvent>>,
    ) -> io::Result<Self> {
        let root = crate::sys::fs::open(
            &root_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut seed = [0u8; 8];
        getrandom::fill(&mut seed).map_err(|_| io::Error::other("system random source failed"))?;
        let tmp_seed = u64::from_le_bytes(seed);
        let fs = detect_fs(root.as_fd(), tmp_seed);
        let st = sys::stat_key(root.as_fd())?;
        Ok(Self {
            root_id: (st.dev, st.ino),
            lost: AtomicBool::new(false),
            root,
            root_path,
            project,
            tree: Mutex::new(tree),
            rules,
            fs,
            hub: Hub::default(),
            events,
            echoes: Arc::default(),
            inflight: Mutex::default(),
            told: Condvar::new(),
            dirty: AtomicBool::new(true),
            stats: Counters::default(),
            kept: serve::Kept::default(),
            fg: AtomicUsize::new(0),
            hashing: hasher::Hub::default(),
            ui: None,
            kick: None,
            tap: None,
            admit_write: None,
            content: None,
            read_only: AtomicBool::new(false),
            git_claim: GitClaim::new(),
            last_guest: Mutex::new(Instant::now()),
            vouch: Mutex::new(None),
            lan: std::sync::OnceLock::new(),
            tmp_seed,
            tmp_n: AtomicU64::new(0),
        })
    }

    // lock order everywhere: rules, then tree, then the hub, then a guest feed
    pub(crate) fn tree(&self) -> MutexGuard<'_, Tree> {
        lock(&self.tree)
    }

    pub(crate) fn rules_r(&self) -> RwLockReadGuard<'_, Rules> {
        read(&self.rules)
    }

    pub(crate) fn rules_w(&self) -> RwLockWriteGuard<'_, Rules> {
        write(&self.rules)
    }

    pub(crate) fn fg_guard(&self) -> FgGuard<'_> {
        self.fg.fetch_add(1, Ordering::AcqRel);
        FgGuard(&self.fg)
    }

    // records a hash computed for exactly this version of the entry, then tells guests; a stale hash is dropped
    pub(crate) fn learn_hash(&self, p: &RelPath, ver: Seq, stat: &StatKey, h: Hash32) {
        self.apply_hash(p, ver, stat, h);
    }

    pub(crate) fn apply_hash(&self, p: &RelPath, ver: Seq, stat: &StatKey, h: Hash32) -> bool {
        let applied = self.tree().set_hash(p, ver, stat, h);
        if applied {
            self.dirty.store(true, Ordering::Release);
            if self.hashing.add(p.clone(), ver, h) {
                self.flush_hashes(false);
            }
        }
        applied
    }

    // the directory is being read right now, so its pending siblings are hashed first
    pub(crate) fn hint_dir(&self, dir: &RelPath) {
        self.hashing.hint(dir);
    }

    // a guest whose bulk queue is full misses them and can ask with Op::Hashes
    pub(crate) fn flush_hashes(&self, force: bool) {
        let Some(items) = self.hashing.take(force) else {
            return;
        };
        let index = self.tree().index_id();
        let guests: Vec<Arc<Guest>> = lock(&self.hub.guests)
            .iter()
            .filter(|g| lock(&g.feed).live)
            .cloned()
            .collect();
        let parts = hash_parts(items);
        for g in &guests {
            for items in &parts {
                let push = Msg::Push(Push::Hashes {
                    index,
                    items: items.clone(),
                });
                if g.link.try_send_bulk(push).is_err() {
                    break;
                }
            }
        }
    }

    // nothing is pending any more: whatever hashes guests lack are available to pull
    pub(crate) fn hashes_done(&self) {
        self.flush_hashes(true);
        let index = self.tree().index_id();
        let guests: Vec<Arc<Guest>> = lock(&self.hub.guests)
            .iter()
            .filter(|g| lock(&g.feed).live)
            .cloned()
            .collect();
        for g in &guests {
            let _ = g.link.send(Msg::Push(Push::HashesDone { index }));
        }
    }

    pub(crate) fn tmp_name(&self) -> String {
        let n = self.tmp_n.fetch_add(1, Ordering::Relaxed);
        format!("{}{n:x}", self.tmp_own())
    }

    // how every temp name of this run begins
    fn tmp_own(&self) -> String {
        format!("{TMP_PREFIX}{:016x}", self.tmp_seed)
    }

    // the path still names the directory we opened; false once it was moved, removed or replaced
    pub(crate) fn root_intact(&self) -> bool {
        if self.lost.load(Ordering::Acquire) {
            return false;
        }
        sys::stat_key_path(&self.root_path, true).is_ok_and(|s| (s.dev, s.ino) == self.root_id)
    }

    pub(crate) fn root_lost(&self) {
        if !self.lost.swap(true, Ordering::AcqRel) {
            self.kick();
        }
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    pub(crate) fn kick(&self) {
        if let Some(k) = &self.kick {
            let _ = k.try_send(());
        }
    }

    pub(crate) fn ui(&self, f: impl FnOnce(&mut UiSnapshot)) {
        if let Some(u) = &self.ui {
            u.update(f);
        }
    }

    pub(crate) fn request_rescan(&self, p: &RelPath) {
        let _ = self.events.try_send(vec![WatchEvent {
            path: p.clone(),
            flags: wflag::MODIFIED,
            cookie: 0,
        }]);
    }

    pub(crate) fn notice(&self, n: Notice, to_guests: bool) {
        if to_guests {
            for g in lock(&self.hub.guests).iter() {
                if lock(&g.feed).live {
                    let _ = g.link.send(Msg::Push(Push::Notice(n.clone())));
                }
            }
        }
        if let Some(u) = &self.ui {
            u.notice(now_ms(), n);
        }
    }

    // shows the host's own interface who holds the git claim; it is not part of the line protocol
    pub(crate) fn publish_claim(&self) {
        let by = if self.rules_r().git_claim() {
            self.git_claim
                .holder(Instant::now())
                .map(|(_, n)| n.as_str().to_owned())
        } else {
            None
        };
        self.ui(|s| s.claim_by = by);
    }

    // tells every live session the git claim is free, so refused ones stop waiting and a lapsed holder learns it
    pub(crate) fn git_freed(&self) {
        self.publish_claim();
        self.kick();
        let n = Notice {
            kind: NoticeKind::GitReleased,
            path: RelPath::root(),
        };
        for g in lock(&self.hub.guests).iter() {
            *lock(&g.claim_note) = None;
            if lock(&g.feed).live {
                let _ = g.link.send(Msg::Push(Push::Notice(n.clone())));
            }
        }
    }

    // announces a holder that has gone idle; only a host with the claim on ever has one
    pub(crate) fn git_sweep(&self) {
        if !self.rules_r().git_claim() {
            return;
        }
        let _ = self.git_claim.holder(Instant::now());
        if self.git_claim.take_lapsed() {
            self.git_freed();
        }
    }

    // the feed keeps only the newest rows, so a huge batch costs O(FEED_MAX) under the tree lock
    fn feed_changes(
        &self,
        changes: &[Change],
        origin: Option<u64>,
        guests: &[Arc<Guest>],
        seq: Seq,
    ) {
        let Some(bus) = self.ui.as_ref().filter(|u| u.feed().is_on()) else {
            return;
        };
        let by = match origin {
            None => By::Host,
            Some(id) => By::Guest {
                id,
                name: guests
                    .iter()
                    .find(|g| g.id == id)
                    .map_or_else(unnamed_guest, |g| g.name.clone()),
            },
        };
        let rows = feed_rows(changes, &by, now_ms(), seq);
        if !rows.is_empty() {
            bus.feed().push_batch(rows);
        }
    }

    // runs with the tree lock held so guests see batches in seq order
    pub(crate) fn publish_locked(&self, tree: &Tree, changes: Vec<Change>, origin: Option<u64>) {
        if tree.pending() > 0 || self.hashing.done_due() {
            self.hashing.wake();
        }
        self.dirty.store(true, Ordering::Release);
        self.kick();
        if changes.is_empty() {
            return;
        }
        let seq = tree.seq();
        let guests = lock(&self.hub.guests);
        self.feed_changes(&changes, origin, &guests, seq);
        if let Some(t) = &self.tap {
            t.batch(seq, &changes, origin);
        }
        if guests.is_empty() {
            return;
        }
        let n = changes.len();
        let parts = batches(changes);
        for g in guests.iter() {
            let mut f = lock(&g.feed);
            if !f.live || f.lagging {
                continue;
            }
            if origin == Some(g.id) {
                f.sent = seq;
                continue;
            }
            for (done, b) in &parts {
                let s = seq.saturating_sub((n - done) as u64).max(f.sent);
                match g.link.try_push(Push::Changes {
                    seq: s,
                    changes: b.clone(),
                }) {
                    Ok(()) => f.sent = s,
                    Err(PushError::Full(_)) => {
                        f.lagging = true;
                        break;
                    }
                    Err(PushError::Closed) => break,
                }
            }
        }
    }

    // a lagging guest is fed from the tree journal, so its backlog costs no host memory
    pub(crate) fn catch_up(&self, g: &Guest) {
        if !lock(&g.feed).lagging || g.link.unacked_pushes() > UNACKED_PUSH_MAX / 2 {
            return;
        }
        let tree = self.tree();
        let mut f = lock(&g.feed);
        if !f.lagging {
            return;
        }
        let target = tree.seq();
        let base = f.sent;
        let replay = tree
            .changes_since(base)
            .filter(|c| c.len() as u64 == target.saturating_sub(base));
        match replay {
            Some(ch) => {
                for (done, b) in batches(ch) {
                    let s = base + done as u64;
                    match g.link.try_push(Push::Changes { seq: s, changes: b }) {
                        Ok(()) => f.sent = s,
                        Err(_) => return f.release(&g.link),
                    }
                }
                f.sent = target;
                f.lagging = false;
                f.release(&g.link);
                send_hashes_done(&g.link, &tree);
            }
            None => {
                if send_snapshot(&g.link, &tree).is_err() {
                    return;
                }
                f.sent = target;
                f.lagging = false;
                f.release(&g.link);
                send_hashes_done(&g.link, &tree);
                drop(f);
                drop(tree);
                self.notice(
                    Notice {
                        kind: NoticeKind::Resynced,
                        path: RelPath::root(),
                    },
                    false,
                );
            }
        }
    }

    fn attach(&self, g: &Arc<Guest>, have: Option<(IndexId, Seq)>) -> Result<(), Closed> {
        let (mut repos, srcs, claim) = {
            let r = self.rules_r();
            (r.repos(), r.exclude_srcs(), r.git_claim())
        };
        repos.truncate(BATCH_MAX);
        let mut budget = PUSH_BYTES;
        let excludes: Vec<ExcludeSrc> = srcs
            .into_iter()
            .take(BATCH_MAX)
            .filter(|x| {
                let k = x.text.0.len() + x.repo.as_str().len() + 16;
                let ok = k <= budget;
                if ok {
                    budget -= k;
                }
                ok
            })
            .collect();
        let tree = self.tree();
        let mut guests = lock(&self.hub.guests);
        g.link.send(Msg::Welcome(Welcome {
            proto: PROTO,
            project: self.project.clone(),
            index: tree.index_id(),
            seq: tree.seq(),
            fs: self.fs,
            repos,
            excludes,
            host_ns: now_ns(),
        }))?;
        // a LAN host never sends it, so the guest keeps .git read-only
        if claim {
            g.link.send(Msg::Push(Push::Notice(Notice {
                kind: NoticeKind::GitMode,
                path: RelPath::root(),
            })))?;
        }
        let seq = tree.seq();
        let replay = have
            .filter(|(i, _)| *i == tree.index_id())
            .and_then(|(_, s)| {
                tree.changes_since(s)
                    .filter(|c| c.len() as u64 == seq.saturating_sub(s))
                    .map(|c| (s, c))
            });
        match replay {
            Some((_, ch)) if ch.is_empty() => g.link.send(Msg::Push(Push::Changes {
                seq,
                changes: Vec::new(),
            }))?,
            Some((s, ch)) => {
                for (done, b) in batches(ch) {
                    g.link.send(Msg::Push(Push::Changes {
                        seq: s + done as u64,
                        changes: b,
                    }))?;
                }
            }
            None => send_snapshot(&g.link, &tree)?,
        }
        *lock(&g.feed) = Feed {
            sent: seq,
            lagging: false,
            live: true,
            replies: Vec::new(),
        };
        guests.push(g.clone());
        send_hashes_done(&g.link, &tree);
        Ok(())
    }

    // true while a figure it publishes is still moving without anything else kicking the ui, so the caller ticks again
    fn stats_to_ui(&self) -> bool {
        let (files, hash_pending) = {
            let t = self.tree();
            (
                t.len() as u64,
                u32::try_from(t.pending()).unwrap_or(u32::MAX),
            )
        };
        let guests: Vec<Arc<Guest>> = lock(&self.hub.guests).clone();
        let queues: Vec<(u64, u32, u64, u64)> = guests
            .iter()
            .map(|g| {
                (
                    g.id,
                    g.queued(),
                    g.tx.load(Ordering::Relaxed),
                    g.rx.load(Ordering::Relaxed),
                )
            })
            .collect();
        let st = &self.stats;
        let (fetches, commits, refused, merged, tx, rx) = (
            st.fetches.load(Ordering::Relaxed),
            st.commits.load(Ordering::Relaxed),
            st.refused.load(Ordering::Relaxed),
            st.merged.load(Ordering::Relaxed),
            st.tx.load(Ordering::Relaxed),
            st.rx.load(Ordering::Relaxed),
        );
        self.ui(|s| {
            s.stats.files = files;
            s.stats.fetches = fetches;
            s.stats.commits = commits;
            s.stats.refused = refused;
            s.stats.merged = merged;
            s.stats.tx = tx;
            s.stats.rx = rx;
            s.stats.hash_pending = hash_pending;
            for &(id, n, gtx, grx) in &queues {
                if s.peers.iter().any(|p| p.id == id) {
                    let io = s.peer_io(id);
                    io.pending = n;
                    io.tx = gtx;
                    io.rx = grx;
                }
            }
        });
        hash_pending > 0 || queues.iter().any(|&(_, n, _, _)| n > 0)
    }
}

// probes with an internal name, which watchers and scans never report
fn detect_fs(root: BorrowedFd<'_>, seed: u64) -> FsTraits {
    let name = format!("{TMP_PREFIX}probe{seed:x}\u{e9}");
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(fd) =
        crate::sys::fs::openat(root, name.as_str(), flags, Mode::from_bits_truncate(0o600))
    else {
        return FsTraits {
            case_fold: false,
            norm_fold: false,
        };
    };
    drop(fd);
    let case_fold = sys::stat_key_at(root, &name.to_uppercase()).is_ok();
    let norm_fold = sys::stat_key_at(root, &name.replace('\u{e9}', "e\u{301}")).is_ok();
    let _ = crate::sys::fs::unlinkat(root, name.as_str(), AtFlags::empty());
    FsTraits {
        case_fold,
        norm_fold,
    }
}

fn prime_rules(root_fd: BorrowedFd<'_>, root: &Path, rules: &mut Rules) {
    if root.join(".git").symlink_metadata().is_ok() {
        repo::register(rules, root, &RelPath::root());
    } else {
        repo::register_plain_root(rules, root);
    }
    if let Ok(p) = RelPath::new(".gitignore")
        && let Some(t) = read_rule(root_fd, &p)
    {
        rules.update_rule_file(&p, Some(&t));
    }
}

// rebuilds repo and rule registrations from a persisted index, so replayed events classify correctly
fn rules_from_tree(root_fd: BorrowedFd<'_>, root: &Path, tree: &Tree, rules: &mut Rules) {
    let mut repos: Vec<RelPath> = Vec::new();
    let mut files: Vec<RelPath> = Vec::new();
    tree.walk_matching_paths(
        |name, e| {
            name.as_str() == ".git"
                || (name.as_str() == ".gitignore"
                    && e.meta.kind == Kind::File
                    && e.domain == Domain::Synced)
        },
        |path, _| {
            if let Some((dir, ".git")) = path.split_last() {
                if let Ok(repo) = RelPath::new(dir) {
                    repos.push(repo);
                }
            } else {
                files.push(path);
            }
        },
    );
    if !repos.iter().any(RelPath::is_root) {
        repo::register_plain_root(rules, root);
    }
    for wt in &repos {
        repo::register(rules, root, wt);
    }
    for f in &files {
        let text = read_rule(root_fd, f);
        rules.update_rule_file(f, text.as_deref());
    }
}

// stale temps from a crashed run. one of this run's can have an old time already, that of the file it is to become
fn sweep_temps(core: &Core, started: SystemTime) {
    let own = core.tmp_own();
    let cutoff = started
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let mut dirs = vec![RelPath::root()];
    let in_git = core.rules_r().git_claim();
    {
        let tree = core.tree();
        tree.walk_matching_paths(
            |_, e| e.meta.kind == Kind::Dir && (e.domain == Domain::Synced || in_git),
            |path, _| dirs.push(path),
        );
    }
    dirs.par_iter().for_each(|d| {
        let Ok(fd) = sys::open_beneath(core.root.as_fd(), d, OFlags::RDONLY | OFlags::DIRECTORY)
        else {
            return;
        };
        let mut names = Vec::new();
        if sys::read_names(fd.as_fd(), &mut names).is_err() {
            return;
        }
        for name in &names {
            let name = name.as_str();
            if !name.starts_with(TMP_PREFIX) || name.starts_with(&own) {
                continue;
            }
            if let Ok(st) = sys::stat_key_at(fd.as_fd(), name)
                && sys::kind_of_mode(st.mode) == Some(Kind::File)
                && st.mtime_ns.max(st.ctime_ns) < cutoff
            {
                let _ = crate::sys::fs::unlinkat(fd.as_fd(), name, AtFlags::empty());
            }
        }
    });
}

fn spawn<F: FnOnce() + Send + 'static>(name: &str, f: F) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.into()).spawn(f)
}

fn box_until() -> u64 {
    now_unix().saturating_add(BOX_APPROVAL.as_secs())
}

pub fn run(mut cfg: HostCfg, ui: Arc<UiBus>, cmds: Receiver<UiCmd>) -> io::Result<()> {
    let root_path = crate::sys::paths::canonicalize(&cfg.root)?;
    let project = match cfg.project.take() {
        Some(p) => p,
        None => root_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| Name::new(n).ok())
            .map_or_else(
                || Name::new("project").map_err(|_| io::Error::other("project name")),
                Ok,
            )?,
    };
    let (lan_front, relay_front) = match cfg.front {
        Front::Lan => (true, None),
        Front::Cloud(f) => (false, Some(f)),
        Front::Both(f) => (true, Some(f)),
    };
    let lan = if lan_front {
        let id = Arc::new(Identity::load_or_create(&cfg.config_dir)?);
        let trust = Arc::new(Trust::load(&cfg.config_dir)?);
        Some((id, trust))
    } else {
        None
    };
    ui.update(|s| {
        s.role = Role::Host;
        s.project = Some(project.clone());
        s.peers.clear();
        s.pairing = None;
    });

    let engine = Engine::start(EngineCfg {
        root: root_path,
        state_dir: cfg.state_dir.clone(),
        project: project.clone(),
        watch: true,
        tap: None,
        ui: Some(ui.clone()),
        git_claim: false,
        admit_write: None,
        untrusted_tree: false,
    })?;
    let core = engine.core().clone();
    let busy = core.stats_to_ui();
    let kick_rx = engine.wake();

    let mut listener = None;
    let mut advert = None;
    let mut signal = None;
    let mut trust = None;
    let mut own = None;
    let mut lan_rx: Receiver<Result<Incoming, NetError>> = never();
    match lan {
        Some((id, t)) => {
            let hub = LanHub::new(id.id(), true);
            let _ = core.lan.set(hub.clone());
            if let Some(spec) = &cfg.peer {
                signal = Some(SignalCfg::With(Arc::new(hub.host_sig(spec.name.clone()))));
            }
            let l = Listener::bind(cfg.listen, id.clone(), t.clone(), cfg.allow_pairing)?;
            own = Some(id.id());
            let at = l.local_addr();
            ui.update(|s| {
                if let Some(shown) = s.listen.as_mut().filter(|a| a.port() == 0) {
                    shown.set_port(at.port());
                }
            });
            if let Some(spec) = &mut cfg.peer {
                spec.host_addr = Some(at);
            }
            l.set_hello(HsHello {
                proto: PROTO,
                role: Role::Host,
                name: project.clone(),
                verify: false,
            });
            if cfg.advertise {
                advert = match discover::advertise(
                    &project,
                    l.local_addr().port(),
                    &id.id(),
                    cfg.all_ifaces,
                ) {
                    Ok(a) => Some(a),
                    Err(_) => {
                        ui.update(|s| {
                            if !s.hints.contains(&MDNS_HINT) {
                                s.hints.push(MDNS_HINT);
                            }
                        });
                        None
                    }
                };
            }
            lan_rx = l.incoming().clone();
            listener = Some(l);
            trust = Some(t);
        }
        None => {
            signal = cfg
                .peer
                .as_ref()
                .and_then(|p| p.account.clone())
                .map(SignalCfg::Server);
        }
    }
    let node = match (cfg.peer.take(), signal) {
        (Some(spec), Some(signal)) => match NodeSeat::start(spec, signal) {
            Ok(n) => Some(n),
            Err(e) => {
                core.ui(|s| s.alert(format!("the peer node did not start: {e}")));
                None
            }
        },
        _ => None,
    };
    if let (Some(_), Some(l)) = (&node, &listener) {
        l.accept_peers(true);
    }
    let peers = node.as_ref().map(|n| n.seat().clone());
    let mut host = Host::new(&engine, trust, peers);
    host.own = own;
    host.uplink = cfg.uplink.take();
    let mut rx = match relay_front.map(|f| host.attach_relay(f)) {
        Some(Ok(rx)) => rx,
        Some(Err(e)) => {
            core.ui(|s| s.alert(format!("the relay front did not attach: {e}")));
            RelayRx::off()
        }
        None => RelayRx::off(),
    };
    let mut ctl_rx: Receiver<HostCtl> = cfg.ctl.take().unwrap_or_else(never);
    let mut ui_due: Option<Instant> = busy.then(|| Instant::now() + UI_EVERY);
    let renew = tick(BOX_RENEW_EVERY);
    loop {
        let pair_rx = host
            .pending
            .as_ref()
            .and_then(Pairing::sess)
            .map_or_else(never, |s| s.inbox.clone());
        let pair_tick = host.pending.as_ref().map_or_else(never, |p| at(p.deadline));
        let ui_tick = ui_due.map_or_else(never, at);
        select! {
            recv(lan_rx) -> r => match r {
                Ok(r) => host.arrived(r),
                Err(_) => break,
            },
            recv(rx.incoming) -> r => match r {
                Ok(r) => host.arrived(r),
                Err(_) if host.trust.is_none() => break,
                Err(_) => {
                    host.detach_relay();
                    rx = RelayRx::off();
                }
            },
            recv(cmds) -> c => match c {
                Ok(UiCmd::Quit) | Err(_) => break,
                Ok(c) if node.as_ref().is_some_and(|n| n.answer(&c)) => {}
                Ok(c) => host.command(c),
            },
            recv(pair_rx) -> m => host.pairing_msg(m.ok()),
            recv(pair_tick) -> _ => host.lapse(),
            recv(ctl_rx) -> m => match m {
                Ok(c) => {
                    if let Some(next) = host.ctl(c) {
                        rx = next;
                    }
                }
                Err(_) => ctl_rx = never(),
            },
            recv(rx.revoke) -> k => match k {
                Ok(k) => {
                    engine.drop_relayed_key(&k);
                }
                Err(_) => rx.revoke = never(),
            },
            recv(rx.vouch) -> v => match v {
                Ok(v) => host.vouch(v),
                Err(_) => rx.vouch = never(),
            },
            recv(kick_rx) -> _ => {
                if core.is_lost() {
                    break;
                }
                if ui_due.is_none() {
                    ui_due = Some(Instant::now() + UI_EVERY);
                }
            },
            recv(ui_tick) -> _ => {
                ui_due = core.stats_to_ui().then(|| Instant::now() + UI_EVERY);
            },
            recv(renew) -> _ => {
                host.renew_boxes();
                // with no guest there is no ping to do it
                core.kept.prune();
            }
        }
    }

    // the node's jobs and sessions end while the engine still serves
    if let Some(n) = node {
        n.stop();
    }
    drop(advert);
    drop(listener);
    host.pairing_end(true);
    drop(host);
    let res = engine.stop();
    core.ui(|s| s.pairing = None);
    res
}

struct Pairing {
    id: u64,
    ask: Asked,
    deadline: Instant,
    host_ok: bool,
    guest_ok: bool,
    early: Option<Hello>,
    // the ceiling the user picked when approving; None takes the role shown
    ceiling: Option<Ceiling>,
}

// what the one open prompt is about
enum Asked {
    // lan pairing, remembered in the trust store
    Lan(Session),
    // a relay guest compared by its code, remembered in the approvals
    Relay {
        sess: Session,
        role: Ceiling,
        name: Name,
    },
    // no code: an approved key whose roster role is above its ceiling
    Raise {
        key: PeerKey,
        name: Name,
        to: Ceiling,
    },
    // no code: a machine an editor guest vouched for
    Vouch(Vouched),
}

impl Pairing {
    fn sess(&self) -> Option<&Session> {
        match &self.ask {
            Asked::Lan(s) | Asked::Relay { sess: s, .. } => Some(s),
            Asked::Raise { .. } | Asked::Vouch(_) => None,
        }
    }
}

// the front door of a host: pairing, approvals and the revoke commands, handing sessions to the engine
struct Host<'a> {
    engine: &'a Engine,
    core: Arc<Core>,
    // None when a carrier admits peers for this host
    trust: Option<Arc<Trust>>,
    // a relay host's admission and approvals; set while the host has a relay front
    relay: Option<Arc<RelayAdmit>>,
    // takes this host online and offline; None on a host that cannot
    uplink: Option<Arc<Uplink>>,
    pending: Option<Pairing>,
    // raises the user turned down, not asked again while this host runs
    declined: Vec<(PeerKey, Ceiling)>,
    // machines refused a prompt for now, and how often the user turned each down
    cooling: FxHashMap<PeerKey, Cooling>,
    // when each guest's recent vouches arrived
    vouches: FxHashMap<PeerKey, VecDeque<Instant>>,
    // this host's peer node, which takes paired guests' peer sessions from the listener
    peers: Option<Arc<Seat>>,
    // the key this machine signs in with on the lan
    own: Option<PeerKey>,
}

#[derive(Clone, Copy, Debug)]
struct Cooling {
    until: Instant,
    rejects: u32,
}

fn prompt_deadline() -> (Instant, u64) {
    (
        Instant::now() + Duration::from_secs(PAIR_TIMEOUT_S),
        now_ms() + PAIR_TIMEOUT_S * 1000,
    )
}

fn vouched_name(key: &PeerKey) -> Name {
    Name::new(&format!("vouched-{}", &key.fpr_hex()[..8])).unwrap_or_else(|_| unnamed_guest())
}

fn key_name(key: &PeerKey) -> Name {
    Name::new(&key.fpr_hex()).unwrap_or_else(|_| unnamed_guest())
}

fn shown(name: &Name, key: &PeerKey) -> String {
    format!(
        "{} ({})",
        crate::tui::view::clean(name.as_str(), 40),
        key.fpr_hex()
    )
}

// the channels of a host's relay front, which the select loop reads while the front is up
struct RelayRx {
    incoming: Receiver<Result<Incoming, NetError>>,
    revoke: Receiver<PeerKey>,
    vouch: Receiver<Vouched>,
}

impl RelayRx {
    fn off() -> Self {
        Self {
            incoming: never(),
            revoke: never(),
            vouch: never(),
        }
    }
}

impl<'a> Host<'a> {
    fn new(engine: &'a Engine, trust: Option<Arc<Trust>>, peers: Option<Arc<Seat>>) -> Self {
        Self {
            engine,
            core: engine.core().clone(),
            trust,
            relay: None,
            uplink: None,
            pending: None,
            declined: Vec::new(),
            cooling: FxHashMap::default(),
            vouches: FxHashMap::default(),
            peers,
            own: None,
        }
    }
}

impl Host<'_> {
    // the relay front goes up beside whatever front the host has; its guests are admitted by the roster and approvals
    fn attach_relay(&mut self, front: RelayFront) -> io::Result<RelayRx> {
        if front.relay.is_halted() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the relay front was stopped before this host took it",
            ));
        }
        let (tx, vouch) = bounded(VOUCH_QUEUE);
        self.engine.on_vouch(tx);
        self.relay = Some(front.relay);
        Ok(RelayRx {
            incoming: front.incoming,
            revoke: front.revoke,
            vouch,
        })
    }

    // only the relay front ends: its sessions, prompts and cooldowns go, and the lan front and its guests stay
    fn detach_relay(&mut self) {
        self.relay = None;
        self.engine.clear_vouch();
        if self
            .pending
            .as_ref()
            .is_some_and(|p| !matches!(p.ask, Asked::Lan(_)))
        {
            self.pairing_end(true);
        }
        self.engine.close_relayed(CloseReason::Local);
        self.declined.clear();
        self.cooling.clear();
        self.vouches.clear();
    }

    fn arrived(&mut self, r: Result<Incoming, NetError>) {
        match r {
            Ok(inc) => self.incoming(inc),
            Err(NetError::PairingLimited) => self.core.ui(|s| s.hint(PAIR_LIMIT_HINT)),
            Err(NetError::Rejected(Reject::Outdated)) => {
                self.core.ui(|s| s.hint(OUTDATED_GUEST_HINT))
            }
            Err(_) => {}
        }
    }

    fn is_own(&self, key: &PeerKey) -> bool {
        self.own == Some(*key) || self.relay.as_ref().is_some_and(|r| r.is_own(key))
    }

    fn admitted_by_relay(&self, key: &PeerKey) -> Option<Attach> {
        self.relay.as_ref().and_then(|r| r.admitted(key))
    }

    fn incoming(&mut self, inc: Incoming) {
        match inc {
            Incoming::Known(sess, entry) => {
                let admitted = self
                    .trust
                    .as_ref()
                    .and_then(|t| t.admitted(&sess.link.peer()))
                    .filter(|_| entry.role == Role::Guest);
                let Some(a) = admitted else {
                    sess.link.close(CloseReason::Revoked);
                    return;
                };
                let who = Attach {
                    name: sess.hello.name.clone(),
                    read_only: a.read_only,
                };
                let _ = self.engine.attach(sess, who);
            }
            // a mount of the project on the machine that hosts it, which could write to the root anyway
            Incoming::Own(sess) => {
                let who = Attach {
                    name: sess.hello.name.clone(),
                    read_only: false,
                };
                let _ = self.engine.attach(sess, who);
            }
            // the key may have been denied while the session waited in the queue
            Incoming::Admitted(sess, _) => match self.admitted_by_relay(&sess.link.peer()) {
                Some(who) => {
                    let _ = self.engine.attach_relayed(sess, who, None);
                }
                None => sess.link.close(CloseReason::Revoked),
            },
            Incoming::Approval(sess, Approve::Code { name, role, .. }) => {
                self.ask_code(sess, name, role);
            }
            Incoming::Approval(sess, Approve::Raise { from, to, .. }) => {
                let key = sess.link.peer();
                let Some(attach) = self.admitted_by_relay(&key) else {
                    sess.link.close(CloseReason::Revoked);
                    return;
                };
                let name = attach.name.clone();
                if self.engine.attach_relayed(sess, attach, None).is_ok() {
                    self.ask_raise(key, name, from, to);
                }
            }
            // dropping the stream refuses it when no node runs here
            Incoming::Peer(p) => {
                if let Some(n) = self.peers.as_ref().and_then(|s| s.node()) {
                    n.adopt(p.stream, p.est, p.hello);
                }
            }
            Incoming::Pairing(sess) => {
                self.core.ui(|s| s.hints.retain(|h| *h != PAIR_LIMIT_HINT));
                let Some(sas) = sess.sas else {
                    sess.link
                        .close(CloseReason::Protocol("pairing without sas"));
                    return;
                };
                if self.trust.is_none() || self.pending.is_some() || self.engine.full() {
                    let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
                    sess.link.close(CloseReason::Local);
                    return;
                }
                let id = self.engine.next_id();
                let (deadline, expires_ms) = prompt_deadline();
                let prompt = PairPrompt {
                    peer: id,
                    name: sess.hello.name.clone(),
                    sas: Some(sas),
                    expires_ms,
                    relay: None,
                };
                self.core.ui(|s| s.pairing = Some(prompt));
                self.open(id, Asked::Lan(sess), deadline);
            }
        }
    }

    fn open(&mut self, id: u64, ask: Asked, deadline: Instant) {
        self.pending = Some(Pairing {
            id,
            ask,
            deadline,
            host_ok: false,
            guest_ok: false,
            early: None,
            ceiling: None,
        });
    }

    // one approval at a time: a reject before any verify tells the guest the host is busy with another
    fn ask_code(&mut self, sess: Session, name: Name, role: Ceiling) {
        let Some(sas) = sess.sas else {
            sess.link
                .close(CloseReason::Protocol("approval without a code"));
            return;
        };
        let cooling = self.cooling(&sess.link.peer(), Instant::now());
        if self.relay.is_none() || self.pending.is_some() || self.engine.full() || cooling {
            let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
            sess.link.close(CloseReason::Local);
            return;
        }
        if sess.link.send(Msg::Pair(PairStep::Verify)).is_err() {
            return;
        }
        let id = self.engine.next_id();
        let (deadline, expires_ms) = prompt_deadline();
        let prompt = PairPrompt {
            peer: id,
            name: name.clone(),
            sas: Some(sas),
            expires_ms,
            relay: Some(RelayAsk {
                fpr: sess.link.peer().fpr(),
                role,
                kind: AskKind::Approve,
            }),
        };
        self.core.ui(|s| s.pairing = Some(prompt));
        self.open(id, Asked::Relay { sess, role, name }, deadline);
    }

    // the session already runs at its ceiling; the question needs no code
    fn ask_raise(&mut self, key: PeerKey, name: Name, from: Ceiling, to: Ceiling) {
        if self.pending.is_some() || self.declined.contains(&(key, to)) {
            return;
        }
        let id = self.engine.next_id();
        let (deadline, expires_ms) = prompt_deadline();
        let prompt = PairPrompt {
            peer: id,
            name: name.clone(),
            sas: None,
            expires_ms,
            relay: Some(RelayAsk {
                fpr: key.fpr(),
                role: to,
                kind: AskKind::Raise { from },
            }),
        };
        self.core.ui(|s| s.pairing = Some(prompt));
        self.open(id, Asked::Raise { key, name, to }, deadline);
    }

    fn cooling(&self, key: &PeerKey, now: Instant) -> bool {
        self.cooling.get(key).is_some_and(|c| c.until > now)
    }

    // a reject keeps the machine away longer each time, and the third one denies it for good
    fn turned_down(&mut self, key: PeerKey, name: &Name) {
        let now = Instant::now();
        self.cooling.retain(|_, c| c.until + COOLDOWN_MAX > now);
        let c = self.cooling.entry(key).or_insert(Cooling {
            until: now,
            rejects: 0,
        });
        c.rejects += 1;
        let rejects = c.rejects;
        c.until = now
            + REJECT_COOLDOWN
                .saturating_mul(1 << (rejects - 1).min(16))
                .min(COOLDOWN_MAX);
        if rejects >= REJECTS_TO_DENY
            && let Some(relay) = self.relay.clone()
            && self.deny_key(&relay, &key, name).is_ok()
        {
            let who = shown(name, &key);
            self.core.ui(|s| {
                s.alert(format!(
                    "{who} was turned down {REJECTS_TO_DENY} times and is denied now; `proj trust allow` lifts it"
                ))
            });
        }
    }

    fn lapsed(&mut self, key: PeerKey) {
        let until = Instant::now() + LAPSED_COOLDOWN;
        let c = self
            .cooling
            .entry(key)
            .or_insert(Cooling { until, rejects: 0 });
        c.until = c.until.max(until);
    }

    // the relay machine the open prompt compares a code with
    fn prompted_key(&self) -> Option<(PeerKey, Name)> {
        match &self.pending.as_ref()?.ask {
            Asked::Relay { sess, name, .. } => Some((sess.link.peer(), name.clone())),
            Asked::Lan(_) | Asked::Raise { .. } | Asked::Vouch(_) => None,
        }
    }

    // the prompt ran out of time
    fn lapse(&mut self) {
        let key = self.prompted_key();
        self.pairing_end(true);
        if let Some((k, _)) = key {
            self.lapsed(k);
        }
    }

    fn pairing_end(&mut self, tell: bool) {
        let Some(p) = self.pending.take() else { return };
        match &p.ask {
            Asked::Lan(sess) | Asked::Relay { sess, .. } => {
                if tell {
                    let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
                }
                sess.link.close(CloseReason::Local);
            }
            Asked::Raise { key, to, .. } => self.declined.push((*key, *to)),
            Asked::Vouch(_) => {}
        }
        self.core.ui(|s| s.pairing = None);
    }

    fn pairing_msg(&mut self, m: Option<In>) {
        let key = self.prompted_key();
        let Some(p) = self.pending.as_mut() else {
            return;
        };
        match m {
            Some(In::Msg(Msg::Pair(PairStep::GuestConfirmed))) => {
                p.guest_ok = true;
                self.finish_pairing();
                return;
            }
            Some(In::Msg(Msg::Hello(h))) if p.early.is_none() => {
                p.early = Some(h);
                return;
            }
            Some(In::Msg(Msg::Pair(PairStep::Rejected) | Msg::Bye(_)))
            | Some(In::Closed(_))
            | None => self.pairing_end(false),
            Some(_) => {
                if let Some(s) = p.sess() {
                    s.link
                        .close(CloseReason::Protocol("unexpected message during pairing"));
                }
                self.pairing_end(false);
            }
        }
        // the machine dropped its own prompt
        if let Some((k, _)) = key {
            self.lapsed(k);
        }
    }

    fn finish_pairing(&mut self) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|p| p.host_ok && p.guest_ok)
        {
            return;
        }
        let Some(p) = self.pending.take() else { return };
        self.core.ui(|s| s.pairing = None);
        match p.ask {
            Asked::Lan(sess) => {
                let entry = TrustEntry {
                    key: sess.link.peer(),
                    public: sess.link.peer_keys().clone(),
                    role: Role::Guest,
                    name: sess.hello.name.clone(),
                    added_unix: now_unix(),
                };
                let saved = self.trust.as_ref().is_some_and(|t| t.add(entry).is_ok());
                if !saved {
                    let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
                    sess.link.close(CloseReason::Local);
                    return;
                }
                let who = Attach {
                    name: sess.hello.name.clone(),
                    read_only: false,
                };
                let _ = self.engine.attach_with(sess, who, p.early);
            }
            Asked::Relay { sess, role, name } => {
                let Some(relay) = self.relay.clone() else {
                    sess.link.close(CloseReason::Local);
                    return;
                };
                let key = sess.link.peer();
                let saved = relay.approvals().approve(Approval {
                    key,
                    public: sess.link.peer_keys().clone(),
                    ceiling: p.ceiling.unwrap_or(role),
                    name,
                    added_unix: now_unix(),
                    via: Via::Sas,
                });
                if saved.is_err() {
                    let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
                    sess.link.close(CloseReason::Local);
                    return;
                }
                // the roster may have changed while the user looked at the code
                match relay.admitted(&key) {
                    Some(who) => {
                        let _ = self.engine.attach_relayed(sess, who, p.early);
                    }
                    None => sess.link.close(CloseReason::Revoked),
                }
            }
            Asked::Raise { key, to, .. } => {
                let Some(relay) = &self.relay else { return };
                if relay
                    .approvals()
                    .raise(&key, p.ceiling.unwrap_or(to))
                    .unwrap_or(false)
                {
                    self.engine.reattach_key(&key);
                }
            }
            Asked::Vouch(v) => {
                let Some(relay) = self.relay.clone() else {
                    return;
                };
                let ceiling = p.ceiling.map_or(v.ceiling, |c| c.min(v.ceiling));
                // the voucher may have been denied, dropped or lowered while the prompt was open
                if let Err(why) = relay.vouch_check(&v.from, ceiling) {
                    self.core.ui(|s| s.hint(why));
                    return;
                }
                self.approve_vouched(&v, ceiling);
            }
        }
    }

    // an editor guest vouched for another machine; it is never used to raise a key approved already
    fn vouch(&mut self, v: Vouched) {
        let Some(relay) = self.relay.clone() else {
            return;
        };
        if let Err(why) = relay.vouch_check(&v.from, v.ceiling) {
            self.core.ui(|s| s.hint(why));
            return;
        }
        let key = v.public.id();
        if !matches!(relay.approvals().standing(&key), Standing::Unknown) {
            return;
        }
        if !self.vouch_allowed(v.from, Instant::now()) {
            self.core.ui(|s| s.hint(VOUCH_RATE_HINT));
            return;
        }
        if !relay.vouch_asks() {
            self.approve_vouched(&v, v.ceiling);
            return;
        }
        if self.pending.is_some() {
            self.core.ui(|s| s.hint(VOUCH_BUSY_HINT));
            return;
        }
        let id = self.engine.next_id();
        let (deadline, expires_ms) = prompt_deadline();
        let prompt = PairPrompt {
            peer: id,
            name: vouched_name(&key),
            sas: None,
            expires_ms,
            relay: Some(RelayAsk {
                fpr: key.fpr(),
                role: v.ceiling,
                kind: AskKind::Vouch {
                    by: v.from_name.clone(),
                },
            }),
        };
        self.core.ui(|s| s.pairing = Some(prompt));
        self.open(id, Asked::Vouch(v), deadline);
    }

    // at most VOUCH_RATE vouches per guest in any VOUCH_WINDOW, each one a rewrite of the approvals
    fn vouch_allowed(&mut self, from: PeerKey, now: Instant) -> bool {
        self.vouches.retain(|_, q| {
            q.back()
                .is_some_and(|t| now.duration_since(*t) < VOUCH_WINDOW)
        });
        let q = self.vouches.entry(from).or_default();
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) >= VOUCH_WINDOW)
        {
            q.pop_front();
        }
        if q.len() >= VOUCH_RATE {
            return false;
        }
        q.push_back(now);
        true
    }

    // a vouch is for a sandbox, so its approval lapses like one the host made
    fn approve_vouched(&self, v: &Vouched, ceiling: Ceiling) {
        let Some(relay) = &self.relay else { return };
        let key = v.public.id();
        let saved = relay.approvals().approve_until(
            Approval {
                key,
                public: v.public.clone(),
                ceiling,
                name: vouched_name(&key),
                added_unix: now_unix(),
                via: Via::Vouch(v.from),
            },
            box_until(),
        );
        match saved {
            Ok(()) => self.core.ui(|s| s.hint(VOUCHED_HINT)),
            Err(e) => {
                let by = shown(&v.from_name, &v.from);
                self.core
                    .ui(|s| s.alert(format!("a vouch from {by} was not taken: {e}")));
            }
        }
    }

    // denies a key with every machine its vouches led to and drops their sessions; a deny that is not saved still drops them, and says so
    fn deny_key(
        &mut self,
        relay: &RelayAdmit,
        key: &PeerKey,
        name: &Name,
    ) -> io::Result<Vec<PeerKey>> {
        let chained = relay.approvals().vouched_by(key);
        let res = relay.approvals().revoke(key, name, now_unix());
        let vouched = match &res {
            Ok(r) => r.vouched.clone(),
            Err(_) => chained,
        };
        // a vouch still at the prompt goes with its voucher
        let from_denied = self.pending.as_ref().is_some_and(|p| {
            matches!(&p.ask, Asked::Vouch(v)
                if v.from == *key || vouched.iter().any(|a| a.key == v.from))
        });
        if from_denied {
            self.pairing_end(false);
        }
        self.engine.drop_key(key);
        for a in &vouched {
            self.engine.drop_key(&a.key);
        }
        let who = shown(name, key);
        if !vouched.is_empty() {
            let list: Vec<String> = vouched.iter().map(|a| shown(&a.name, &a.key)).collect();
            self.core.ui(|s| {
                s.alert(format!(
                    "denying {who} also denied the machines it vouched for: {}; `proj trust allow NAME` lifts one, then it needs a fresh approval",
                    list.join(", ")
                ))
            });
        }
        match res {
            Ok(_) => Ok(std::iter::once(*key)
                .chain(vouched.iter().map(|a| a.key))
                .collect()),
            Err(e) => {
                self.core.ui(|s| {
                    s.alert(format!(
                        "revoking {who} was not saved ({e}): its session was dropped but it is still approved; retry with `proj forget {}`",
                        key.fpr_hex()
                    ))
                });
                Err(e)
            }
        }
    }

    // keys this relay host may deny although it never approved them: on the roster, cooling down, or at the prompt
    fn unapproved_keys(&self, relay: &RelayAdmit) -> Vec<(PeerKey, Name)> {
        let mut out: Vec<(PeerKey, Name)> = Vec::new();
        let mut add = |k: PeerKey, name: Name| {
            if !out.iter().any(|(x, _)| *x == k)
                && matches!(relay.approvals().standing(&k), Standing::Unknown)
            {
                out.push((k, name));
            }
        };
        if let Some((k, name)) = self.prompted_key() {
            add(k, name);
        }
        for k in relay.roster().keys() {
            add(k, key_name(&k));
        }
        for k in self.cooling.keys() {
            add(*k, key_name(k));
        }
        out
    }

    fn command(&mut self, c: UiCmd) {
        match c {
            UiCmd::Accept(id, ceiling) => {
                if let Some(p) = self.pending.as_mut()
                    && p.id == id
                    && !p.host_ok
                {
                    p.host_ok = true;
                    p.ceiling = ceiling;
                    match p.sess() {
                        Some(s) => {
                            let _ = s.link.send(Msg::Pair(PairStep::HostAccepted));
                        }
                        // nobody on the other side compares a code
                        None => p.guest_ok = true,
                    }
                    self.core.ui(|s| s.accepted = Some(id));
                    self.finish_pairing();
                }
            }
            UiCmd::Reject(id) => {
                if self.pending.as_ref().is_some_and(|p| p.id == id) {
                    let key = self.prompted_key();
                    self.pairing_end(true);
                    if let Some((k, name)) = key {
                        self.turned_down(k, &name);
                    }
                }
            }
            UiCmd::Deny(id) => {
                let Some(p) = self.pending.as_ref().filter(|p| p.id == id) else {
                    return;
                };
                let who = match &p.ask {
                    Asked::Relay { sess, name, .. } => Some((sess.link.peer(), name.clone())),
                    Asked::Raise { key, name, .. } => Some((*key, name.clone())),
                    Asked::Vouch(v) => Some((v.public.id(), vouched_name(&v.public.id()))),
                    Asked::Lan(_) => None,
                };
                self.pairing_end(true);
                if let (Some((k, name)), Some(relay)) = (who, self.relay.clone()) {
                    let _ = self.deny_key(&relay, &k, &name);
                }
            }
            UiCmd::Revoke(id) => {
                let guest = lock(&self.core.hub.guests)
                    .iter()
                    .find(|g| g.id == id)
                    .map(|g| (g.key, g.name.clone()));
                let Some((k, name)) = guest else { return };
                // this machine's own mount only ends: it has no trust entry or approval to take away
                if self.is_own(&k) {
                    self.engine.drop_key(&k);
                    return;
                }
                // a revoked relay guest needs `proj trust allow` and a fresh code before it attaches again
                if let Some(relay) = self.relay.clone() {
                    let _ = self.deny_key(&relay, &k, &name);
                }
                if let Some(t) = &self.trust
                    && let Ok(gone) = t.forget(&k.to_b64())
                {
                    self.drop_keys(&gone);
                }
                if self.relay.is_none() && self.trust.is_none() {
                    self.engine.drop_key(&k);
                }
            }
            UiCmd::GoOnline => self.lifecycle(true),
            UiCmd::GoOffline => self.lifecycle(false),
            UiCmd::Join(_)
            | UiCmd::Confirm(_)
            | UiCmd::ReleaseGit
            | UiCmd::Quit
            | UiCmd::Exec(..)
            | UiCmd::Verify(..) => {}
        }
    }

    // going online or offline takes network calls, so it runs beside the loop and says why it failed
    fn lifecycle(&self, online: bool) {
        let Some(up) = self.uplink.clone() else {
            let why = if online {
                "this host is online already"
            } else {
                "this host serves only through the cloud; quit it to take it offline"
            };
            self.core.ui(|s| s.alert(why.to_owned()));
            return;
        };
        let core = self.core.clone();
        let spawned = spawn("proj-uplink", move || {
            let done = if online {
                up.go_online().map(drop)
            } else {
                up.go_offline()
            };
            if let Err(e) = done {
                let verb = if online { "go online" } else { "go offline" };
                core.ui(|s| s.alert(format!("cannot {verb}: {e}")));
            }
        });
        if spawned.is_err() {
            self.core
                .ui(|s| s.alert("cannot start the thread that changes the cloud front".to_owned()));
        }
    }

    // Some when the loop must read another relay front from now on
    fn ctl(&mut self, c: HostCtl) -> Option<RelayRx> {
        match c {
            HostCtl::Forget { selector, reply } => {
                let _ = reply.send(self.forget(&selector));
                None
            }
            HostCtl::Approve {
                public,
                ceiling,
                name,
                reply,
            } => {
                let r = match &self.relay {
                    Some(relay) => relay.approvals().approve_until(
                        Approval {
                            key: public.id(),
                            public,
                            ceiling,
                            name,
                            added_unix: now_unix(),
                            via: Via::Local,
                        },
                        box_until(),
                    ),
                    None => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "a lan host pairs by code; use `proj trust add` for a pre-shared key",
                    )),
                };
                let _ = reply.send(r);
                None
            }
            HostCtl::GoOnline { front, reply } => {
                if self.relay.is_some() {
                    let _ = reply.send(Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "this host is online already",
                    )));
                    return None;
                }
                match self.attach_relay(front) {
                    Ok(next) => {
                        let _ = reply.send(Ok(()));
                        Some(next)
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        None
                    }
                }
            }
            HostCtl::GoOffline { reply } => {
                let refused = if self.relay.is_none() {
                    Some(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "this host is not online",
                    ))
                } else if self.trust.is_none() {
                    Some(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "this host serves only through the cloud; quit it to take it offline",
                    ))
                } else {
                    None
                };
                let down = refused.is_none();
                if down {
                    self.detach_relay();
                }
                let _ = reply.send(refused.map_or(Ok(()), Err));
                down.then(RelayRx::off)
            }
        }
    }

    // a relay host denies what it forgets, so the key cannot come back through the roster;
    // a machine it never approved is named by key id or fingerprint. a host with both fronts forgets from both stores
    fn forget(&mut self, selector: &str) -> io::Result<usize> {
        let relayed = match self.relay.clone() {
            Some(relay) => self.forget_relay(&relay, selector),
            None => Ok(Vec::new()),
        };
        let paired = match &self.trust {
            Some(t) => t.forget(selector).map(|gone| {
                self.drop_keys(&gone);
                gone.into_iter().map(|e| e.key).collect::<Vec<_>>()
            }),
            None => Ok(Vec::new()),
        };
        let mut keys = relayed?;
        for k in paired? {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        Ok(keys.len())
    }

    fn forget_relay(&mut self, relay: &RelayAdmit, selector: &str) -> io::Result<Vec<PeerKey>> {
        let sel = selector.trim();
        let mut named: Vec<(PeerKey, Name)> = relay
            .approvals()
            .matching(sel)
            .into_iter()
            .map(|a| (a.key, a.name))
            .collect();
        named.extend(
            self.unapproved_keys(relay)
                .into_iter()
                .filter(|(k, _)| key_selected(k, sel)),
        );
        if named.is_empty()
            && let Some(k) = PeerKey::from_b64(sel)
            && !matches!(relay.approvals().standing(&k), Standing::Denied(_))
        {
            named.push((k, key_name(&k)));
        }
        let mut denied: Vec<PeerKey> = Vec::new();
        for (k, name) in &named {
            if denied.contains(k) {
                continue;
            }
            denied.extend(self.deny_key(relay, k, name)?);
        }
        Ok(denied)
    }

    // a sandbox approval stays while its session is attached; one left alone lapses
    fn renew_boxes(&self) {
        let Some(relay) = &self.relay else { return };
        let keys: Vec<PeerKey> = lock(&self.core.hub.guests).iter().map(|g| g.key).collect();
        if let Err(e) = relay.approvals().renew(&keys, box_until()) {
            self.core
                .ui(|s| s.alert(format!("sandbox approvals were not renewed: {e}")));
        }
    }

    fn drop_keys(&self, gone: &[TrustEntry]) {
        for e in gone {
            self.engine.drop_key(&e.key);
        }
    }
}

enum UpKind {
    Stream { hash: Hash32 },
    Delta { ops: Vec<DeltaOp> },
}

struct Upload {
    op: Op,
    adm: Option<Admission>,
    kind: UpKind,
    sink: commit::Sink,
    want: u64,
    got: u64,
    at: Instant,
    started: Instant,
    span: Duration,
}

impl Upload {
    // Ok(true) once the final chunk has landed
    fn write(&mut self, off: u64, data: &[u8], last: bool) -> Result<bool, WireErr> {
        if off != self.got {
            return Err(WireErr::Invalid);
        }
        let end = self
            .got
            .checked_add(data.len() as u64)
            .filter(|&e| e <= self.want)
            .ok_or(WireErr::TooLarge)?;
        if let Some(a) = &mut self.adm {
            a.reach(end)?;
        }
        self.sink.put(data).map_err(|e| wire(&e))?;
        self.got = end;
        self.at = Instant::now();
        if last {
            return if self.got == self.want {
                Ok(true)
            } else {
                Err(WireErr::Invalid)
            };
        }
        Ok(false)
    }

    // past the grace period bytes must keep up with the slowest accepted rate, so a trickle cannot stretch a large length into hours
    fn behind(&self, now: Instant) -> bool {
        let took = now.saturating_duration_since(self.started);
        if took >= self.span {
            return true;
        }
        let Some(late) = took.checked_sub(UPLOAD_GRACE) else {
            return false;
        };
        let owed = late.as_millis().saturating_mul(u128::from(UPLOAD_MIN_RATE)) / 1000;
        u128::from(self.got) < owed.min(u128::from(self.want))
    }
}

// a delta whose ops do not add up to its new size, or stage more literal bytes than that, is refused up front; copy ranges are checked at commit
fn delta_fits(op: &Op) -> Result<(), WireErr> {
    let (ver, body) = match op {
        Op::Commit { new, body, .. } => (new, body),
        Op::Rename {
            body: Some((v, b)), ..
        } => (v, b),
        _ => return Ok(()),
    };
    let Body::Delta { ops, data_len } = body else {
        return Ok(());
    };
    match crate::delta::check(ops, FILE_MAX, *data_len, ver.size) {
        Ok(n) if n == ver.size => Ok(()),
        _ => Err(WireErr::Invalid),
    }
}

// bytes a parked mutation keeps in memory or in a staged file until the committer takes it
fn carried(p: &commit::Payload) -> u64 {
    match p {
        commit::Payload::None => 0,
        commit::Payload::Bytes(b) => b.len() as u64,
        commit::Payload::File(s) => sys::stat_key(s.fd.as_fd()).map_or(0, |k| k.size),
        commit::Payload::Delta { ops, data_len, .. } => {
            data_len.saturating_add((ops.len() * std::mem::size_of::<DeltaOp>()) as u64)
        }
    }
}

struct SessionCtx {
    core: Arc<Core>,
    g: Arc<Guest>,
    inbox: Receiver<In>,
    jobs: Sender<commit::Job>,
    fetch: Sender<serve::FetchJob>,
    light: Sender<serve::FetchJob>,
    uploads: FxHashMap<ReqId, Upload>,
    // mutations not yet handed to the committer, in the order the guest sent them, with the bytes each carries
    order: VecDeque<(ReqId, u64)>,
    held: FxHashMap<ReqId, (Op, commit::Payload, Option<Admission>)>,
    // sum of the bytes in `order`
    queued: u64,
    live: bool,
    last_ping: Instant,
    last_reap: Instant,
}

impl SessionCtx {
    fn run(mut self, early: Option<Hello>) {
        let hub = self.core.lan.get().filter(|_| !self.g.relayed).cloned();
        if let Some(h) = &hub {
            h.joined(self.g.key, self.g.id, &self.g.link);
        }
        if self.handshake(early) {
            self.serve();
        }
        if let Some(h) = &hub {
            h.left(self.g.key, self.g.id);
        }
        self.uploads.clear();
        let id = self.g.id;
        let freed = self.core.git_claim.release(id);
        lock(&self.core.hub.guests).retain(|x| x.id != id);
        if freed {
            self.core.git_freed();
        }
        *lock(&self.core.last_guest) = Instant::now();
        self.g.link.close(CloseReason::Local);
        self.core.ui(|s| {
            s.peers.retain(|p| p.id != id);
            s.io.retain(|p| p.id != id);
        });
    }

    fn set_state(&self, st: ConnState) {
        let id = self.g.id;
        self.core.ui(|s| {
            if let Some(p) = s.peers.iter_mut().find(|p| p.id == id) {
                p.state = st;
            }
        });
    }

    fn handshake(&mut self, early: Option<Hello>) -> bool {
        let hello = match early {
            Some(h) => h,
            None => loop {
                match self.inbox.recv_timeout(HELLO_TIMEOUT) {
                    Ok(In::Msg(Msg::Hello(h))) => break h,
                    Ok(In::Msg(Msg::Pair(_))) => {}
                    Ok(In::Msg(Msg::Vouch { public, ceiling })) => self.vouched(&public.0, ceiling),
                    Ok(In::Msg(Msg::Bye(_)) | In::Closed(_)) | Err(_) => return false,
                    Ok(_) => {
                        self.g.link.close(CloseReason::Protocol("expected hello"));
                        return false;
                    }
                }
            },
        };
        if hello.proto != PROTO {
            let _ = self.g.link.send(Msg::Bye(Bye::ProtoMismatch));
            self.g.link.close(CloseReason::Local);
            return false;
        }
        let total = self.core.tree().len() as u64;
        self.set_state(ConnState::Syncing { done: 0, total });
        if self.core.attach(&self.g, hello.have).is_err() {
            return false;
        }
        self.set_state(ConnState::Syncing { done: total, total });
        self.ping();
        true
    }

    // the host loop decides; a host that takes no vouches never hears of it
    fn vouched(&self, public: &[u8], ceiling: Ceiling) {
        let tx = lock(&self.core.vouch).clone();
        let (Some(tx), Some(public)) = (tx, PublicKeys::from_bytes(public)) else {
            return;
        };
        let _ = tx.try_send(engine::Vouched {
            from: self.g.key,
            from_name: self.g.name.clone(),
            public,
            ceiling,
        });
    }

    fn ping(&mut self) {
        self.last_ping = Instant::now();
        self.core.kept.prune();
        let _ = self.g.link.send(Msg::Ping { t_ns: now_ns() });
    }

    fn mark_live(&mut self) {
        if !self.live {
            self.live = true;
            self.set_state(ConnState::Live);
        }
    }

    fn serve(&mut self) {
        let mut last_rx = Instant::now();
        loop {
            let mut wait = if self.uploads.is_empty() {
                PING_EVERY
            } else {
                UPLOAD_REAP
            };
            if self.core.rules_r().git_claim() {
                wait = wait.min(CLAIM_SWEEP);
            }
            match self.inbox.recv_timeout(wait) {
                Ok(In::Closed(_)) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    if last_rx.elapsed() >= PEER_SILENT {
                        self.g.link.close(CloseReason::Io(io::ErrorKind::TimedOut));
                        return;
                    }
                    self.reap();
                }
                Ok(In::Msg(m)) => {
                    last_rx = Instant::now();
                    if !self.on_msg(m) {
                        return;
                    }
                }
                Ok(In::Chunk {
                    id,
                    off,
                    last,
                    data,
                }) => {
                    last_rx = Instant::now();
                    self.on_chunk(id, off, last, &data);
                }
            }
            if self.last_ping.elapsed() >= PING_EVERY {
                self.ping();
            }
            if !self.uploads.is_empty() && self.last_reap.elapsed() >= UPLOAD_REAP {
                self.reap();
            }
            self.core.git_sweep();
        }
    }

    fn reap(&mut self) {
        let now = Instant::now();
        self.last_reap = now;
        let stale: Vec<ReqId> = self
            .uploads
            .iter()
            .filter(|(_, u)| now.saturating_duration_since(u.at) >= UPLOAD_IDLE || u.behind(now))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.uploads.remove(&id);
            self.fail(id, WireErr::Io);
        }
    }

    fn on_msg(&mut self, m: Msg) -> bool {
        match m {
            Msg::Req { id, op } => {
                self.mark_live();
                self.on_req(id, op);
            }
            Msg::Cancel { id } => {
                if self.uploads.remove(&id).is_some() {
                    self.fail(id, WireErr::Gone);
                } else {
                    self.g.cancel_fetch(id);
                }
            }
            Msg::Ack { .. } => {
                self.mark_live();
                self.core.catch_up(&self.g);
            }
            Msg::Pong { t_ns, .. } => {
                let rtt = (now_ns().saturating_sub(t_ns) / 1_000).min(u64::from(u32::MAX)) as u32;
                let id = self.g.id;
                self.core.ui(|s| {
                    if let Some(p) = s.peers.iter_mut().find(|p| p.id == id) {
                        p.rtt_us = rtt;
                    }
                });
            }
            Msg::Push(Push::Notice(n)) => match n.kind {
                NoticeKind::Refused
                | NoticeKind::Merged
                | NoticeKind::Promoted
                | NoticeKind::Discarded => {
                    let ctr = match n.kind {
                        NoticeKind::Refused => Some(&self.core.stats.refused),
                        NoticeKind::Merged => Some(&self.core.stats.merged),
                        _ => None,
                    };
                    if let Some(c) = ctr {
                        c.fetch_add(1, Ordering::Relaxed);
                        self.core.kick();
                    }
                    self.core.notice(n, false);
                }
                NoticeKind::GitRelease => self.release_git(),
                NoticeKind::Resynced
                | NoticeKind::IgnoreChanged
                | NoticeKind::GitClaimed
                | NoticeKind::GitMode
                | NoticeKind::GitHeld
                | NoticeKind::GitReleased => {}
            },
            Msg::Vouch { public, ceiling } => self.vouched(&public.0, ceiling),
            // only a lan host carries its guests' peer signalling
            Msg::Signal(s) => {
                let routed = match self.core.lan.get().filter(|_| !self.g.relayed) {
                    Some(hub) => hub.on_signal(self.g.key, self.g.id, s),
                    None => Err("peer signalling on a session that does not carry it"),
                };
                if let Err(why) = routed {
                    self.g.link.close(CloseReason::Protocol(why));
                    return false;
                }
            }
            Msg::Bye(_) | Msg::Ping { .. } | Msg::Rekey | Msg::Hello(_) | Msg::Pair(_) => {}
            Msg::Welcome(_) | Msg::Push(_) | Msg::Resp { .. } | Msg::Peer(_) => {
                self.g
                    .link
                    .close(CloseReason::Protocol("unexpected message from guest"));
                return false;
            }
        }
        true
    }

    fn on_req(&mut self, id: ReqId, mut op: Op) {
        if matches!(
            op,
            Op::Fetch { .. } | Op::FetchMany { .. } | Op::Resolve { .. } | Op::Hashes { .. }
        ) {
            return self.queue_fetch(id, op);
        }
        // no upload is begun, so chunks that follow for this id are dropped as unknown
        if self.g.read_only || self.core.read_only.load(Ordering::Acquire) {
            return self.g.reply(id, Err(WireErr::ReadOnly));
        }
        if let Err(e) = delta_fits(&op) {
            return self.g.reply(id, Err(e));
        }
        let adm = match self.admit_write(&op) {
            Ok(a) => a,
            Err(e) => return self.g.reply(id, Err(e)),
        };
        if let Err(e) = content::Content::ready_rules(&self.core, &op) {
            return self.g.reply(id, Err(e));
        }
        if let Err(holder) = self.git_gate(&op) {
            return self.refuse_git(id, &holder);
        }
        let plan = match &mut op {
            Op::Fetch { .. } | Op::FetchMany { .. } => None,
            Op::Commit {
                path, new, body, ..
            } => Some((path.clone(), *new, std::mem::replace(body, Body::Empty))),
            Op::Rename { to, body, .. } => body
                .as_mut()
                .map(|(v, b)| (to.clone(), *v, std::mem::replace(b, Body::Empty))),
            Op::Mk { .. }
            | Op::Remove { .. }
            | Op::SetAttr { .. }
            | Op::Resolve { .. }
            | Op::Hashes { .. } => None,
        };
        let Some((target, ver, body)) = plan else {
            return self.ready(id, op, commit::Payload::None, adm);
        };
        match body {
            Body::Empty => self.ready(id, op, commit::Payload::Bytes(Vec::new()), adm),
            Body::Inline(b) => {
                self.core
                    .stats
                    .rx
                    .fetch_add(b.0.len() as u64, Ordering::Relaxed);
                self.ready(id, op, commit::Payload::Bytes(b.0), adm);
            }
            Body::Stream { len } if len != ver.size => self.g.reply(id, Err(WireErr::Invalid)),
            Body::Stream { len: 0 } => self.ready(id, op, commit::Payload::Bytes(Vec::new()), adm),
            Body::Stream { len } => {
                self.begin_upload(id, op, adm, &target, len, UpKind::Stream { hash: ver.hash })
            }
            Body::Delta { ops, data_len: 0 } => self.ready(
                id,
                op,
                commit::Payload::Delta {
                    ops,
                    data_len: 0,
                    lits: None,
                },
                adm,
            ),
            Body::Delta { ops, data_len } => {
                self.begin_upload(id, op, adm, &target, data_len, UpKind::Delta { ops })
            }
        }
    }

    // runs before any upload begins, so a refused write stages nothing
    fn admit_write(&self, op: &Op) -> Result<Option<Admission>, WireErr> {
        let Some(admit) = &self.core.admit_write else {
            return Ok(None);
        };
        let (path, ask) = match op {
            Op::Commit {
                path, new, body, ..
            } => (path, self.ask(path, new.size, body, true)),
            Op::Rename {
                to,
                body: Some((v, b)),
                ..
            } => (to, self.ask(to, v.size, b, false)),
            Op::Mk { path, .. } => (
                path,
                Ask {
                    entry: self.indexed(path).is_none(),
                    ..Ask::default()
                },
            ),
            _ => return Ok(None),
        };
        if ask == Ask::default() {
            return Ok(None);
        }
        admit(path, ask).map(|g| Some(Admission::new(g, ask)))
    }

    // what a write leaving `path` at `size` asks for: size on create or grow, disk on grow or stage, an entry on `creates`
    fn ask(&self, path: &RelPath, size: u64, body: &Body, creates: bool) -> Ask {
        let old = self.indexed(path).map(|(s, _)| s);
        let grows = old.is_none_or(|o| size > o);
        let staged = match body {
            Body::Stream { len } => *len,
            Body::Delta { data_len, .. } => *data_len,
            Body::Empty | Body::Inline(_) => 0,
        };
        Ask {
            size: if grows { size } else { 0 },
            disk: if grows || staged > 0 {
                size.max(staged)
            } else {
                0
            },
            entry: creates && old.is_none(),
        }
    }

    // an op under .git needs this session to hold the claim, which a free claim gives to the first asker
    fn git_gate(&self, op: &Op) -> Result<(), Name> {
        let needs = {
            let rules = self.core.rules_r();
            rules.git_claim() && touches_git(&rules, op)
        };
        if !needs {
            return Ok(());
        }
        let took = self.core.git_claim.acquire(&self.g, Instant::now());
        if self.core.git_claim.take_lapsed() {
            self.core.git_freed();
        }
        if took? {
            self.core.publish_claim();
            self.core.kick();
            let n = Notice {
                kind: NoticeKind::GitHeld,
                path: RelPath::root(),
            };
            let _ = self.g.link.send(Msg::Push(Push::Notice(n)));
        }
        Ok(())
    }

    // a host without the claim ignores the request; a session that does not hold the claim is told who does, or that it is free
    fn release_git(&self) {
        if !self.core.rules_r().git_claim() {
            return;
        }
        if self.core.git_claim.release(self.g.id) {
            self.core.git_freed();
            return;
        }
        let n = match self.core.git_claim.holder(Instant::now()) {
            Some((_, name)) => Notice {
                kind: NoticeKind::GitClaimed,
                path: RelPath::new(name.as_str()).unwrap_or_else(|_| RelPath::root()),
            },
            None => Notice {
                kind: NoticeKind::GitReleased,
                path: RelPath::root(),
            },
        };
        let _ = self.g.link.send(Msg::Push(Push::Notice(n)));
    }

    fn refuse_git(&self, id: ReqId, holder: &Name) {
        self.g.reply(id, Err(WireErr::GitClaimed));
        let due = {
            let mut last = lock(&self.g.claim_note);
            let due = last.is_none_or(|t| t.elapsed() >= CLAIM_NOTE_EVERY);
            if due {
                *last = Some(Instant::now());
            }
            due
        };
        if due {
            let path = RelPath::new(holder.as_str()).unwrap_or_else(|_| RelPath::root());
            let kind = NoticeKind::GitClaimed;
            let _ = self
                .g
                .link
                .send(Msg::Push(Push::Notice(Notice { kind, path })));
        }
    }

    // the indexed size and whether the entry already has a hash, as a request for it would find them
    fn indexed(&self, path: &RelPath) -> Option<(u64, bool)> {
        self.core
            .tree()
            .get(path)
            .map(|e| (e.stat.size, e.meta.hash.is_some()))
    }

    // work that never streams a large file and never hashes one: it must not queue behind a long stream
    fn is_light(&self, op: &Op) -> bool {
        // a pending large file is hashed whole first, which is bulk work
        let cheap = |path: &RelPath| {
            self.core.tree().get(path).is_none_or(|e| {
                (e.meta.hash.is_some() && !e.is_unmaterialised())
                    || e.stat.size <= INLINE_MAX as u64
            })
        };
        match op {
            Op::Hashes { .. } | Op::FetchMany { .. } => true,
            Op::Resolve { path, .. } => cheap(path),
            Op::Fetch {
                path,
                range: Some(_),
                ..
            } => cheap(path),
            Op::Fetch {
                path, range: None, ..
            } => self
                .indexed(path)
                .is_some_and(|(size, _)| size <= INLINE_MAX as u64),
            _ => false,
        }
    }

    fn queue_fetch(&mut self, id: ReqId, op: Op) {
        if let Err(e) = self.g.begin_fetch(id) {
            return self.g.reply(id, Err(e));
        }
        let lane = if self.is_light(&op) {
            &self.light
        } else {
            &self.fetch
        };
        if lane
            .try_send(serve::FetchJob {
                guest: self.g.clone(),
                id,
                op,
            })
            .is_err()
        {
            self.g.end_fetch(id);
            self.g.reply(id, Err(WireErr::Busy));
        }
    }

    fn submit(&self, id: ReqId, op: Op, payload: commit::Payload, adm: Option<Admission>) {
        if self
            .jobs
            .send(commit::Job {
                guest: self.g.clone(),
                id,
                op,
                payload,
                adm,
            })
            .is_err()
        {
            self.g.reply(id, Err(WireErr::Io));
        }
    }

    // mutations run in the order the guest sent them, so one still uploading holds back the rest
    fn ready(&mut self, id: ReqId, op: Op, payload: commit::Payload, adm: Option<Admission>) {
        if self.order.is_empty() {
            return self.submit(id, op, payload, adm);
        }
        let bytes = carried(&payload);
        if !self.park_room(bytes) {
            return self.g.reply(id, Err(WireErr::Busy));
        }
        self.enqueue(id, bytes);
        self.held.insert(id, (op, payload, adm));
    }

    // the front of the queue carries no more than the largest file
    fn park_room(&self, bytes: u64) -> bool {
        let Some(&(_, front)) = self.order.front() else {
            return bytes <= FILE_MAX;
        };
        self.order.len() <= HELD_MAX
            && self
                .queued
                .saturating_sub(front)
                .checked_add(bytes)
                .is_some_and(|n| n <= HELD_BYTES)
    }

    fn enqueue(&mut self, id: ReqId, bytes: u64) {
        self.order.push_back((id, bytes));
        self.queued = self.queued.saturating_add(bytes);
    }

    fn dequeue(&mut self, i: usize) {
        if let Some((_, bytes)) = self.order.remove(i) {
            self.queued = self.queued.saturating_sub(bytes);
        }
    }

    fn uploaded(&mut self, id: ReqId, op: Op, payload: commit::Payload, adm: Option<Admission>) {
        self.held.insert(id, (op, payload, adm));
        self.release_held();
    }

    fn fail(&mut self, id: ReqId, e: WireErr) {
        self.g.reply(id, Err(e));
        if let Some(i) = self.order.iter().position(|&(x, _)| x == id) {
            self.dequeue(i);
        }
        self.release_held();
    }

    fn release_held(&mut self) {
        while let Some(&(id, _)) = self.order.front() {
            let Some((op, payload, adm)) = self.held.remove(&id) else {
                return;
            };
            self.dequeue(0);
            self.submit(id, op, payload, adm);
        }
    }

    fn begin_upload(
        &mut self,
        id: ReqId,
        op: Op,
        adm: Option<Admission>,
        target: &RelPath,
        len: u64,
        kind: UpKind,
    ) {
        if self.uploads.contains_key(&id) {
            return self.g.reply(id, Err(WireErr::Invalid));
        }
        if self.uploads.len() >= UPLOADS_MAX || !self.park_room(len) {
            return self.g.reply(id, Err(WireErr::Busy));
        }
        let staged = {
            let _mutation = content::Content::hold_mutation(&self.core);
            commit::writable(&self.core.rules_r(), target, false)
                .and_then(|()| commit::upload_dir(&self.core, target))
                .and_then(|dir| {
                    commit::Staged::create(&self.core, dir, 0o600).map_err(|e| wire(&e))
                })
        };
        match staged {
            Ok(staged) => {
                let hash = matches!(kind, UpKind::Stream { .. });
                let up = Upload {
                    op,
                    adm,
                    kind,
                    sink: commit::Sink::new(staged, hash, len),
                    want: len,
                    got: 0,
                    at: Instant::now(),
                    started: Instant::now(),
                    span: UPLOAD_GRACE.saturating_add(Duration::from_secs(len / UPLOAD_MIN_RATE)),
                };
                self.enqueue(id, len);
                self.uploads.insert(id, up);
            }
            Err(e) => self.g.reply(id, Err(e)),
        }
    }

    fn on_chunk(&mut self, id: ReqId, off: u64, last: bool, data: &[u8]) {
        let Some(u) = self.uploads.get_mut(&id) else {
            return;
        };
        match u.write(off, data, last) {
            Ok(false) => {}
            Ok(true) => {
                if let Some(u) = self.uploads.remove(&id) {
                    self.core.stats.rx.fetch_add(u.want, Ordering::Relaxed);
                    self.g.rx.fetch_add(u.want, Ordering::Relaxed);
                    self.finish_upload(id, u);
                }
            }
            Err(e) => {
                self.uploads.remove(&id);
                self.fail(id, e);
            }
        }
    }

    fn finish_upload(&mut self, id: ReqId, u: Upload) {
        let Upload {
            op,
            adm,
            kind,
            sink,
            want,
            ..
        } = u;
        let (staged, got) = match sink.finish() {
            Ok(x) => x,
            Err(e) => return self.fail(id, wire(&e)),
        };
        match kind {
            UpKind::Stream { hash } => {
                if got != Some(hash) {
                    return self.fail(id, WireErr::Invalid);
                }
                self.uploaded(id, op, commit::Payload::File(staged), adm);
            }
            UpKind::Delta { ops } => self.uploaded(
                id,
                op,
                commit::Payload::Delta {
                    ops,
                    data_len: want,
                    lits: Some(staged),
                },
                adm,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tree::Observed;
    use crate::proto::{Expect, Version};
    use crate::tui::feed::FEED_MAX;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn session() -> (Tmp, SessionCtx, Receiver<commit::Job>, Session) {
        session_with(|_| {})
    }

    fn session_with(prep: impl FnOnce(&Path)) -> (Tmp, SessionCtx, Receiver<commit::Job>, Session) {
        session_cfg(false, prep)
    }

    fn session_cfg(
        claim: bool,
        prep: impl FnOnce(&Path),
    ) -> (Tmp, SessionCtx, Receiver<commit::Job>, Session) {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!(
            "proj-order-{}-{:016x}",
            std::process::id(),
            u64::from_le_bytes(r)
        ));
        std::fs::create_dir_all(&p).unwrap();
        let root = std::fs::canonicalize(&p).unwrap();
        prep(&root);
        let mut rules = Rules::new(&[]);
        rules.set_git_claim(claim);
        let tree = scan::scan(&root, &mut rules).unwrap();
        let (ev, _) = bounded(64);
        let core = Core::new(
            root.clone(),
            Name::new("t").unwrap(),
            tree,
            Arc::new(RwLock::new(rules)),
            ev,
        )
        .unwrap();
        let (guest_end, host_end) = crate::net::conn::tests::test_pair();
        let g = Arc::new(Guest::new(
            1,
            host_end.link.clone(),
            Name::new("g").unwrap(),
        ));
        let (jobs, jrx) = crossbeam_channel::unbounded();
        let (fetch, _) = bounded(4);
        let (light, _) = bounded(4);
        let ctx = SessionCtx {
            core: Arc::new(core),
            g,
            inbox: host_end.inbox,
            jobs,
            fetch,
            light,
            uploads: FxHashMap::default(),
            order: VecDeque::new(),
            held: FxHashMap::default(),
            queued: 0,
            live: true,
            last_ping: Instant::now(),
            last_reap: Instant::now(),
        };
        (Tmp(root), ctx, jrx, guest_end)
    }

    fn streamed(path: &str, body: &[u8]) -> Op {
        Op::Commit {
            path: RelPath::new(path).unwrap(),
            base: Expect::Absent,
            new: Version {
                hash: *blake3::hash(body).as_bytes(),
                size: body.len() as u64,
            },
            perm: Some(0o644),
            body: Body::Stream {
                len: body.len() as u64,
            },
            sync: false,
            mtime_ns: None,
        }
    }

    fn ids(rx: &Receiver<commit::Job>) -> Vec<ReqId> {
        rx.try_iter().map(|j| j.id).collect()
    }

    fn fetch_of(path: &str, range: Option<(u64, u32)>) -> Op {
        Op::Fetch {
            path: RelPath::new(path).unwrap(),
            want: None,
            have: None,
            range,
        }
    }

    #[test]
    fn only_work_that_cannot_stream_or_hash_a_large_file_takes_the_light_lane() {
        let (_t, mut s, _jobs, _peer) = session_with(|root| {
            std::fs::write(root.join("small"), b"hi").unwrap();
            std::fs::write(root.join("big"), vec![1u8; INLINE_MAX + 1]).unwrap();
        });
        let resolve = |p: &str| Op::Resolve {
            path: RelPath::new(p).unwrap(),
            at: crate::proto::VerKey {
                index: 0,
                ver: 0,
                size: 0,
            },
            inline: false,
        };
        assert!(s.is_light(&Op::Hashes {
            index: 0,
            items: Vec::new()
        }));
        assert!(s.is_light(&Op::FetchMany { items: Vec::new() }));
        assert!(s.is_light(&fetch_of("small", None)));
        assert!(!s.is_light(&fetch_of("big", None)));
        assert!(s.is_light(&fetch_of("small", Some((0, 1)))));
        assert!(!s.is_light(&fetch_of("big", Some((0, 1)))));
        assert!(s.is_light(&resolve("small")));
        assert!(!s.is_light(&resolve("big")));
        assert!(!s.is_light(&fetch_of("missing", None)));

        let (ftx, frx) = bounded(8);
        let (ltx, lrx) = bounded(8);
        s.fetch = ftx;
        s.light = ltx;
        s.queue_fetch(1, fetch_of("small", None));
        s.queue_fetch(2, fetch_of("big", None));
        assert_eq!(lrx.try_iter().map(|j| j.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(frx.try_iter().map(|j| j.id).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_rename_waits_for_the_upload_it_follows() {
        let (_t, mut s, jobs, _peer) = session();
        let body = vec![7u8; 100_000];
        s.on_msg(Msg::Req {
            id: 1,
            op: streamed(".a.tmp", &body),
        });
        s.on_msg(Msg::Req {
            id: 2,
            op: Op::Rename {
                from: RelPath::new(".a.tmp").unwrap(),
                to: RelPath::new("a").unwrap(),
                from_expect: Expect::Any,
                to_expect: Expect::Absent,
                body: None,
            },
        });
        assert!(
            ids(&jobs).is_empty(),
            "nothing may run before the upload lands"
        );
        s.on_chunk(1, 0, true, &body);
        assert_eq!(ids(&jobs), vec![1, 2]);
    }

    #[test]
    fn an_upload_into_a_directory_made_just_ahead_of_it_lands() {
        let (t, mut s, jobs, _peer) = session();
        let body = vec![5u8; 100_000];
        s.on_msg(Msg::Req {
            id: 1,
            op: Op::Mk {
                path: RelPath::new("d").unwrap(),
                what: crate::proto::Mk::Dir { perm: 0o755 },
            },
        });
        // the committer has not made d yet when the upload into it begins
        s.on_msg(Msg::Req {
            id: 2,
            op: streamed("d/f", &body),
        });
        s.on_chunk(2, 0, true, &body);
        for j in jobs.try_iter().collect::<Vec<_>>() {
            let r = commit::exec(&s.core, j.op, j.payload, None);
            assert!(matches!(r, Ok(Reply::Done { .. })), "job {}: {r:?}", j.id);
        }
        assert_eq!(std::fs::read(t.0.join("d/f")).unwrap(), body);
        let left: Vec<_> = std::fs::read_dir(&t.0)
            .unwrap()
            .chain(std::fs::read_dir(t.0.join("d")).unwrap())
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().starts_with(TMP_PREFIX))
            .collect();
        assert!(left.is_empty(), "temps left behind: {left:?}");
    }

    #[test]
    fn the_sweep_at_the_start_leaves_what_this_run_writes_and_what_was_touched_since() {
        let (t, s, _jobs, _peer) = session();
        let put = |name: &str| {
            let p = t.0.join(name);
            std::fs::write(&p, b"x").unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))
                .unwrap();
            p
        };
        let own = put(&s.core.tmp_name());
        let torn = put(&format!("{TMP_PREFIX}00torn"));
        let file = put("file");
        let hour = Duration::from_secs(3600);
        sweep_temps(&s.core, SystemTime::now() - hour);
        assert!(own.exists() && torn.exists() && file.exists());
        sweep_temps(&s.core, SystemTime::now() + hour);
        assert!(own.exists() && file.exists());
        assert!(!torn.exists(), "a crashed run's is gone");
    }

    #[test]
    fn a_failed_upload_releases_what_waited_behind_it() {
        let (_t, mut s, jobs, _peer) = session();
        let body = vec![1u8; 100_000];
        s.on_msg(Msg::Req {
            id: 3,
            op: streamed(".b.tmp", &body),
        });
        s.on_msg(Msg::Req {
            id: 4,
            op: Op::Remove {
                path: RelPath::new("x").unwrap(),
                expect: Expect::Any,
            },
        });
        s.on_msg(Msg::Cancel { id: 3 });
        assert_eq!(ids(&jobs), vec![4]);
        s.on_msg(Msg::Req {
            id: 5,
            op: Op::Remove {
                path: RelPath::new("y").unwrap(),
                expect: Expect::Any,
            },
        });
        assert_eq!(ids(&jobs), vec![5]);
    }

    fn inline(path: &str, base: Expect, body: &[u8]) -> Op {
        Op::Commit {
            path: RelPath::new(path).unwrap(),
            base,
            new: Version {
                hash: *blake3::hash(body).as_bytes(),
                size: body.len() as u64,
            },
            perm: Some(0o644),
            body: Body::Inline(crate::proto::Bytes(body.to_vec())),
            sync: false,
            mtime_ns: None,
        }
    }

    fn mv(from: &str, to: &str) -> Op {
        Op::Rename {
            from: RelPath::new(from).unwrap(),
            to: RelPath::new(to).unwrap(),
            from_expect: Expect::Any,
            to_expect: Expect::Absent,
            body: None,
        }
    }

    fn remove_op(path: &str) -> Op {
        Op::Remove {
            path: RelPath::new(path).unwrap(),
            expect: Expect::Any,
        }
    }

    // admitted writes draw on a budget and never give it back, as landed bytes stay counted
    fn budget(s: &mut SessionCtx, bytes: u64) -> Arc<AtomicU64> {
        let left = Arc::new(AtomicU64::new(bytes));
        let l = left.clone();
        Arc::get_mut(&mut s.core).unwrap().admit_write = Some(Arc::new(
            move |_: &RelPath, ask: Ask| -> Result<Box<dyn engine::Grant>, WireErr> {
                l.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    n.checked_sub(ask.size)
                })
                .map(|_| Box::new(()) as Box<dyn engine::Grant>)
                .map_err(|_| WireErr::TooLarge)
            },
        ));
        left
    }

    fn replies(peer: &Session) -> Vec<(ReqId, Result<Reply, WireErr>)> {
        drain(peer)
            .into_iter()
            .filter_map(|m| match m {
                Msg::Resp { id, res } => Some((id, res)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn renames_pipelined_with_same_size_commits_behind_an_upload_cannot_pass_the_quota() {
        let x = vec![3u8; 1_000];
        let slow = vec![4u8; 100_000];
        let (t, mut s, jobs, _peer) = session_with(|root| {
            std::fs::write(root.join("x"), vec![3u8; 1_000]).unwrap();
            std::fs::write(root.join("slow"), vec![9u8; 100_000]).unwrap();
        });
        // room for one more copy of x
        let left = budget(&mut s, 1_500);
        let mut up = streamed("slow", &slow);
        if let Op::Commit { base, .. } = &mut up {
            *base = Expect::Any;
        }
        s.on_msg(Msg::Req { id: 1, op: up });
        for i in 0..3u32 {
            let to = format!("y{i}");
            s.on_msg(Msg::Req {
                id: 2 + 2 * i,
                op: mv("x", &to),
            });
            s.on_msg(Msg::Req {
                id: 3 + 2 * i,
                op: inline("x", Expect::Any, &x),
            });
        }
        assert_eq!(s.held.len(), 6);
        assert_eq!(
            left.load(Ordering::Acquire),
            1_500,
            "x never grows as the index stood on arrival"
        );
        s.on_chunk(1, 0, true, &slow);
        let mut got = Vec::new();
        for mut j in jobs.try_iter().collect::<Vec<_>>() {
            let r = commit::exec_admitted(&s.core, j.op, j.payload, None, &mut j.adm);
            got.push((j.id, r));
        }
        let ok = |r: &Result<Reply, WireErr>| matches!(r, Ok(Reply::Done { .. }));
        assert_eq!(got.len(), 7, "{got:?}");
        assert!(
            ok(&got[0].1) && ok(&got[1].1) && ok(&got[2].1) && ok(&got[3].1),
            "{got:?}"
        );
        assert_eq!(got[4], (5, Err(WireErr::TooLarge)));
        assert!(got[5].1.is_err(), "{got:?}");
        assert_eq!(got[6], (7, Err(WireErr::TooLarge)));
        assert_eq!(left.load(Ordering::Acquire), 500);
        assert_eq!(std::fs::read(t.0.join("y0")).unwrap(), x);
        assert_eq!(std::fs::read(t.0.join("y1")).unwrap(), x);
        assert!(!t.0.join("x").exists() && !t.0.join("y2").exists());
    }

    #[test]
    fn mutations_parked_behind_an_upload_are_capped_by_count_and_bytes() {
        let (_t, mut s, jobs, peer) = session();
        let body = vec![1u8; 100_000];
        s.on_msg(Msg::Req {
            id: 1,
            op: streamed(".up.tmp", &body),
        });
        for id in 2..2 + HELD_MAX as ReqId {
            s.on_msg(Msg::Req {
                id,
                op: remove_op(&format!("r{id}")),
            });
        }
        let over = 2 + HELD_MAX as ReqId;
        s.on_msg(Msg::Req {
            id: over,
            op: remove_op("one-too-many"),
        });
        assert_eq!(s.held.len(), HELD_MAX);
        let r = replies(&peer);
        assert_eq!(r, vec![(over, Err(WireErr::Busy))]);

        s.on_msg(Msg::Cancel { id: 1 });
        assert_eq!(ids(&jobs).len(), HELD_MAX);
        assert!(s.order.is_empty() && s.queued == 0);
        let _ = replies(&peer);

        // the front may be any size, what waits behind it may not pass the byte cap
        let big = HELD_BYTES + 1;
        let stream = |path: &str, len: u64| Op::Commit {
            path: RelPath::new(path).unwrap(),
            base: Expect::Absent,
            new: Version {
                hash: [0; 32],
                size: len,
            },
            perm: Some(0o644),
            body: Body::Stream { len },
            sync: false,
            mtime_ns: None,
        };
        s.on_msg(Msg::Req {
            id: 10,
            op: stream("front", big),
        });
        for id in 11..15 {
            s.on_msg(Msg::Req {
                id,
                op: stream(&format!("b{id}"), HELD_BYTES / 4),
            });
        }
        assert_eq!(s.queued - big, HELD_BYTES);
        s.on_msg(Msg::Req {
            id: 15,
            op: inline("i-over", Expect::Absent, b"z"),
        });
        s.on_msg(Msg::Req {
            id: 16,
            op: stream("s-over", 1),
        });
        assert_eq!(s.uploads.len(), 5);
        assert_eq!(s.queued - big, HELD_BYTES);
        let r = replies(&peer);
        assert_eq!(r, vec![(15, Err(WireErr::Busy)), (16, Err(WireErr::Busy))]);
    }

    #[test]
    fn an_upload_that_keeps_dribbling_is_reaped_at_its_deadline() {
        let (_t, mut s, jobs, peer) = session();
        let body = vec![2u8; 100_000];
        s.on_msg(Msg::Req {
            id: 1,
            op: streamed(".slow.tmp", &body),
        });
        s.on_msg(Msg::Req {
            id: 2,
            op: remove_op("after"),
        });
        s.on_chunk(1, 0, false, &body[..10]);
        s.reap();
        assert_eq!(s.uploads.len(), 1, "a fresh upload is kept");
        let u = s.uploads.get_mut(&1).unwrap();
        assert!(u.span >= UPLOAD_GRACE);
        u.span = Duration::ZERO;
        s.on_chunk(1, 10, false, &body[10..20]);
        s.reap();
        assert!(s.uploads.is_empty());
        assert_eq!(replies(&peer), vec![(1, Err(WireErr::Io))]);
        assert_eq!(ids(&jobs), vec![2]);
    }

    fn declared(path: &str, len: u64) -> Op {
        Op::Commit {
            path: RelPath::new(path).unwrap(),
            base: Expect::Absent,
            new: Version {
                hash: [0; 32],
                size: len,
            },
            perm: Some(0o644),
            body: Body::Stream { len },
            sync: false,
            mtime_ns: None,
        }
    }

    // pretends the upload began `ago` before now
    fn began(s: &mut SessionCtx, id: ReqId, ago: Duration) {
        s.uploads.get_mut(&id).unwrap().started = Instant::now().checked_sub(ago).unwrap();
    }

    #[test]
    fn a_large_declared_upload_that_falls_behind_the_minimum_rate_after_grace_is_reaped() {
        let (_t, mut s, jobs, peer) = session();
        s.on_msg(Msg::Req {
            id: 1,
            op: declared(".huge.tmp", 10 << 30),
        });
        s.on_chunk(1, 0, false, &[1u8; 16]);
        began(&mut s, 1, UPLOAD_GRACE - Duration::from_secs(1));
        s.reap();
        assert_eq!(
            s.uploads.len(),
            1,
            "nothing is asked of an upload inside the grace period"
        );

        // ten seconds past the grace period it owes ten seconds at the minimum rate, however recent its last chunk
        began(&mut s, 1, UPLOAD_GRACE + Duration::from_secs(10));
        s.on_chunk(1, 16, false, &[1u8; 16]);
        s.reap();
        assert!(s.uploads.is_empty());
        assert_eq!(replies(&peer), vec![(1, Err(WireErr::Io))]);
        assert!(ids(&jobs).is_empty());
    }

    #[test]
    fn an_upload_keeping_up_with_the_minimum_rate_outlives_the_grace_period() {
        let (_t, mut s, _jobs, peer) = session();
        s.on_msg(Msg::Req {
            id: 1,
            op: declared(".huge.tmp", 10 << 30),
        });
        let owed = (10 * UPLOAD_MIN_RATE) as usize;
        s.on_chunk(1, 0, false, &vec![1u8; owed + 4096]);
        began(&mut s, 1, UPLOAD_GRACE + Duration::from_secs(10));
        s.reap();
        assert_eq!(s.uploads.len(), 1, "it is ahead of the minimum rate");
        began(&mut s, 1, UPLOAD_GRACE + Duration::from_secs(12));
        s.reap();
        assert!(
            s.uploads.is_empty(),
            "two seconds later the same bytes are behind"
        );
        assert_eq!(replies(&peer), vec![(1, Err(WireErr::Io))]);
    }

    type Asked = Arc<Mutex<Vec<(String, Ask)>>>;

    // the grant records every size it is told is about to be on disk
    struct Reached(Arc<Mutex<Vec<u64>>>);

    impl engine::Grant for Reached {
        fn reach(&mut self, bytes: u64) -> Result<(), WireErr> {
            lock(&self.0).push(bytes);
            Ok(())
        }
    }

    // admits everything, recording what each write asked for and what its grant was told
    fn asks(s: &mut SessionCtx) -> (Asked, Arc<Mutex<Vec<u64>>>) {
        let seen: Asked = Arc::default();
        let reached: Arc<Mutex<Vec<u64>>> = Arc::default();
        let (log, r) = (seen.clone(), reached.clone());
        Arc::get_mut(&mut s.core).unwrap().admit_write = Some(Arc::new(
            move |p: &RelPath, ask: Ask| -> Result<Box<dyn engine::Grant>, WireErr> {
                lock(&log).push((p.as_str().to_owned(), ask));
                Ok(Box::new(Reached(r.clone())))
            },
        ));
        (seen, reached)
    }

    fn delta_to(path: &str, ops: Vec<DeltaOp>, data_len: u64, size: u64) -> Op {
        Op::Commit {
            path: RelPath::new(path).unwrap(),
            base: Expect::Any,
            new: Version {
                hash: [0; 32],
                size,
            },
            perm: None,
            body: Body::Delta { ops, data_len },
            sync: false,
            mtime_ns: None,
        }
    }

    #[test]
    fn a_delta_carrying_more_literal_bytes_than_its_new_size_is_refused_before_anything_is_staged()
    {
        let (_t, mut s, jobs, peer) =
            session_with(|root| std::fs::write(root.join("one"), b"a").unwrap());
        let (asked, _) = asks(&mut s);
        s.on_msg(Msg::Req {
            id: 1,
            op: delta_to("one", vec![DeltaOp::Data { len: 1 }], 1 << 36, 1),
        });
        let many = vec![DeltaOp::Data { len: u32::MAX }; 16];
        s.on_msg(Msg::Req {
            id: 2,
            op: delta_to("one", many, 16 * u64::from(u32::MAX), 1),
        });
        assert!(s.uploads.is_empty() && s.order.is_empty() && s.queued == 0);
        assert_eq!(
            replies(&peer),
            vec![(1, Err(WireErr::Invalid)), (2, Err(WireErr::Invalid))]
        );
        assert!(lock(&asked).is_empty(), "a refused delta is never admitted");

        // literal bytes inside the new size still stream
        let ops = vec![DeltaOp::Copy { off: 0, len: 1 }, DeltaOp::Data { len: 2 }];
        s.on_msg(Msg::Req {
            id: 3,
            op: delta_to("one", ops, 2, 3),
        });
        assert_eq!(s.uploads.len(), 1);
        assert!(replies(&peer).is_empty() && ids(&jobs).is_empty());
    }

    #[test]
    fn a_staged_upload_is_admitted_and_reaches_its_bytes_even_when_it_does_not_grow_its_target() {
        let body = vec![6u8; 100_000];
        let (_t, mut s, jobs, _peer) =
            session_with(|root| std::fs::write(root.join("same"), vec![1u8; 100_000]).unwrap());
        let (asked, reached) = asks(&mut s);
        let mut op = streamed("same", &body);
        if let Op::Commit { base, .. } = &mut op {
            *base = Expect::Any;
        }
        s.on_msg(Msg::Req { id: 1, op });
        s.on_chunk(1, 0, false, &body[..40_000]);
        s.on_chunk(1, 40_000, true, &body[40_000..]);
        let staged = Ask {
            size: 0,
            disk: 100_000,
            entry: false,
        };
        assert_eq!(*lock(&asked), vec![("same".to_owned(), staged)]);
        assert_eq!(*lock(&reached), vec![40_000, 100_000]);
        let job = jobs.try_recv().unwrap();
        assert!(
            job.adm.is_some(),
            "the admission rides with the write to the committer"
        );

        // an inline write of the same size stages nothing and is not asked about
        s.on_msg(Msg::Req {
            id: 2,
            op: inline("same", Expect::Any, &body[..10]),
        });
        assert_eq!(lock(&asked).len(), 1);
    }

    #[test]
    fn every_new_entry_is_asked_for_and_an_existing_one_is_not() {
        let (_t, mut s, jobs, _peer) =
            session_with(|root| std::fs::create_dir(root.join("d")).unwrap());
        let (asked, _) = asks(&mut s);
        let mk = |path: &str, what: crate::proto::Mk| Op::Mk {
            path: RelPath::new(path).unwrap(),
            what,
        };
        s.on_msg(Msg::Req {
            id: 1,
            op: mk("d", crate::proto::Mk::Dir { perm: 0o755 }),
        });
        s.on_msg(Msg::Req {
            id: 2,
            op: mk("e", crate::proto::Mk::Dir { perm: 0o755 }),
        });
        let target = crate::proto::LinkTarget::new("e").unwrap();
        s.on_msg(Msg::Req {
            id: 3,
            op: mk("l", crate::proto::Mk::Symlink { target }),
        });
        s.on_msg(Msg::Req {
            id: 4,
            op: inline("empty", Expect::Absent, b""),
        });
        let entry = Ask {
            entry: true,
            ..Ask::default()
        };
        assert_eq!(
            *lock(&asked),
            vec![
                ("e".to_owned(), entry),
                ("l".to_owned(), entry),
                ("empty".to_owned(), entry)
            ]
        );
        for mut j in jobs.try_iter().collect::<Vec<_>>() {
            let r = commit::exec_admitted(&s.core, j.op, j.payload, None, &mut j.adm);
            assert!(matches!(r, Ok(Reply::Done { .. })), "job {}: {r:?}", j.id);
        }
        assert_eq!(
            lock(&asked).len(),
            3,
            "an admission taken on arrival is enough for the committer"
        );

        // made by the committer without one taken on arrival, the entry is still asked for
        let r = commit::exec_admitted(
            &s.core,
            mk("f", crate::proto::Mk::Dir { perm: 0o755 }),
            commit::Payload::None,
            None,
            &mut None,
        );
        assert!(matches!(r, Ok(Reply::Done { .. })), "{r:?}");
        assert_eq!(lock(&asked).last(), Some(&("f".to_owned(), entry)));
    }

    #[test]
    fn an_admission_for_a_non_growing_upload_does_not_cover_a_create_found_at_commit() {
        let body = vec![6u8; 100_000];
        let (t, mut s, jobs, _peer) =
            session_with(|root| std::fs::write(root.join("gone"), vec![1u8; 100_000]).unwrap());
        let (asked, _) = asks(&mut s);
        let mut op = streamed("gone", &body);
        if let Op::Commit { base, .. } = &mut op {
            *base = Expect::Any;
        }
        s.on_msg(Msg::Req { id: 1, op });
        s.on_chunk(1, 0, true, &body);
        std::fs::remove_file(t.0.join("gone")).unwrap();
        let mut j = jobs.try_recv().unwrap();
        let r = commit::exec_admitted(&s.core, j.op, j.payload, None, &mut j.adm);
        assert!(matches!(r, Ok(Reply::Done { .. })), "{r:?}");
        let grown = Ask {
            size: 100_000,
            disk: 100_000,
            entry: true,
        };
        assert_eq!(lock(&asked).last(), Some(&("gone".to_owned(), grown)));
        assert_eq!(j.adm.map(|a| a.ask), Some(grown));
    }

    #[test]
    fn the_front_upload_is_bounded_by_the_largest_file() {
        let (_t, mut s, _jobs, peer) = session();
        s.on_msg(Msg::Req {
            id: 1,
            op: declared(".over.tmp", FILE_MAX + 1),
        });
        assert!(s.uploads.is_empty() && s.order.is_empty());
        assert_eq!(replies(&peer), vec![(1, Err(WireErr::Busy))]);
        s.on_msg(Msg::Req {
            id: 2,
            op: declared(".max.tmp", FILE_MAX),
        });
        assert_eq!(s.uploads.len(), 1);
    }

    #[test]
    fn a_guest_dir_move_tells_that_guest_what_the_host_changed_inside() {
        let (t, s, _jobs, peer) = session_with(|root| {
            std::fs::create_dir_all(root.join("d1")).unwrap();
            std::fs::write(root.join("d1/a.txt"), "a\n").unwrap();
            std::fs::write(root.join("d1/b.txt"), "b\n").unwrap();
        });
        {
            let mut f = lock(&s.g.feed);
            f.live = true;
            f.sent = s.core.tree().seq();
        }
        lock(&s.core.hub.guests).push(s.g.clone());
        // a host write the watcher has not reported yet
        std::fs::remove_file(t.0.join("d1/b.txt")).unwrap();
        std::fs::write(t.0.join("d1/c.txt"), "c\n").unwrap();
        let op = Op::Rename {
            from: RelPath::new("d1").unwrap(),
            to: RelPath::new("m2").unwrap(),
            from_expect: Expect::Dir,
            to_expect: Expect::Absent,
            body: None,
        };
        let asker = commit::Asker::new(&s.g, 9);
        assert!(commit::exec(&s.core, op, commit::Payload::None, Some(&asker)).is_ok());
        let mut seen = Vec::new();
        let mut replied = false;
        while let Ok(i) = peer.inbox.recv_timeout(Duration::from_secs(2)) {
            match i {
                In::Msg(Msg::Resp { id: 9, res }) => {
                    assert!(matches!(res, Ok(Reply::Done { .. })), "{res:?}");
                    replied = true;
                }
                // the guest moves its copy on the reply, so nothing under the new path may come first
                In::Msg(Msg::Push(Push::Changes { changes, .. })) => {
                    assert!(replied, "pushed before the reply: {changes:?}");
                    seen.extend(changes);
                }
                _ => {}
            }
            if seen.len() >= 2 {
                break;
            }
        }
        let b = RelPath::new("m2/b.txt").unwrap();
        let c = RelPath::new("m2/c.txt").unwrap();
        assert!(
            seen.iter()
                .any(|x| matches!(x, Change::Remove { path } if *path == b)),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|x| matches!(x, Change::Upsert { path, .. } if *path == c)),
            "{seen:?}"
        );
        assert!(
            !seen.iter().any(|x| matches!(x, Change::Rename { .. })),
            "the origin already made the move itself: {seen:?}"
        );
    }

    fn scratch() -> Tmp {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!(
            "proj-verify-{}-{:016x}",
            std::process::id(),
            u64::from_le_bytes(r)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn body(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    fn verified(path: &Path, hook: Option<MidHook>) -> Option<Hash32> {
        let f = File::open(path).unwrap();
        let k1 = sys::stat_key(f.as_fd()).unwrap();
        MID_HASH.with(|m| *m.borrow_mut() = hook);
        let r = hash_verified(f.as_fd(), &k1).unwrap();
        MID_HASH.with(|m| *m.borrow_mut() = None);
        r
    }

    #[test]
    fn hash_verified_is_the_blake3_of_the_whole_file() {
        let t = scratch();
        for n in [
            0,
            1,
            4096,
            PAR_VERIFY_MIN as usize - 1,
            PAR_VERIFY_MIN as usize,
            VERIFY_BLOCK - 1,
            VERIFY_BLOCK,
            VERIFY_BLOCK + 1,
            2 * VERIFY_BLOCK + 5,
        ] {
            let p = t.0.join(format!("f{n}"));
            let data = body(n);
            std::fs::write(&p, &data).unwrap();
            assert_eq!(
                verified(&p, None),
                Some(*blake3::hash(&data).as_bytes()),
                "{n}"
            );
        }
    }

    #[test]
    fn the_parallel_and_the_paced_hash_agree() {
        let t = scratch();
        let p = t.0.join("f");
        let data = body(2 * VERIFY_BLOCK + 12_345);
        std::fs::write(&p, &data).unwrap();
        let f = File::open(&p).unwrap();
        let k1 = sys::stat_key(f.as_fd()).unwrap();
        let want = Some(*blake3::hash(&data).as_bytes());
        assert_eq!(hash_verified(f.as_fd(), &k1).unwrap(), want);
        assert_eq!(
            hash_verified_paced(f.as_fd(), &k1, &mut || true).unwrap(),
            want
        );
    }

    #[test]
    fn hash_verified_refuses_a_file_that_changed_while_it_was_read() {
        use std::io::Write;
        let t = scratch();
        let p = t.0.join("f");
        let fresh = || std::fs::write(&p, body(3 << 20)).unwrap();
        let hook = |f: Box<dyn FnOnce()>| -> Option<MidHook> { Some(f) };

        fresh();
        assert!(verified(&p, None).is_some());

        fresh();
        let q = p.clone();
        let grow = hook(Box::new(move || {
            let mut f = std::fs::OpenOptions::new().append(true).open(&q).unwrap();
            f.write_all(b"tail").unwrap();
        }));
        assert_eq!(verified(&p, grow), None);

        fresh();
        let q = p.clone();
        let shrink = hook(Box::new(move || {
            let f = std::fs::OpenOptions::new().write(true).open(&q).unwrap();
            f.set_len(100).unwrap();
        }));
        assert_eq!(verified(&p, shrink), None);

        // same size, new mtime
        fresh();
        let q = p.clone();
        let touch = hook(Box::new(move || {
            let f = std::fs::OpenOptions::new().write(true).open(&q).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
        }));
        assert_eq!(verified(&p, touch), None);

        // only the mode changes
        fresh();
        let q = p.clone();
        let chmod = hook(Box::new(move || {
            crate::sys::chmod(&q, 0o600).unwrap();
        }));
        assert_eq!(verified(&p, chmod), None);

        // only ctime changes: a new hard link
        fresh();
        let (q, other) = (p.clone(), t.0.join("link"));
        let link = hook(Box::new(move || {
            thread::sleep(Duration::from_millis(30));
            std::fs::hard_link(&q, &other).unwrap();
        }));
        assert_eq!(verified(&p, link), None);

        fresh();
        assert_eq!(
            verified(&p, None),
            Some(*blake3::hash(&body(3 << 20)).as_bytes())
        );
    }

    #[test]
    fn hash_verified_paced_stops_when_the_pacer_says_so() {
        let t = scratch();
        let p = t.0.join("f");
        std::fs::write(&p, body(VERIFY_BLOCK + 1)).unwrap();
        let f = File::open(&p).unwrap();
        let k1 = sys::stat_key(f.as_fd()).unwrap();
        assert_eq!(
            hash_verified_paced(f.as_fd(), &k1, &mut || false).unwrap(),
            None
        );
        let mut calls = 0;
        let h = hash_verified_paced(f.as_fd(), &k1, &mut || {
            calls += 1;
            true
        })
        .unwrap();
        assert_eq!(h, Some(*blake3::hash(&body(VERIFY_BLOCK + 1)).as_bytes()));
        assert!(calls >= 2, "the pacer is asked before every read");
    }

    #[test]
    fn pushed_hashes_are_split_to_fit_a_frame() {
        let item = |p: &str, v: Seq| (RelPath::new(p).unwrap(), v, [v as u8; 32]);
        let small: Vec<_> = (0..2 * BATCH_MAX as u64 + 5)
            .map(|i| item(&format!("d/f{i}"), i))
            .collect();
        let parts = hash_parts(small.clone());
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.len() <= BATCH_MAX));
        assert_eq!(parts.concat(), small);

        let long = vec!["x".repeat(250); 16].join("/");
        assert!(long.len() > 4_000);
        let heavy: Vec<_> = (0..2_000u64).map(|i| item(&long, i)).collect();
        let parts = hash_parts(heavy.clone());
        assert!(parts.len() > 1);
        for p in &parts {
            let bytes: usize = p.iter().map(|i| 48 + i.0.as_str().len()).sum();
            assert!(bytes <= PUSH_BYTES);
        }
        assert_eq!(parts.concat(), heavy);
        assert!(hash_parts(Vec::new()).is_empty());
    }

    fn make_pending(core: &Core, p: &str) -> (Seq, StatKey) {
        let mut t = core.tree();
        let path = RelPath::new(p).unwrap();
        let (mut meta, stat, domain) = {
            let e = t.get(&path).unwrap();
            (e.meta.clone(), e.stat, e.domain)
        };
        meta.hash = None;
        t.observe(&path, Observed::Present { meta, stat, domain });
        (t.get(&path).unwrap().seq, stat)
    }

    // fills every pending hash from the file's own bytes, the way the background hasher does
    fn learn_pending(core: &Core) {
        let mut jobs = Vec::new();
        let mut cursor = 0;
        loop {
            cursor = core
                .tree()
                .pending_from(cursor, usize::MAX, &|_, _| true, &mut jobs);
            if cursor == 0 {
                break;
            }
        }
        for j in jobs {
            let data = std::fs::read(core.root_path.join(j.path.as_str())).unwrap();
            core.learn_hash(&j.path, j.ver, &j.stat, *blake3::hash(&data).as_bytes());
        }
        assert_eq!(core.tree().pending(), 0);
    }

    fn drain(peer: &Session) -> Vec<Msg> {
        let mut out = Vec::new();
        while let Ok(i) = peer.inbox.recv_timeout(Duration::from_millis(400)) {
            if let In::Msg(m) = i {
                out.push(m);
            }
        }
        out
    }

    fn done_count(msgs: &[Msg]) -> usize {
        msgs.iter()
            .filter(|m| matches!(m, Msg::Push(Push::HashesDone { .. })))
            .count()
    }

    #[test]
    fn learn_hash_records_only_the_exact_version_and_pushes_it_to_live_guests() {
        let (_t, s, _jobs, peer) = session_with(|root| {
            std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        });
        lock(&s.g.feed).live = true;
        lock(&s.core.hub.guests).push(s.g.clone());
        let (ver, stat) = make_pending(&s.core, "a.txt");
        let a = RelPath::new("a.txt").unwrap();
        let seq = s.core.tree().seq();
        s.core.dirty.store(false, Ordering::Release);

        let other = StatKey {
            size: stat.size + 1,
            ..stat
        };
        s.core.learn_hash(&a, ver, &other, [1; 32]);
        s.core.learn_hash(&a, ver + 1, &stat, [1; 32]);
        assert!(s.core.tree().get(&a).unwrap().is_pending());
        assert!(!s.core.dirty.load(Ordering::Acquire));
        assert!(s.core.hashing.take(true).is_none());

        s.core.learn_hash(&a, ver, &stat, [2; 32]);
        assert_eq!(s.core.tree().get(&a).unwrap().meta.hash, Some([2; 32]));
        assert_eq!(s.core.tree().seq(), seq);
        assert!(s.core.dirty.load(Ordering::Acquire));

        s.core.flush_hashes(true);
        let index = s.core.tree().index_id();
        let msgs = drain(&peer);
        let pushed: Vec<_> = msgs
            .iter()
            .filter_map(|m| match m {
                Msg::Push(Push::Hashes { index: i, items }) => Some((*i, items.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(pushed, vec![(index, vec![(a, ver, [2; 32])])]);
    }

    #[test]
    fn a_guest_that_is_not_live_gets_no_pushed_hashes() {
        let (_t, s, _jobs, peer) = session_with(|root| {
            std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        });
        lock(&s.core.hub.guests).push(s.g.clone());
        let (ver, stat) = make_pending(&s.core, "a.txt");
        s.core
            .learn_hash(&RelPath::new("a.txt").unwrap(), ver, &stat, [2; 32]);
        s.core.hashes_done();
        assert!(drain(&peer).is_empty());
    }

    #[test]
    fn attaching_reports_done_only_while_nothing_is_pending() {
        let (_t, s, _jobs, peer) = session_with(|root| {
            std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        });
        assert_eq!(s.core.tree().pending(), 1);
        learn_pending(&s.core);
        assert!(s.core.attach(&s.g, None).is_ok());
        let msgs = drain(&peer);
        assert_eq!(done_count(&msgs), 1);
        assert!(matches!(
            msgs.last(),
            Some(Msg::Push(Push::HashesDone { .. }))
        ));

        let (_t, s, _jobs, peer) = session_with(|root| {
            std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        });
        let (ver, stat) = make_pending(&s.core, "a.txt");
        assert!(s.core.attach(&s.g, None).is_ok());
        let msgs = drain(&peer);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Push(Push::Snapshot { .. })))
        );
        assert_eq!(done_count(&msgs), 0);

        // once the hash is known, a guest that reconnects with the current seq is told at once
        s.core
            .learn_hash(&RelPath::new("a.txt").unwrap(), ver, &stat, [3; 32]);
        let index = s.core.tree().index_id();
        let have = Some((index, s.core.tree().seq()));
        lock(&s.core.hub.guests).clear();
        assert!(s.core.attach(&s.g, have).is_ok());
        assert_eq!(done_count(&drain(&peer)), 1);
    }

    #[test]
    fn catching_up_reports_done_only_while_nothing_is_pending() {
        let (_t, s, _jobs, peer) = session_with(|root| {
            std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        });
        learn_pending(&s.core);
        assert!(s.core.attach(&s.g, None).is_ok());
        drain(&peer);
        let (ver, stat) = make_pending(&s.core, "a.txt");
        let lag = |s: &SessionCtx, behind: Seq| {
            let sent = s.core.tree().seq() - behind;
            let mut f = lock(&s.g.feed);
            f.lagging = true;
            f.sent = sent;
        };
        lag(&s, 1);
        s.core.catch_up(&s.g);
        let msgs = drain(&peer);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Push(Push::Changes { .. })))
        );
        assert_eq!(done_count(&msgs), 0);

        s.core
            .learn_hash(&RelPath::new("a.txt").unwrap(), ver, &stat, [3; 32]);
        lag(&s, 1);
        s.core.catch_up(&s.g);
        assert_eq!(done_count(&drain(&peer)), 1);
    }

    #[test]
    fn a_lagging_guest_gets_its_dir_move_reply_after_the_backlog() {
        let (_t, s, _jobs, peer) = session_with(|root| {
            std::fs::create_dir_all(root.join("d1")).unwrap();
            std::fs::write(root.join("d1/a.txt"), "a\n").unwrap();
        });
        {
            let mut f = lock(&s.g.feed);
            f.live = true;
            f.lagging = true;
            f.sent = s.core.tree().seq();
        }
        lock(&s.core.hub.guests).push(s.g.clone());
        let rm = Op::Remove {
            path: RelPath::new("d1/a.txt").unwrap(),
            expect: Expect::Any,
        };
        assert!(commit::exec(&s.core, rm, commit::Payload::None, None).is_ok());
        let mv = Op::Rename {
            from: RelPath::new("d1").unwrap(),
            to: RelPath::new("m2").unwrap(),
            from_expect: Expect::Dir,
            to_expect: Expect::Absent,
            body: None,
        };
        let asker = commit::Asker::new(&s.g, 4);
        assert!(commit::exec(&s.core, mv, commit::Payload::None, Some(&asker)).is_ok());
        // the remove under the old path is still in the journal, so the reply must wait for it
        assert!(
            peer.inbox.recv_timeout(Duration::from_millis(200)).is_err(),
            "nothing may reach a lagging guest before its catch-up"
        );
        s.core.catch_up(&s.g);
        let mut removed = false;
        loop {
            match peer.inbox.recv_timeout(Duration::from_secs(2)) {
                Ok(In::Msg(Msg::Push(Push::Changes { changes, .. }))) => {
                    removed |= changes.iter().any(
                        |c| matches!(c, Change::Remove { path } if path.as_str() == "d1/a.txt"),
                    );
                }
                Ok(In::Msg(Msg::Resp { id: 4, res })) => {
                    assert!(matches!(res, Ok(Reply::Done { .. })), "{res:?}");
                    break;
                }
                Ok(_) => {}
                Err(e) => panic!("no reply after the catch-up: {e:?}"),
            }
        }
        assert!(removed, "the reply overtook the backlog");
    }

    // wires a ui bus into the test core and lists the session's guest as a peer on it
    fn with_ui(s: &mut SessionCtx) -> (Arc<UiBus>, Receiver<()>) {
        let (bus, wake) = UiBus::new(Role::Host);
        Arc::get_mut(&mut s.core).unwrap().ui = Some(bus.clone());
        let view = PeerView {
            id: s.g.id,
            name: s.g.name.clone(),
            fpr: s.g.key.fpr(),
            state: ConnState::Live,
            rtt_us: 0,
        };
        bus.update(|u| u.peers.push(view));
        (bus, wake)
    }

    #[test]
    fn the_ui_gets_the_pending_hash_count_and_each_guests_fetch_queue() {
        let (_t, mut s, _jobs, _peer) = session_with(|root| {
            std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        });
        let (bus, _wake) = with_ui(&mut s);
        lock(&s.core.hub.guests).push(s.g.clone());
        assert_eq!(s.core.tree().pending(), 1);
        s.g.begin_fetch(7).unwrap();
        s.g.begin_fetch(8).unwrap();
        assert!(s.core.stats_to_ui(), "moving figures ask for another tick");
        let snap = bus.read();
        assert_eq!(snap.stats.hash_pending, 1);
        assert_eq!(snap.io.iter().find(|p| p.id == s.g.id).unwrap().pending, 2);
        s.g.tx.fetch_add(4096, Ordering::Relaxed);
        s.g.rx.fetch_add(512, Ordering::Relaxed);
        s.core.stats_to_ui();
        let io = bus
            .read()
            .io
            .iter()
            .find(|p| p.id == s.g.id)
            .copied()
            .unwrap();
        assert_eq!((io.tx, io.rx), (4096, 512));
        s.g.end_fetch(7);
        s.g.end_fetch(8);
        learn_pending(&s.core);
        assert!(!s.core.stats_to_ui(), "nothing is moving any more");
        let snap = bus.read();
        assert_eq!(snap.stats.hash_pending, 0);
        assert_eq!(snap.io.iter().find(|p| p.id == s.g.id).unwrap().pending, 0);
    }

    #[test]
    fn a_guest_that_left_leaves_no_queue_entry_behind() {
        let (_t, mut s, _jobs, _peer) = session_with(|_| {});
        let (bus, _wake) = with_ui(&mut s);
        let id = s.g.id;
        lock(&s.core.hub.guests).push(s.g.clone());
        s.g.begin_fetch(1).unwrap();
        s.core.stats_to_ui();
        assert_eq!(bus.read().io.len(), 1);
        // a hello for another protocol ends the session at once, which is all this needs of run
        s.run(Some(Hello {
            proto: PROTO.wrapping_add(1),
            build: Name::new("t").unwrap(),
            have: None,
        }));
        let snap = bus.read();
        assert!(snap.peers.iter().all(|p| p.id != id));
        assert!(snap.io.iter().all(|p| p.id != id));
    }

    #[test]
    fn a_pong_publishes_the_guests_round_trip_time() {
        let (_t, mut s, _jobs, _peer) = session_with(|_| {});
        let (bus, _wake) = with_ui(&mut s);
        let sent = now_ns() - 5_000_000;
        assert!(s.on_msg(Msg::Pong {
            t_ns: sent,
            host_ns: 0
        }));
        let rtt = bus.read().peers[0].rtt_us;
        assert!((5_000..60_000_000).contains(&rtt), "{rtt}");
    }

    fn feed_meta(kind: Kind) -> Meta {
        Meta {
            kind,
            perm: 0o644,
            size: 3,
            mtime_ns: 0,
            ctime_ns: 0,
            hash: Some([7; 32]),
            link: None,
            git_ro: false,
        }
    }

    fn upsert(path: &str, kind: Kind, ver: Seq) -> Change {
        Change::Upsert {
            path: RelPath::new(path).unwrap(),
            meta: feed_meta(kind),
            ver,
        }
    }

    #[test]
    fn changes_become_feed_rows_by_kind() {
        let changes = vec![
            upsert("f", Kind::File, 4),
            upsert("d", Kind::Dir, 5),
            upsert("l", Kind::Symlink, 6),
            Change::Remove {
                path: RelPath::new("gone").unwrap(),
            },
            Change::Rename {
                from: RelPath::new("a").unwrap(),
                to: RelPath::new("b").unwrap(),
            },
        ];
        let rows = feed_rows(&changes, &By::Host, 1_000, 9);
        let kinds: Vec<What> = rows.iter().map(|r| r.what).collect();
        // the directory upsert is only its mtime moving, so it has no row
        assert_eq!(
            kinds,
            vec![What::Changed, What::Link, What::Removed, What::Renamed]
        );
        assert_eq!(rows[0].path.as_str(), "f");
        assert_eq!(
            (rows[0].size, rows[0].new, rows[0].ver),
            (3, Some([7; 32]), 4)
        );
        assert_eq!(rows[1].path.as_str(), "l");
        assert_eq!(rows[2].path.as_str(), "gone");
        assert_eq!((rows[2].new, rows[2].ver), (None, 9));
        assert_eq!(rows[3].path.as_str(), "b");
        assert_eq!(rows[3].from.as_ref().map(RelPath::as_str), Some("a"));
        assert!(rows.iter().all(|r| r.by == By::Host && r.ts_ms == 1_000));
        assert!(rows.iter().all(|r| r.old.is_none() && !r.merged));
    }

    #[test]
    fn a_batch_past_the_cap_maps_only_its_tail_and_ends_in_one_burst_row() {
        let over = FEED_MAX + 45;
        let mut changes: Vec<Change> = (0..over)
            .map(|i| upsert(&format!("f{i}"), Kind::File, i as Seq))
            .collect();
        // directory upserts do not count towards the burst
        changes.push(upsert("d", Kind::Dir, 1));
        let rows = feed_rows(&changes, &By::Host, 1, over as Seq);
        assert_eq!(rows.len(), FEED_MAX);
        let skipped = over - (FEED_MAX - 1);
        let Some(last) = rows.last() else {
            panic!("no rows")
        };
        assert_eq!(last.what, What::Burst(skipped as u32));
        assert!(last.path.is_root());
        assert_eq!(rows[0].path.as_str(), format!("f{skipped}"));
        assert_eq!(rows[FEED_MAX - 2].path.as_str(), format!("f{}", over - 1));

        let exact: Vec<Change> = changes[..FEED_MAX].to_vec();
        let rows = feed_rows(&exact, &By::Host, 1, 1);
        assert_eq!(rows.len(), FEED_MAX);
        assert!(rows.iter().all(|r| !matches!(r.what, What::Burst(_))));
    }

    #[test]
    fn a_published_batch_reaches_an_enabled_feed_with_its_origin() {
        let (_t, mut s, _jobs, _peer) = session_with(|_| {});
        let (bus, _wake) = with_ui(&mut s);
        bus.feed().enable();
        lock(&s.core.hub.guests).push(s.g.clone());
        {
            let tree = s.core.tree();
            s.core
                .publish_locked(&tree, vec![upsert("a", Kind::File, 1)], None);
            s.core.publish_locked(
                &tree,
                vec![upsert("b", Kind::File, 2), upsert("c", Kind::Symlink, 3)],
                Some(s.g.id),
            );
            s.core
                .publish_locked(&tree, vec![upsert("d", Kind::File, 4)], Some(s.g.id + 40));
        }
        let rows = bus.feed().window(None, 10);
        let got: Vec<(&str, &By)> = rows
            .iter()
            .rev()
            .map(|r| (r.path.as_str(), &r.by))
            .collect();
        let named = |id: u64, n: &str| By::Guest {
            id,
            name: Name::new(n).unwrap(),
        };
        assert_eq!(
            got,
            vec![
                ("a", &By::Host),
                ("b", &named(s.g.id, "g")),
                ("c", &named(s.g.id, "g")),
                ("d", &named(s.g.id + 40, "guest")),
            ]
        );
    }

    #[test]
    fn a_disabled_feed_gets_nothing_and_maps_nothing() {
        let (_t, mut s, _jobs, _peer) = session_with(|_| {});
        let (bus, _wake) = with_ui(&mut s);
        {
            let tree = s.core.tree();
            s.core
                .publish_locked(&tree, vec![upsert("a", Kind::File, 1)], None);
        }
        assert_eq!(bus.feed().version(), 0);
        assert!(bus.feed().is_empty());
    }

    #[test]
    fn a_notice_reaches_the_snapshot_and_the_feed() {
        let (_t, mut s, _jobs, _peer) = session_with(|_| {});
        let (bus, _wake) = with_ui(&mut s);
        bus.feed().enable();
        s.core.notice(
            Notice {
                kind: NoticeKind::Refused,
                path: RelPath::new("x").unwrap(),
            },
            false,
        );
        let snap = bus.read();
        assert_eq!(snap.notices.len(), 1);
        let rows = bus.feed().window(None, 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].what, What::Notice(NoticeKind::Refused));
        assert_eq!(rows[0].path.as_str(), "x");
    }

    fn heard(peer: &Session) -> Vec<Msg> {
        let mut out = Vec::new();
        while let Ok(i) = peer.inbox.recv_timeout(Duration::from_millis(300)) {
            if let In::Msg(m) = i {
                out.push(m);
            }
        }
        out
    }

    fn notice_kinds(msgs: &[Msg]) -> Vec<(NoticeKind, String)> {
        msgs.iter()
            .filter_map(|m| match m {
                Msg::Push(Push::Notice(n)) => Some((n.kind, n.path.as_str().to_owned())),
                _ => None,
            })
            .collect()
    }

    fn mk_git() -> Msg {
        Msg::Req {
            id: 1,
            op: Op::Mk {
                path: RelPath::new(".git").unwrap(),
                what: crate::proto::Mk::Dir { perm: 0o755 },
            },
        }
    }

    fn release_msg() -> Msg {
        Msg::Push(Push::Notice(Notice {
            kind: NoticeKind::GitRelease,
            path: RelPath::root(),
        }))
    }

    fn other_guest(s: &SessionCtx) -> Guest {
        Guest::new(2, s.g.link.clone(), Name::new("bob").unwrap())
    }

    #[test]
    fn a_claim_host_announces_its_mode_right_after_the_welcome_and_a_lan_host_never_does() {
        let (_t, s, _jobs, peer) = session_cfg(true, |_| {});
        s.core.attach(&s.g, None).unwrap();
        let msgs = heard(&peer);
        assert!(matches!(msgs.first(), Some(Msg::Welcome(_))));
        assert!(matches!(
            msgs.get(1),
            Some(Msg::Push(Push::Notice(n))) if n.kind == NoticeKind::GitMode
        ));
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Push(Push::Snapshot { .. })))
        );

        let (_t, s, _jobs, peer) = session_cfg(false, |_| {});
        s.core.attach(&s.g, None).unwrap();
        let msgs = heard(&peer);
        assert!(matches!(msgs.first(), Some(Msg::Welcome(_))));
        assert!(notice_kinds(&msgs).is_empty());
    }

    #[test]
    fn the_first_git_change_tells_its_session_it_holds_the_claim_and_a_release_frees_it() {
        let (_t, mut s, _jobs, peer) = session_cfg(true, |_| {});
        s.core.attach(&s.g, None).unwrap();
        s.on_msg(mk_git());
        assert_eq!(
            s.core.git_claim.holder(Instant::now()).map(|h| h.0),
            Some(1)
        );
        s.on_msg(release_msg());
        assert!(s.core.git_claim.holder(Instant::now()).is_none());
        let kinds: Vec<NoticeKind> = notice_kinds(&heard(&peer))
            .into_iter()
            .map(|k| k.0)
            .collect();
        assert_eq!(
            kinds,
            [
                NoticeKind::GitMode,
                NoticeKind::GitHeld,
                NoticeKind::GitReleased
            ]
        );
    }

    #[test]
    fn a_release_from_a_session_without_the_claim_changes_nothing_and_names_the_holder() {
        let (_t, mut s, _jobs, peer) = session_cfg(true, |_| {});
        let bob = other_guest(&s);
        s.core.git_claim.acquire(&bob, Instant::now()).unwrap();
        assert!(s.on_msg(release_msg()));
        assert_eq!(
            s.core.git_claim.holder(Instant::now()).map(|h| h.0),
            Some(2)
        );
        assert_eq!(
            notice_kinds(&heard(&peer)),
            [(NoticeKind::GitClaimed, "bob".to_owned())]
        );
        s.core.git_claim.release(2);
        assert!(s.on_msg(release_msg()));
        assert_eq!(
            notice_kinds(&heard(&peer)),
            [(NoticeKind::GitReleased, String::new())]
        );
    }

    #[test]
    fn a_lan_host_rejects_a_release_request_without_touching_state_or_the_link() {
        let (_t, mut s, _jobs, peer) = session_cfg(false, |_| {});
        s.core.git_claim.acquire(&s.g, Instant::now()).unwrap();
        assert!(s.on_msg(release_msg()));
        assert_eq!(
            s.core.git_claim.holder(Instant::now()).map(|h| h.0),
            Some(1)
        );
        assert!(heard(&peer).is_empty());
    }

    #[test]
    fn an_idle_holder_and_every_attached_session_hear_the_claim_freed_by_the_sweep() {
        let (_t, mut s, _jobs, peer) = session_cfg(true, |_| {});
        s.core.attach(&s.g, None).unwrap();
        s.core.git_claim.set_idle(Duration::from_millis(50));
        s.on_msg(mk_git());
        std::thread::sleep(Duration::from_millis(120));
        s.core.git_sweep();
        s.core.git_sweep();
        let kinds: Vec<NoticeKind> = notice_kinds(&heard(&peer))
            .into_iter()
            .map(|k| k.0)
            .collect();
        assert_eq!(
            kinds,
            [
                NoticeKind::GitMode,
                NoticeKind::GitHeld,
                NoticeKind::GitReleased
            ],
            "one announcement per lapse"
        );
        assert!(s.core.git_claim.holder(Instant::now()).is_none());
    }

    #[test]
    fn a_holder_that_disconnects_frees_the_claim_for_the_sessions_still_attached() {
        let (_t, s, _jobs, peer) = session_cfg(true, |_| {});
        s.core.attach(&s.g, None).unwrap();
        let bob = other_guest(&s);
        s.core.git_claim.acquire(&bob, Instant::now()).unwrap();
        assert!(s.core.git_claim.release(2));
        s.core.git_freed();
        let kinds: Vec<NoticeKind> = notice_kinds(&heard(&peer))
            .into_iter()
            .map(|k| k.0)
            .collect();
        assert_eq!(kinds, [NoticeKind::GitMode, NoticeKind::GitReleased]);
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    use crate::cloud::relay_host::{
        Member, MemberRole, Outcome, RelayAdmit, Roster,
        tests::{TmpDir, approval_of},
    };
    use crate::crypto::approvals::Approvals;
    use crate::crypto::trust::test_keys;
    use crate::net::conn::tests::test_pair;
    use crate::settings::Vouch;

    struct Rig {
        relay: Arc<RelayAdmit>,
        roster: Arc<Roster>,
        bus: Arc<UiBus>,
        engine: Engine,
        dir: TmpDir,
        _t: engine::tests::Tmp,
    }

    const RIG_PROJECT: &str = "p1";

    fn rig(vouch: Vouch) -> Rig {
        let t = engine::tests::tmp();
        let (bus, _wake) = UiBus::new(Role::Host);
        let engine = Engine::start(EngineCfg {
            ui: Some(bus.clone()),
            ..engine::tests::cfg(&t, None)
        })
        .unwrap();
        let dir = TmpDir::new();
        let roster = Arc::new(Roster::default());
        let approvals =
            Approvals::load(&dir.0)
                .unwrap()
                .in_relay("proj.test", "owner:u1", RIG_PROJECT);
        let relay = Arc::new(RelayAdmit::new(roster.clone(), approvals, vouch));
        Rig {
            relay,
            roster,
            bus,
            engine,
            dir,
            _t: t,
        }
    }

    fn host(r: &Rig) -> Host<'_> {
        let mut h = Host::new(&r.engine, None, None);
        let _ = h.attach_relay(RelayFront {
            incoming: never(),
            relay: r.relay.clone(),
            revoke: never(),
        });
        h
    }

    fn on_roster(r: &Rig, keys: &[(PeerKey, MemberRole)]) {
        r.roster.replace(
            keys.iter()
                .map(|(k, role)| {
                    (
                        *k,
                        Member {
                            role: *role,
                            name: "laptop".into(),
                        },
                    )
                })
                .collect(),
        );
    }

    fn next_msg(s: &Session) -> Option<Msg> {
        loop {
            match s.inbox.recv_timeout(Duration::from_secs(5)) {
                Ok(In::Msg(m)) => return Some(m),
                Ok(In::Closed(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    fn code(role: Ceiling) -> Approve {
        Approve::Code {
            name: Name::new("laptop").unwrap(),
            role,
            plan_read_only: false,
        }
    }

    // what the host loop does with the next message of the session it holds
    fn feed_pending(h: &mut Host<'_>) {
        let m = h
            .pending
            .as_ref()
            .and_then(Pairing::sess)
            .and_then(|s| s.inbox.recv_timeout(Duration::from_secs(5)).ok());
        h.pairing_msg(m);
    }

    fn hello() -> Msg {
        Msg::Hello(Hello {
            proto: PROTO,
            build: Name::new("t").unwrap(),
            have: None,
        })
    }

    fn attached(e: &Engine, key: PeerKey) -> engine::GuestInfo {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(g) = e.guests().into_iter().find(|g| g.key == key) {
                return g;
            }
            assert!(Instant::now() < deadline, "the guest never attached");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn standing(r: &Rig, key: &PeerKey) -> Standing {
        r.relay.approvals().standing(key)
    }

    #[test]
    fn a_relay_guest_is_approved_by_its_code_and_attaches_at_the_chosen_ceiling() {
        let r = rig(Vouch::Auto);
        let (g, h) = test_pair();
        let key = h.link.peer();
        on_roster(&r, &[(key, MemberRole::Editor)]);
        let mut host = host(&r);
        host.incoming(Incoming::Approval(h, code(Ceiling::Editor)));
        assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Verify)));
        let p = r.bus.read().pairing.unwrap();
        assert_eq!(p.sas, g.sas, "the host shows the code the guest shows");
        assert_eq!(
            p.relay,
            Some(RelayAsk {
                fpr: key.fpr(),
                role: Ceiling::Editor,
                kind: AskKind::Approve,
            })
        );
        host.command(UiCmd::Accept(p.peer, Some(Ceiling::Viewer)));
        assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::HostAccepted)));
        assert!(
            matches!(standing(&r, &key), Standing::Unknown),
            "nothing is stored before the guest confirms the code"
        );
        g.link.send(Msg::Pair(PairStep::GuestConfirmed)).unwrap();
        feed_pending(&mut host);
        assert!(host.pending.is_none() && r.bus.read().pairing.is_none());
        match standing(&r, &key) {
            Standing::Approved(a) => {
                assert_eq!(a.ceiling, Ceiling::Viewer);
                assert_eq!(a.via, Via::Sas);
                assert_eq!(a.name.as_str(), "laptop");
            }
            other => panic!("{other:?}"),
        }
        g.link.send(hello()).unwrap();
        assert!(
            attached(&r.engine, key).read_only,
            "the viewer ceiling holds"
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_rejected_or_expired_approval_closes_the_session_and_stores_nothing() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        for expire in [false, true] {
            let (g, h) = test_pair();
            let key = h.link.peer();
            on_roster(&r, &[(key, MemberRole::Editor)]);
            host.incoming(Incoming::Approval(h, code(Ceiling::Editor)));
            assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Verify)));
            let p = host.pending.as_ref().unwrap();
            let left = p.deadline.saturating_duration_since(Instant::now());
            assert!(left <= Duration::from_secs(PAIR_TIMEOUT_S) && !left.is_zero());
            let id = p.id;
            if expire {
                // the host loop does this when the deadline passes
                host.pairing_end(true);
            } else {
                host.command(UiCmd::Reject(id));
            }
            assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Rejected)));
            assert!(host.pending.is_none() && r.bus.read().pairing.is_none());
            assert!(matches!(standing(&r, &key), Standing::Unknown));
            assert!(r.relay.admitted(&key).is_none());
        }
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_second_unknown_guest_is_told_the_host_is_busy_while_one_is_pending() {
        let r = rig(Vouch::Auto);
        let (g1, h1) = test_pair();
        let (g2, h2) = test_pair();
        on_roster(
            &r,
            &[
                (h1.link.peer(), MemberRole::Editor),
                (h2.link.peer(), MemberRole::Editor),
            ],
        );
        let mut host = host(&r);
        host.incoming(Incoming::Approval(h1, code(Ceiling::Editor)));
        assert_eq!(next_msg(&g1), Some(Msg::Pair(PairStep::Verify)));
        let first = host.pending.as_ref().unwrap().id;
        host.incoming(Incoming::Approval(h2, code(Ceiling::Editor)));
        assert_eq!(
            next_msg(&g2),
            Some(Msg::Pair(PairStep::Rejected)),
            "a reject with no verify before it reads as busy"
        );
        assert_eq!(host.pending.as_ref().unwrap().id, first);
        assert_eq!(r.bus.read().pairing.unwrap().peer, first);
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn revoking_a_relay_guest_denies_its_key_and_drops_its_session() {
        let r = rig(Vouch::Auto);
        let (g, h) = test_pair();
        let key = h.link.peer();
        r.relay
            .approvals()
            .approve(approval_of(h.link.peer_keys(), Ceiling::Editor, Via::Sas))
            .unwrap();
        on_roster(&r, &[(key, MemberRole::Editor)]);
        let mut host = host(&r);
        let who = r.relay.admitted(&key).unwrap();
        host.incoming(Incoming::Admitted(h, who));
        g.link.send(hello()).unwrap();
        let id = attached(&r.engine, key).id;
        host.command(UiCmd::Revoke(id));
        assert!(matches!(standing(&r, &key), Standing::Denied(_)));
        assert!(r.relay.approvals().approved().is_empty());
        let revoked = loop {
            match g.inbox.recv_timeout(Duration::from_secs(5)) {
                Ok(In::Msg(Msg::Bye(Bye::Revoked)) | In::Closed(CloseReason::Revoked)) => {
                    break true;
                }
                Ok(In::Closed(_)) | Err(_) => break false,
                Ok(_) => {}
            }
        };
        assert!(revoked, "the live session was not revoked");
        assert!(matches!(r.relay.outcome(&key, false), Outcome::Refuse));
        let reloaded =
            Approvals::load(&r.dir.0)
                .unwrap()
                .in_relay("proj.test", "owner:u1", RIG_PROJECT);
        assert!(matches!(reloaded.standing(&key), Standing::Denied(_)));
        drop(host);
        r.engine.stop().unwrap();
    }

    fn vouched(from: &PublicKeys, n: u8, ceiling: Ceiling) -> Vouched {
        Vouched {
            from: from.id(),
            from_name: Name::new("alice").unwrap(),
            public: test_keys(n),
            ceiling,
        }
    }

    #[test]
    fn an_editor_vouch_approves_the_machine_and_a_viewer_vouch_is_refused() {
        let r = rig(Vouch::Auto);
        let (editor, viewer) = (test_keys(20), test_keys(21));
        for p in [&editor, &viewer] {
            r.relay
                .approvals()
                .approve(approval_of(p, Ceiling::Editor, Via::Sas))
                .unwrap();
        }
        on_roster(
            &r,
            &[
                (editor.id(), MemberRole::Editor),
                (viewer.id(), MemberRole::Viewer),
            ],
        );
        let mut host = host(&r);
        host.vouch(vouched(&editor, 30, Ceiling::Editor));
        match standing(&r, &test_keys(30).id()) {
            Standing::Approved(a) => {
                assert_eq!(a.via, Via::Vouch(editor.id()));
                assert_eq!(a.ceiling, Ceiling::Editor);
            }
            other => panic!("{other:?}"),
        }
        assert!(r.bus.read().hints.contains(&VOUCHED_HINT));
        assert!(
            host.pending.is_none(),
            "auto takes a vouch without a prompt"
        );

        host.vouch(vouched(&viewer, 31, Ceiling::Viewer));
        assert!(matches!(
            standing(&r, &test_keys(31).id()),
            Standing::Unknown
        ));
        assert!(
            r.bus
                .read()
                .hints
                .iter()
                .any(|h| h.contains("editor or owner"))
        );
        // a vouch never changes a key the user approved already
        r.relay
            .approvals()
            .approve(approval_of(&test_keys(32), Ceiling::Viewer, Via::Sas))
            .unwrap();
        host.vouch(vouched(&editor, 32, Ceiling::Editor));
        match standing(&r, &test_keys(32).id()) {
            Standing::Approved(a) => assert_eq!((a.ceiling, a.via), (Ceiling::Viewer, Via::Sas)),
            other => panic!("{other:?}"),
        }
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn with_vouch_ask_a_vouch_becomes_a_prompt_without_a_code() {
        let r = rig(Vouch::Ask);
        let editor = test_keys(20);
        r.relay
            .approvals()
            .approve(approval_of(&editor, Ceiling::Editor, Via::Sas))
            .unwrap();
        on_roster(&r, &[(editor.id(), MemberRole::Owner)]);
        let mut host = host(&r);
        host.vouch(vouched(&editor, 30, Ceiling::Editor));
        let boxed = test_keys(30).id();
        assert!(matches!(standing(&r, &boxed), Standing::Unknown));
        let p = r.bus.read().pairing.unwrap();
        assert_eq!(p.sas, None);
        let ask = p.relay.unwrap();
        assert_eq!(ask.fpr, boxed.fpr());
        assert_eq!(
            ask.kind,
            AskKind::Vouch {
                by: Name::new("alice").unwrap()
            }
        );
        // only one prompt at a time: another vouch waits for the voucher to send it again
        host.vouch(vouched(&editor, 33, Ceiling::Editor));
        assert!(r.bus.read().hints.contains(&VOUCH_BUSY_HINT));
        host.command(UiCmd::Accept(p.peer, Some(Ceiling::Viewer)));
        assert!(host.pending.is_none());
        match standing(&r, &boxed) {
            Standing::Approved(a) => {
                assert_eq!(a.ceiling, Ceiling::Viewer);
                assert_eq!(a.via, Via::Vouch(editor.id()));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            standing(&r, &test_keys(33).id()),
            Standing::Unknown
        ));
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_vouch_prompt_accepted_after_its_voucher_lost_its_rights_approves_nothing() {
        let r = rig(Vouch::Ask);
        let editor = test_keys(20);
        r.relay
            .approvals()
            .approve(approval_of(&editor, Ceiling::Editor, Via::Sas))
            .unwrap();
        on_roster(&r, &[(editor.id(), MemberRole::Owner)]);
        let mut host = host(&r);
        let ask = |host: &mut Host<'_>, n: u8| {
            host.vouch(vouched(&editor, n, Ceiling::Editor));
            r.bus.read().pairing.expect("a vouch prompt").peer
        };

        // revoked here while the prompt is open: the prompt goes with it
        let id = ask(&mut host, 30);
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: editor.id().to_b64(),
            reply: tx,
        });
        rx.recv().unwrap().unwrap();
        assert!(host.pending.is_none());
        host.command(UiCmd::Accept(id, None));
        assert!(matches!(
            standing(&r, &test_keys(30).id()),
            Standing::Unknown
        ));

        // denied by another proj process: the store refuses the vouch
        r.relay.approvals().allow(&editor.id().to_b64()).unwrap();
        r.relay
            .approvals()
            .approve(approval_of(&editor, Ceiling::Editor, Via::Sas))
            .unwrap();
        let id = ask(&mut host, 31);
        Approvals::load(&r.dir.0)
            .unwrap()
            .deny(&editor.id(), Name::new("alice").unwrap(), now_unix())
            .unwrap();
        host.command(UiCmd::Accept(id, None));
        assert!(matches!(
            standing(&r, &test_keys(31).id()),
            Standing::Unknown
        ));

        // dropped from the roster: the voucher is checked again when the prompt is accepted
        r.relay.approvals().allow(&editor.id().to_b64()).unwrap();
        r.relay
            .approvals()
            .approve(approval_of(&editor, Ceiling::Editor, Via::Sas))
            .unwrap();
        let id = ask(&mut host, 32);
        on_roster(&r, &[]);
        host.command(UiCmd::Accept(id, None));
        assert!(matches!(
            standing(&r, &test_keys(32).id()),
            Standing::Unknown
        ));
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn the_control_socket_approves_locally_and_forgetting_denies() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        let boxed = test_keys(40);
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Approve {
            public: boxed.clone(),
            ceiling: Ceiling::Editor,
            name: Name::new("proj-web").unwrap(),
            reply: tx,
        });
        rx.recv().unwrap().unwrap();
        match standing(&r, &boxed.id()) {
            Standing::Approved(a) => {
                assert_eq!((a.ceiling, a.via), (Ceiling::Editor, Via::Local));
                assert_eq!(a.name.as_str(), "proj-web");
            }
            other => panic!("{other:?}"),
        }
        // a sandbox is approved for this project only, and lapses unless its session renews it
        let store = Approvals::load(&r.dir.0).unwrap();
        let g = store.grants();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].scope.as_deref(), r.relay.approvals().scope());
        let lapse = g[0].until.expect("a sandbox approval lapses");
        assert!(
            lapse.abs_diff(now_unix() + BOX_APPROVAL.as_secs()) < 60,
            "{lapse}"
        );
        assert_eq!(store.ceiling(&boxed.id()), None);
        assert_eq!(
            store.in_project("proj.test", "p2").ceiling(&boxed.id()),
            None
        );
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: "proj-web".into(),
            reply: tx,
        });
        assert_eq!(rx.recv().unwrap().unwrap(), 1);
        assert!(matches!(standing(&r, &boxed.id()), Standing::Denied(_)));

        host.relay = None;
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Approve {
            public: test_keys(41),
            ceiling: Ceiling::Editor,
            name: Name::new("x").unwrap(),
            reply: tx,
        });
        assert_eq!(
            rx.recv().unwrap().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    fn on_roster_named(r: &Rig, keys: &[(PeerKey, MemberRole, &str)]) {
        r.roster.replace(
            keys.iter()
                .map(|(k, role, name)| {
                    (
                        *k,
                        Member {
                            role: *role,
                            name: (*name).into(),
                        },
                    )
                })
                .collect(),
        );
    }

    fn revoked(g: &Session) -> bool {
        loop {
            match g.inbox.recv_timeout(Duration::from_secs(5)) {
                Ok(In::Msg(Msg::Bye(Bye::Revoked)) | In::Closed(CloseReason::Revoked)) => {
                    return true;
                }
                Ok(In::Closed(_)) | Err(_) => return false,
                Ok(_) => {}
            }
        }
    }

    // an approved editor attached through the relay
    fn attach_editor(r: &Rig, host: &mut Host<'_>, name: &str) -> (Session, PeerKey, u64) {
        let (g, h) = test_pair();
        let key = h.link.peer();
        r.relay
            .approvals()
            .approve(approval_of(h.link.peer_keys(), Ceiling::Editor, Via::Sas))
            .unwrap();
        let mut roster: Vec<(PeerKey, MemberRole, &str)> = r
            .roster
            .keys()
            .into_iter()
            .map(|k| (k, MemberRole::Editor, "other"))
            .collect();
        roster.push((key, MemberRole::Editor, name));
        on_roster_named(r, &roster);
        let who = r.relay.admitted(&key).unwrap();
        host.incoming(Incoming::Admitted(h, who));
        g.link.send(hello()).unwrap();
        let id = attached(&r.engine, key).id;
        (g, key, id)
    }

    #[test]
    fn revoking_a_guest_whose_name_cannot_be_stored_still_denies_it() {
        let long = format!("{}\x1b]0;x\x07", "n".repeat(crate::proto::NAME_MAX - 6));
        for name in ["lap\ttop", "\x1b[31mred", long.as_str()] {
            let r = rig(Vouch::Auto);
            let mut host = host(&r);
            let (g, key, id) = attach_editor(&r, &mut host, name);
            assert_eq!(attached(&r.engine, key).name.as_str(), name);
            host.command(UiCmd::Revoke(id));
            assert!(
                matches!(standing(&r, &key), Standing::Denied(_)),
                "{name:?}"
            );
            assert!(revoked(&g), "{name:?}");
            assert!(r.relay.admitted(&key).is_none());
            drop(host);
            r.engine.stop().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_revoke_that_cannot_be_saved_still_drops_the_session_and_says_so() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        let (g, key, id) = attach_editor(&r, &mut host, "laptop");
        crate::sys::chmod(&r.dir.0, 0o500).unwrap();
        host.command(UiCmd::Revoke(id));
        crate::sys::chmod(&r.dir.0, 0o700).unwrap();
        assert!(
            revoked(&g),
            "the session goes even when the deny is not saved"
        );
        let alerts = r.bus.read().alerts;
        assert!(
            alerts
                .iter()
                .any(|a| a.contains("was not saved") && a.contains(&key.fpr_hex())),
            "{alerts:?}"
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn revoking_a_voucher_revokes_the_machines_it_vouched_for() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        let (g, key, id) = attach_editor(&r, &mut host, "alice");
        let (gb, hb) = test_pair();
        let planted = hb.link.peer();
        host.vouch(Vouched {
            from: key,
            from_name: Name::new("alice").unwrap(),
            public: hb.link.peer_keys().clone(),
            ceiling: Ceiling::Editor,
        });
        assert!(matches!(standing(&r, &planted), Standing::Approved(_)));
        on_roster(
            &r,
            &[(key, MemberRole::Editor), (planted, MemberRole::Editor)],
        );
        let who = r.relay.admitted(&planted).unwrap();
        host.incoming(Incoming::Admitted(hb, who));
        gb.link.send(hello()).unwrap();
        attached(&r.engine, planted);

        host.command(UiCmd::Revoke(id));
        assert!(matches!(standing(&r, &key), Standing::Denied(_)));
        assert!(matches!(standing(&r, &planted), Standing::Denied(_)));
        assert!(revoked(&g) && revoked(&gb), "both live sessions go");
        let alerts = r.bus.read().alerts;
        assert!(
            alerts
                .iter()
                .any(|a| a.contains(&planted.fpr_hex()) && a.contains("proj trust allow")),
            "{alerts:?}"
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn forgetting_a_voucher_by_name_counts_what_its_vouches_brought_in() {
        let r = rig(Vouch::Auto);
        let editor = test_keys(20);
        r.relay
            .approvals()
            .approve(Approval {
                name: Name::new("alice").unwrap(),
                ..approval_of(&editor, Ceiling::Editor, Via::Sas)
            })
            .unwrap();
        on_roster(&r, &[(editor.id(), MemberRole::Editor)]);
        let mut host = host(&r);
        host.vouch(vouched(&editor, 30, Ceiling::Editor));
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: "alice".into(),
            reply: tx,
        });
        assert_eq!(rx.recv().unwrap().unwrap(), 2);
        assert!(matches!(
            standing(&r, &test_keys(30).id()),
            Standing::Denied(_)
        ));
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn by_default_a_guest_vouch_is_a_prompt_naming_the_sandbox() {
        let r = rig(Vouch::default());
        let editor = test_keys(20);
        r.relay
            .approvals()
            .approve(approval_of(&editor, Ceiling::Editor, Via::Sas))
            .unwrap();
        on_roster(&r, &[(editor.id(), MemberRole::Editor)]);
        let mut host = host(&r);
        host.vouch(vouched(&editor, 30, Ceiling::Editor));
        assert!(matches!(
            standing(&r, &test_keys(30).id()),
            Standing::Unknown
        ));
        let p = r.bus.read().pairing.unwrap();
        assert_eq!(
            p.relay.unwrap().kind,
            AskKind::Vouch {
                by: Name::new("alice").unwrap()
            }
        );
        host.command(UiCmd::Accept(p.peer, None));
        assert!(matches!(
            standing(&r, &test_keys(30).id()),
            Standing::Approved(_)
        ));
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn vouches_are_rate_limited_and_capped_per_voucher() {
        let r = rig(Vouch::Auto);
        let editor = test_keys(20);
        r.relay
            .approvals()
            .approve(approval_of(&editor, Ceiling::Editor, Via::Sas))
            .unwrap();
        on_roster(&r, &[(editor.id(), MemberRole::Editor)]);
        let mut host = host(&r);
        for n in 0..=VOUCH_RATE as u8 {
            host.vouch(vouched(&editor, 100 + n, Ceiling::Editor));
        }
        let taken = (0..=VOUCH_RATE as u8)
            .filter(|n| {
                matches!(
                    standing(&r, &test_keys(100 + n).id()),
                    Standing::Approved(_)
                )
            })
            .count();
        assert_eq!(taken, VOUCH_RATE);
        assert!(r.bus.read().hints.contains(&VOUCH_RATE_HINT));
        // the window slides: a minute later the guest may vouch again
        let later = Instant::now() + VOUCH_WINDOW;
        assert!(host.vouch_allowed(editor.id(), later));

        // a guest holding its full share of vouched machines gets no more, and the user hears why
        for n in 0..crate::crypto::approvals::VOUCHED_MAX as u8 {
            let _ = r.relay.approvals().approve(approval_of(
                &test_keys(150 + n),
                Ceiling::Editor,
                Via::Vouch(editor.id()),
            ));
        }
        host.vouches.clear();
        host.vouch(vouched(&editor, 99, Ceiling::Editor));
        assert!(matches!(
            standing(&r, &test_keys(99).id()),
            Standing::Unknown
        ));
        let alerts = r.bus.read().alerts;
        assert!(
            alerts.iter().any(|a| a.contains("vouched machines")),
            "{alerts:?}"
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_session_denied_after_its_handshake_never_attaches() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        for raise in [false, true] {
            let (g, h) = test_pair();
            let key = h.link.peer();
            let ceiling = if raise {
                Ceiling::Viewer
            } else {
                Ceiling::Editor
            };
            r.relay
                .approvals()
                .approve(approval_of(h.link.peer_keys(), ceiling, Via::Sas))
                .unwrap();
            on_roster(&r, &[(key, MemberRole::Editor)]);
            let queued = match r.relay.outcome(&key, false) {
                Outcome::Admit(who) => Incoming::Admitted(h, who),
                Outcome::Ask(ask) => Incoming::Approval(h, ask),
                Outcome::Refuse => panic!("approved and listed"),
            };
            assert_eq!(matches!(queued, Incoming::Approval(..)), raise);
            r.relay
                .approvals()
                .deny(&key, Name::new("laptop").unwrap(), 1)
                .unwrap();
            host.incoming(queued);
            let _ = g.link.send(hello());
            assert!(revoked(&g), "raise={raise}");
            assert!(r.engine.guests().iter().all(|x| x.key != key));
            assert!(host.pending.is_none());
        }
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_rejected_machine_cools_down_longer_each_time_and_is_denied_on_the_third() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        let (g, h) = test_pair();
        let key = h.link.peer();
        on_roster(&r, &[(key, MemberRole::Editor)]);
        host.incoming(Incoming::Approval(h, code(Ceiling::Editor)));
        assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Verify)));
        let id = host.pending.as_ref().unwrap().id;
        host.command(UiCmd::Reject(id));
        let now = Instant::now();
        assert!(host.cooling(&key, now + REJECT_COOLDOWN - Duration::from_secs(5)));
        assert!(!host.cooling(&key, now + REJECT_COOLDOWN + Duration::from_secs(5)));
        assert!(matches!(standing(&r, &key), Standing::Unknown));

        // while it cools down it is turned away without taking the prompt
        let (g2, h2) = test_pair();
        let other = h2.link.peer();
        host.turned_down(other, &Name::new("pest").unwrap());
        host.incoming(Incoming::Approval(h2, code(Ceiling::Editor)));
        assert_eq!(next_msg(&g2), Some(Msg::Pair(PairStep::Rejected)));
        assert!(host.pending.is_none() && r.bus.read().pairing.is_none());

        let name = Name::new("laptop").unwrap();
        host.turned_down(key, &name);
        let now = Instant::now();
        assert!(host.cooling(&key, now + REJECT_COOLDOWN * 2 - Duration::from_secs(5)));
        assert!(matches!(standing(&r, &key), Standing::Unknown));
        host.turned_down(key, &name);
        assert!(matches!(standing(&r, &key), Standing::Denied(_)));
        assert!(
            Approvals::load(&r.dir.0)
                .unwrap()
                .denied()
                .iter()
                .any(|d| d.key == key)
        );
        for _ in 0..20 {
            host.turned_down(key, &name);
        }
        assert!(!host.cooling(&key, Instant::now() + COOLDOWN_MAX + Duration::from_secs(5)));
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_lapsed_or_dropped_prompt_keeps_the_machine_out_briefly() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        for dropped in [false, true] {
            let (g, h) = test_pair();
            let key = h.link.peer();
            on_roster(&r, &[(key, MemberRole::Editor)]);
            host.incoming(Incoming::Approval(h, code(Ceiling::Editor)));
            assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Verify)));
            if dropped {
                g.link.send(Msg::Pair(PairStep::Rejected)).unwrap();
                feed_pending(&mut host);
            } else {
                host.lapse();
            }
            assert!(host.pending.is_none());
            let now = Instant::now();
            assert!(host.cooling(&key, now + LAPSED_COOLDOWN - Duration::from_secs(5)));
            assert!(!host.cooling(&key, now + LAPSED_COOLDOWN + Duration::from_secs(5)));
            assert!(matches!(standing(&r, &key), Standing::Unknown));
        }
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_machine_never_approved_can_be_denied_by_fingerprint_or_from_its_prompt() {
        let r = rig(Vouch::Auto);
        let mut host = host(&r);
        let listed = test_keys(60).id();
        on_roster(&r, &[(listed, MemberRole::Editor)]);
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: listed.fpr_hex()[..8].to_owned(),
            reply: tx,
        });
        assert_eq!(rx.recv().unwrap().unwrap(), 1);
        assert!(matches!(standing(&r, &listed), Standing::Denied(_)));

        let stranger = test_keys(61).id();
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: stranger.fpr_hex()[..8].to_owned(),
            reply: tx,
        });
        assert_eq!(
            rx.recv().unwrap().unwrap(),
            0,
            "an unknown fingerprint names nobody"
        );
        let (tx, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: stranger.to_b64(),
            reply: tx,
        });
        assert_eq!(rx.recv().unwrap().unwrap(), 1);
        assert!(matches!(standing(&r, &stranger), Standing::Denied(_)));

        let (g, h) = test_pair();
        let key = h.link.peer();
        on_roster(&r, &[(key, MemberRole::Editor)]);
        host.incoming(Incoming::Approval(h, code(Ceiling::Editor)));
        assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Verify)));
        let id = host.pending.as_ref().unwrap().id;
        host.command(UiCmd::Deny(id));
        assert_eq!(next_msg(&g), Some(Msg::Pair(PairStep::Rejected)));
        assert!(host.pending.is_none());
        assert!(matches!(standing(&r, &key), Standing::Denied(_)));
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_roster_role_above_the_ceiling_attaches_capped_and_asks_once_to_raise() {
        let r = rig(Vouch::Auto);
        let (g, h) = test_pair();
        let key = h.link.peer();
        r.relay
            .approvals()
            .approve(approval_of(h.link.peer_keys(), Ceiling::Viewer, Via::Sas))
            .unwrap();
        on_roster(&r, &[(key, MemberRole::Editor)]);
        let Outcome::Ask(raise) = r.relay.outcome(&key, false) else {
            panic!("expected a raise");
        };
        let mut host = host(&r);
        host.incoming(Incoming::Approval(h, raise));
        g.link.send(hello()).unwrap();
        assert!(attached(&r.engine, key).read_only, "capped meanwhile");
        let p = r.bus.read().pairing.unwrap();
        assert_eq!(p.sas, None, "raising needs no code");
        assert_eq!(
            p.relay.unwrap().kind,
            AskKind::Raise {
                from: Ceiling::Viewer
            }
        );
        host.command(UiCmd::Reject(p.peer));
        host.ask_raise(
            key,
            Name::new("laptop").unwrap(),
            Ceiling::Viewer,
            Ceiling::Editor,
        );
        assert!(
            host.pending.is_none(),
            "a declined raise is not asked again"
        );

        let other = test_keys(50);
        r.relay
            .approvals()
            .approve(approval_of(&other, Ceiling::Viewer, Via::Sas))
            .unwrap();
        host.ask_raise(
            other.id(),
            Name::new("ci").unwrap(),
            Ceiling::Viewer,
            Ceiling::Editor,
        );
        let id = host.pending.as_ref().unwrap().id;
        host.command(UiCmd::Accept(id, None));
        match standing(&r, &other.id()) {
            Standing::Approved(a) => assert_eq!(a.ceiling, Ceiling::Editor),
            other => panic!("{other:?}"),
        }
        drop(host);
        r.engine.stop().unwrap();
    }
}

#[cfg(all(test, unix))]
mod node_tests {
    use super::*;
    use crate::crypto::approvals::Approvals;
    use crate::peer::{
        PeerError, Transport,
        live::{
            self, NodeSpec, lan_project_in,
            tests::{dir, eventually},
        },
    };

    #[test]
    fn a_lan_host_runs_its_node_while_it_serves_and_stops_it_on_quit() {
        let d = dir("host-node");
        let (root, config, state) = (d.0.join("root"), d.0.join("config"), d.0.join("st"));
        std::fs::create_dir(&root).unwrap();
        for p in [&config, &state] {
            crate::config::ensure_private_dir(p).unwrap();
        }
        let id = Arc::new(Identity::load_or_create(&config).unwrap());
        let (bus, _wake) = UiBus::new(Role::Host);
        let spec = NodeSpec {
            project_id: lan_project_in(&id.id(), "host-node"),
            transport: Transport::Lan,
            name: Name::new("host").unwrap(),
            identity: id,
            approvals: Arc::new(Approvals::load(&config).unwrap()),
            root: root.clone(),
            state: d.0.clone(),
            config: config.clone(),
            bus: bus.clone(),
            account: None,
            keeper: false,
            host_addr: None,
            relay_host: None,
        };
        let mut cfg = HostCfg::new(root.clone(), config, state);
        cfg.listen = "127.0.0.1:0".parse().unwrap();
        cfg.advertise = false;
        cfg.peer = Some(spec);
        let (tx, rx) = bounded(4);
        let b = bus.clone();
        let serving = thread::spawn(move || run(cfg, b, rx));
        eventually("the node to start", || {
            live::handles().iter().any(|h| h.root() == root)
        });
        let h = live::handles()
            .into_iter()
            .find(|h| h.root() == root)
            .unwrap();
        assert_eq!(h.transport(), Transport::Lan);
        eventually("the node to be online through the hub", || {
            h.node().online()
        });
        tx.send(UiCmd::Quit).unwrap();
        serving.join().unwrap().unwrap();
        assert!(!live::handles().iter().any(|x| Arc::ptr_eq(x, &h)));
        assert!(matches!(
            h.node().connect(&PeerKey([3; 32])),
            Err(PeerError::Offline(_))
        ));
    }
}

#[cfg(all(test, unix))]
mod online_tests {
    use super::*;
    use crate::cloud::relay_host::{
        Member, MemberRole,
        tests::{TmpDir, approval_of},
    };
    use crate::cloud::uplink::UplinkCfg;
    use crate::config::Dirs;
    use crate::crypto::approvals::Approvals;
    use crate::net::conn::{Dial, Dialer, TcpDialer, tests::pair_between};
    use crate::peer::live::tests::{Dir, dir, eventually};
    use crate::settings::Vouch;
    use crossbeam_channel::unbounded;

    const RIG_PROJECT: &str = "p1";

    // a relay front the test feeds sessions through, admitting one approved guest
    struct Feed {
        incoming: Receiver<Result<Incoming, NetError>>,
        revoke: Receiver<PeerKey>,
        revokes: Sender<PeerKey>,
        sessions: Sender<Result<Incoming, NetError>>,
        admit: Arc<RelayAdmit>,
        _dir: TmpDir,
    }

    impl Feed {
        fn new(approved: &Identity) -> Feed {
            let dir = TmpDir::new();
            let (sessions, incoming) = bounded(8);
            let (revokes, revoke) = unbounded();
            let approvals =
                Approvals::load(&dir.0)
                    .unwrap()
                    .in_relay("proj.test", "owner:u1", RIG_PROJECT);
            approvals
                .approve(approval_of(&approved.public, Ceiling::Editor, Via::Local))
                .unwrap();
            let admit = Arc::new(RelayAdmit::new(
                Arc::new(Default::default()),
                approvals,
                Vouch::Ask,
            ));
            admit.roster().replace(vec![(
                approved.id(),
                Member {
                    role: MemberRole::Editor,
                    name: "sandbox".into(),
                },
            )]);
            Feed {
                incoming,
                revoke,
                revokes,
                sessions,
                admit,
                _dir: dir,
            }
        }

        fn front(&self) -> RelayFront {
            RelayFront {
                incoming: self.incoming.clone(),
                relay: self.admit.clone(),
                revoke: self.revoke.clone(),
            }
        }

        // a relay session of `guest` arrives through this front
        fn arrive(&self, host: &Identity, guest: &Identity) -> Session {
            let (g, h) = pair_between(host, guest);
            let who = self.admit.admitted(&guest.id()).unwrap();
            self.sessions.send(Ok(Incoming::Admitted(h, who))).unwrap();
            g
        }
    }

    fn closed(g: &Session) -> bool {
        loop {
            match g.inbox.recv_timeout(Duration::from_secs(5)) {
                Ok(In::Closed(_)) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    // the guest says hello, which is what makes the host list it
    fn greet(g: &Session) {
        g.link
            .send(Msg::Hello(Hello {
                proto: PROTO,
                build: Name::new("t").unwrap(),
                have: None,
            }))
            .unwrap();
    }

    fn ask(
        tx: &Sender<HostCtl>,
        make: impl FnOnce(Sender<io::Result<()>>) -> HostCtl,
    ) -> io::Result<()> {
        let (r, rx) = bounded(1);
        tx.send(make(r)).unwrap();
        // the first one also waits for the host to start, which a busy fseventsd can hold up for long
        rx.recv_timeout(Duration::from_secs(60)).unwrap()
    }

    // true while the session still answers pings
    fn answers(g: &Session) -> bool {
        if g.link.send(Msg::Ping { t_ns: 7 }).is_err() {
            return false;
        }
        loop {
            match g.inbox.recv_timeout(Duration::from_secs(5)) {
                Ok(In::Msg(Msg::Pong { t_ns: 7, .. })) => return true,
                Ok(In::Closed(_)) | Err(_) => return false,
                Ok(_) => {}
            }
        }
    }

    // a host started through run(), the way `proj host` starts it, with one lan guest already trusted
    struct Running {
        _d: Dir,
        bus: Arc<UiBus>,
        cmds: Sender<UiCmd>,
        ctl: Sender<HostCtl>,
        serving: Option<JoinHandle<io::Result<()>>>,
        host: Identity,
        lan_guest: Identity,
        listen: SocketAddr,
    }

    impl Running {
        fn start(tag: &str, front: impl FnOnce() -> Front) -> Running {
            let d = dir(tag);
            let (root, config, state) = (d.0.join("root"), d.0.join("config"), d.0.join("st"));
            std::fs::create_dir(&root).unwrap();
            for p in [&config, &state] {
                crate::config::ensure_private_dir(p).unwrap();
            }
            let host = Identity::load_or_create(&config).unwrap();
            let lan_guest = Identity::generate().unwrap();
            Trust::load(&config)
                .unwrap()
                .add(TrustEntry {
                    key: lan_guest.id(),
                    public: lan_guest.public.clone(),
                    role: Role::Guest,
                    name: Name::new("laptop").unwrap(),
                    added_unix: 1,
                })
                .unwrap();
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let listen = free.local_addr().unwrap();
            drop(free);
            let (bus, _wake) = UiBus::new(Role::Host);
            let (ctl, ctl_rx) = bounded(4);
            let (cmds, cmd_rx) = bounded(4);
            let mut cfg = HostCfg::new(root, config, state);
            cfg.listen = listen;
            cfg.advertise = false;
            cfg.ctl = Some(ctl_rx);
            cfg.front = front();
            let b = bus.clone();
            let serving = thread::spawn(move || run(cfg, b, cmd_rx));
            Running {
                _d: d,
                bus,
                cmds,
                ctl,
                serving: Some(serving),
                host,
                lan_guest,
                listen,
            }
        }

        fn peers(&self) -> usize {
            self.bus.read().peers.len()
        }

        // the lan guest dials with its stored key and is past its hello
        fn lan_session(&self) -> Session {
            let hello = HsHello {
                proto: PROTO,
                role: Role::Guest,
                name: Name::new("laptop").unwrap(),
                verify: false,
            };
            let dialer = TcpDialer(self.listen);
            let until = Instant::now() + Duration::from_secs(10);
            let sess = loop {
                match dialer.dial(
                    &self.lan_guest,
                    Dial::Resume(self.host.public.clone()),
                    &hello,
                ) {
                    Ok(s) => break s,
                    Err(e) => {
                        assert!(Instant::now() < until, "the lan host never answered: {e:?}");
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            };
            greet(&sess);
            loop {
                match sess.inbox.recv_timeout(Duration::from_secs(5)) {
                    Ok(In::Msg(Msg::Welcome(_))) => return sess,
                    Ok(In::Closed(why)) => panic!("the lan session closed: {why:?}"),
                    Ok(_) => {}
                    Err(_) => panic!("no welcome from the lan host"),
                }
            }
        }

        fn stop(mut self) {
            self.cmds.send(UiCmd::Quit).unwrap();
            self.serving.take().unwrap().join().unwrap().unwrap();
        }
    }

    #[test]
    fn a_mount_on_the_hosting_machine_attaches_at_once_and_is_written_nowhere() {
        let run = Running::start("own-mount", || Front::Lan);
        drop(run.lan_session());
        let hello = HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: Name::new("me").unwrap(),
            verify: false,
        };
        let both: Vec<Session> = (0..2)
            .map(|_| {
                let s = TcpDialer(run.listen)
                    .dial(&run.host, Dial::Pair, &hello)
                    .unwrap();
                assert!(s.own);
                greet(&s);
                s
            })
            .collect();
        eventually("both mounts to attach", || {
            let s = run.bus.read();
            s.peers
                .iter()
                .filter(|p| p.fpr == run.host.id().fpr())
                .count()
                == 2
        });
        assert!(both.iter().all(answers));
        assert_eq!(run.bus.read().pairing, None, "no prompt on the host");
        let config = run._d.0.join("config");
        assert!(
            Trust::load(&config).unwrap().get(&run.host.id()).is_none(),
            "nothing is trusted for it"
        );

        // a stranger under the same name is asked about
        let other = Identity::generate().unwrap();
        let s = TcpDialer(run.listen)
            .dial(&other, Dial::Pair, &hello)
            .unwrap();
        assert!(!s.own);
        eventually("the prompt for the stranger", || {
            run.bus.read().pairing.is_some()
        });

        let id = run
            .bus
            .read()
            .peers
            .iter()
            .find(|p| p.fpr == run.host.id().fpr())
            .map(|p| p.id)
            .unwrap();
        run.cmds.send(UiCmd::Revoke(id)).unwrap();
        assert!(both.iter().all(closed));
        assert!(Trust::load(&config).unwrap().get(&run.host.id()).is_none());
        run.stop();
    }

    #[test]
    fn an_accepted_pairing_is_marked_until_the_guest_confirms() {
        let r = rig();
        let (me, guest) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let mut host = Host::new(&r.engine, Some(r.trust.clone()), None);
        let (g, h) = pair_between(&me, &guest);
        host.incoming(Incoming::Pairing(h));
        let id = r.bus.read().pairing.as_ref().map(|p| p.peer).unwrap();
        assert_ne!(r.bus.read().accepted, Some(id));
        host.command(UiCmd::Accept(id, None));
        let s = r.bus.read();
        assert_eq!(s.accepted, Some(id));
        assert!(s.pairing.is_some(), "the code is still compared");
        assert!(crate::tui::pending::list(&s).is_empty());
        drop(g);
    }

    #[test]
    fn a_running_lan_host_takes_a_relay_front_serves_both_and_drops_only_the_relay_on_offline() {
        let run = Running::start("online-both", || Front::Lan);
        let lan = run.lan_session();
        eventually("the lan guest to show", || run.peers() == 1);

        let sandbox = Identity::generate().unwrap();
        let feed = Feed::new(&sandbox);
        ask(&run.ctl, |reply| HostCtl::GoOnline {
            front: feed.front(),
            reply,
        })
        .unwrap();
        let relay = feed.arrive(&run.host, &sandbox);
        eventually("both guests to be attached", || run.peers() == 2);
        assert!(answers(&lan), "the lan guest must stay connected");

        let e = ask(&run.ctl, |reply| HostCtl::GoOnline {
            front: Feed::new(&sandbox).front(),
            reply,
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);

        ask(&run.ctl, |reply| HostCtl::GoOffline { reply }).unwrap();
        assert!(closed(&relay), "the relay session must end with its front");
        eventually("only the lan guest to remain", || run.peers() == 1);
        assert!(answers(&lan), "the lan guest outlives the relay front");
        let e = ask(&run.ctl, |reply| HostCtl::GoOffline { reply }).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotConnected);

        let again = Feed::new(&sandbox);
        ask(&run.ctl, |reply| HostCtl::GoOnline {
            front: again.front(),
            reply,
        })
        .unwrap();
        let back = again.arrive(&run.host, &sandbox);
        eventually("the relay guest to attach after going online again", || {
            run.peers() == 2
        });
        assert!(answers(&lan));
        drop(back);
        run.stop();
    }

    #[test]
    fn a_relay_front_stopped_before_the_host_took_it_is_refused_and_attaches_nothing() {
        let run = Running::start("online-late-front", || Front::Lan);
        let sandbox = Identity::generate().unwrap();
        let dead = Feed::new(&sandbox);
        dead.admit.halt();
        let e = ask(&run.ctl, |reply| HostCtl::GoOnline {
            front: dead.front(),
            reply,
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        let e = ask(&run.ctl, |reply| HostCtl::GoOffline { reply }).unwrap_err();
        assert_eq!(
            e.kind(),
            io::ErrorKind::NotConnected,
            "nothing was attached"
        );

        let live = Feed::new(&sandbox);
        ask(&run.ctl, |reply| HostCtl::GoOnline {
            front: live.front(),
            reply,
        })
        .unwrap();
        ask(&run.ctl, |reply| HostCtl::GoOffline { reply }).unwrap();
        run.stop();
    }

    #[test]
    fn a_relay_revoke_ends_the_relay_session_of_a_key_and_leaves_its_lan_session() {
        let run = Running::start("online-revoke-shared-key", || Front::Lan);
        let lan = run.lan_session();
        let shared = &run.lan_guest;
        let feed = Feed::new(shared);
        ask(&run.ctl, |reply| HostCtl::GoOnline {
            front: feed.front(),
            reply,
        })
        .unwrap();
        let relay = feed.arrive(&run.host, shared);
        eventually("both sessions of the key to attach", || run.peers() == 2);
        feed.revokes.send(shared.id()).unwrap();
        assert!(
            closed(&relay),
            "the relay session ends on the server's revoke"
        );
        assert!(
            answers(&lan),
            "the lan session keeps the trust given on this host"
        );
        run.stop();
    }

    #[test]
    fn a_host_started_with_both_fronts_merges_sessions_from_each() {
        let sandbox = Identity::generate().unwrap();
        let feed = Feed::new(&sandbox);
        let run = Running::start("online-start-both", || Front::Both(feed.front()));
        let relay = feed.arrive(&run.host, &sandbox);
        eventually("the relay guest to attach", || run.peers() == 1);
        let lan = run.lan_session();
        eventually("the lan guest to attach beside it", || run.peers() == 2);
        assert!(answers(&lan));
        ask(&run.ctl, |reply| HostCtl::GoOffline { reply }).unwrap();
        assert!(closed(&relay));
        eventually("the lan guest to remain alone", || run.peers() == 1);
        assert!(answers(&lan));
        run.stop();
    }

    #[test]
    fn a_relay_only_host_cannot_go_offline_and_a_relay_that_vanishes_leaves_the_lan_host_up() {
        let sandbox = Identity::generate().unwrap();
        let feed = Feed::new(&sandbox);
        let (ctl_tx, ctl_rx) = bounded(4);
        let (cmds, cmd_rx) = bounded(4);
        let d = dir("online-relay-only");
        let (root, config, state) = (d.0.join("root"), d.0.join("config"), d.0.join("st"));
        std::fs::create_dir(&root).unwrap();
        for p in [&config, &state] {
            crate::config::ensure_private_dir(p).unwrap();
        }
        let (bus, _wake) = UiBus::new(Role::Host);
        let mut cfg = HostCfg::new(root, config, state);
        cfg.ctl = Some(ctl_rx);
        cfg.front = Front::Cloud(feed.front());
        let b = bus.clone();
        let serving = thread::spawn(move || run(cfg, b, cmd_rx));
        let e = ask(&ctl_tx, |reply| HostCtl::GoOffline { reply }).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        drop(feed);
        serving.join().unwrap().unwrap();
        drop(cmds);
    }

    #[test]
    fn a_lan_host_whose_relay_channel_vanishes_keeps_serving_its_lan_guest() {
        let sandbox = Identity::generate().unwrap();
        let feed = Feed::new(&sandbox);
        let run = Running::start("online-vanish", || Front::Both(feed.front()));
        let lan = run.lan_session();
        eventually("the lan guest to attach", || run.peers() == 1);
        let relay = feed.arrive(&run.host, &sandbox);
        eventually("the relay guest to attach", || run.peers() == 2);
        drop(feed);
        assert!(closed(&relay), "the relay session ends with its front");
        eventually("the lan guest to remain", || run.peers() == 1);
        assert!(answers(&lan));
        let e = ask(&run.ctl, |reply| HostCtl::GoOffline { reply }).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotConnected);
        run.stop();
    }

    // the host loop's own state, driven directly
    struct Rig {
        engine: Engine,
        trust: Arc<Trust>,
        bus: Arc<UiBus>,
        dir: TmpDir,
        _t: engine::tests::Tmp,
    }

    fn rig() -> Rig {
        let t = engine::tests::tmp();
        let (bus, _wake) = UiBus::new(Role::Host);
        let engine = Engine::start(EngineCfg {
            ui: Some(bus.clone()),
            ..engine::tests::cfg(&t, None)
        })
        .unwrap();
        let dir = TmpDir::new();
        let trust = Arc::new(Trust::load(&dir.0).unwrap());
        Rig {
            engine,
            trust,
            bus,
            dir,
            _t: t,
        }
    }

    fn pair_trusted(r: &Rig, host: &Identity, guest: &Identity, name: &str) -> (Session, Incoming) {
        let entry = TrustEntry {
            key: guest.id(),
            public: guest.public.clone(),
            role: Role::Guest,
            name: Name::new(name).unwrap(),
            added_unix: 1,
        };
        r.trust.add(entry.clone()).unwrap();
        let (g, h) = pair_between(host, guest);
        (g, Incoming::Known(h, entry))
    }

    fn attached(e: &Engine, key: PeerKey) -> engine::GuestInfo {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(g) = e.guests().into_iter().find(|g| g.key == key) {
                return g;
            }
            assert!(Instant::now() < until, "the guest never attached");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn gone(e: &Engine, key: PeerKey) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while e.guests().iter().any(|g| g.key == key) {
            if Instant::now() > until {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn call(
        host: &mut Host<'_>,
        make: impl FnOnce(Sender<io::Result<()>>) -> HostCtl,
    ) -> (Option<RelayRx>, io::Result<()>) {
        let (reply, rx) = bounded(1);
        let next = host.ctl(make(reply));
        (next, rx.recv().unwrap())
    }

    fn online(host: &mut Host<'_>, feed: &Feed) -> io::Result<()> {
        let (next, r) = call(host, |reply| HostCtl::GoOnline {
            front: feed.front(),
            reply,
        });
        assert_eq!(
            next.is_some(),
            r.is_ok(),
            "the loop reads the new front only when it was taken"
        );
        r
    }

    fn offline(host: &mut Host<'_>) -> io::Result<()> {
        let (next, r) = call(host, |reply| HostCtl::GoOffline { reply });
        assert_eq!(next.is_some(), r.is_ok());
        r
    }

    #[test]
    fn going_offline_refuses_a_relay_session_that_is_still_queued_and_online_again_admits_it() {
        let r = rig();
        let (host_id, sandbox) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let mut host = Host::new(&r.engine, Some(r.trust.clone()), None);
        let feed = Feed::new(&sandbox);

        let (g, h) = pair_between(&host_id, &sandbox);
        let who = feed.admit.admitted(&sandbox.id()).unwrap();
        host.incoming(Incoming::Admitted(h, who));
        assert!(
            closed(&g),
            "a relay session is refused while the host has no relay front"
        );

        online(&mut host, &feed).unwrap();
        let (g, h) = pair_between(&host_id, &sandbox);
        let who = feed.admit.admitted(&sandbox.id()).unwrap();
        host.incoming(Incoming::Admitted(h, who));
        greet(&g);
        attached(&r.engine, sandbox.id());

        offline(&mut host).unwrap();
        assert!(host.relay.is_none() && host.trust.is_some());
        assert!(gone(&r.engine, sandbox.id()));
        assert_eq!(
            offline(&mut host).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(
            online(&mut host, &feed)
                .and_then(|()| online(&mut host, &feed))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_host_with_no_lan_front_refuses_to_go_offline() {
        let r = rig();
        let sandbox = Identity::generate().unwrap();
        let mut host = Host::new(&r.engine, None, None);
        let feed = Feed::new(&sandbox);
        online(&mut host, &feed).unwrap();
        assert_eq!(
            offline(&mut host).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert!(host.relay.is_some());
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn revoking_a_guest_reaches_the_lan_trust_and_the_relay_approvals() {
        let r = rig();
        let host_id = Identity::generate().unwrap();
        let both = Identity::generate().unwrap();
        let mut host = Host::new(&r.engine, Some(r.trust.clone()), None);
        let feed = Feed::new(&both);
        online(&mut host, &feed).unwrap();

        let (lan, known) = pair_trusted(&r, &host_id, &both, "laptop");
        host.incoming(known);
        greet(&lan);
        let id = attached(&r.engine, both.id()).id;
        host.command(UiCmd::Revoke(id));
        assert!(closed(&lan));
        assert!(
            r.trust.get(&both.id()).is_none(),
            "the lan trust entry is forgotten"
        );
        assert!(
            matches!(
                feed.admit.approvals().standing(&both.id()),
                Standing::Denied(_)
            ),
            "the relay approval is denied too"
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn forgetting_a_machine_in_both_stores_counts_it_once_and_clears_both() {
        let r = rig();
        let host_id = Identity::generate().unwrap();
        let both = Identity::generate().unwrap();
        let mut host = Host::new(&r.engine, Some(r.trust.clone()), None);
        let feed = Feed::new(&both);
        online(&mut host, &feed).unwrap();
        let _ = pair_trusted(&r, &host_id, &both, "laptop");

        let (reply, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: both.id().fpr_hex()[..8].to_owned(),
            reply,
        });
        assert_eq!(rx.recv().unwrap().unwrap(), 1);
        assert!(r.trust.get(&both.id()).is_none());
        assert!(matches!(
            feed.admit.approvals().standing(&both.id()),
            Standing::Denied(_)
        ));

        let (reply, rx) = bounded(1);
        host.ctl(HostCtl::Forget {
            selector: "laptop".into(),
            reply,
        });
        assert_eq!(rx.recv().unwrap().unwrap(), 0, "nothing is left to forget");
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn a_relay_guest_is_not_a_member_of_the_lan_hub() {
        let r = rig();
        let host_id = Identity::generate().unwrap();
        let sandbox = Identity::generate().unwrap();
        let _ = r.engine.core().lan.set(LanHub::new(host_id.id(), true));
        let mut host = Host::new(&r.engine, Some(r.trust.clone()), None);
        let feed = Feed::new(&sandbox);
        online(&mut host, &feed).unwrap();
        let (g, h) = pair_between(&host_id, &sandbox);
        let who = feed.admit.admitted(&sandbox.id()).unwrap();
        host.incoming(Incoming::Admitted(h, who));
        greet(&g);
        attached(&r.engine, sandbox.id());
        g.link
            .send(Msg::Signal(crate::proto::peer::Signal::Close {
                session: [1; 16],
            }))
            .unwrap();
        assert!(
            closed(&g),
            "a relay session may not signal through the lan hub"
        );
        drop(host);
        r.engine.stop().unwrap();
    }

    #[test]
    fn the_console_says_why_a_signed_out_host_cannot_go_online() {
        let r = rig();
        let mut host = Host::new(&r.engine, Some(r.trust.clone()), None);
        let (cx, _crx) = bounded(4);
        let identity = Arc::new(Identity::load_or_create(&r.dir.0).unwrap());
        host.uplink = Some(Arc::new(crate::cloud::uplink::Uplink::new(UplinkCfg {
            dirs: Dirs::under(&r.dir.0),
            root: r.dir.0.join("web"),
            project: Name::new("web").unwrap(),
            identity,
            approvals: Arc::new(Approvals::load(&r.dir.0).unwrap()),
            vouch: Vouch::Ask,
            bus: r.bus.clone(),
            host: cx,
        })));
        host.command(UiCmd::GoOnline);
        eventually("the alert about the missing login", || {
            r.bus
                .read()
                .alerts
                .iter()
                .any(|a| a.contains("cannot go online") && a.contains("proj login"))
        });
        host.uplink = None;
        host.command(UiCmd::GoOffline);
        assert!(
            r.bus
                .read()
                .alerts
                .iter()
                .any(|a| a.contains("only through the cloud"))
        );
        drop(host);
        r.engine.stop().unwrap();
    }
}
