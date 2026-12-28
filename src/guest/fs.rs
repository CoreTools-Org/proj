use super::cache::{BlobCache, BlobRef, Pin, WAIT, lock, pread_full, pwrite_all};
#[cfg(target_os = "macos")]
use super::coherence::{self, BackendKind};
use super::fsops;
use super::fuse::{
    BackgroundSession, BackingId, BsdFileFlags, CopyFileRangeFlags, Errno, FileAttr, FileHandle,
    FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, LockOwner,
    Notifier, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    Request, TimeOrNow, WriteFlags,
};
#[cfg(target_os = "linux")]
use super::fuse::{Config, MountOption, Session, SessionACL};
use super::gitindex::{self, Shown};
use super::inject::Act;
#[cfg(target_os = "macos")]
use super::inject::HeldOpen;
#[cfg(unix)]
use super::inject::Injector;
#[cfg(target_os = "macos")]
use super::names::LOOKED;
use super::prefetch::{Hint, Prefetch};
use super::tree::{
    DETACHED, Effect, GDomain, GNode, GTree, NodeId, ROOT, Refuse, Renaming, Seat, Special, Spoken,
    Standing, Stood, Synth, Vis, Word, dir_meta, domain_for_new, domain_of,
};
use super::write::{
    Attr, AttrSet, DeleteSlot, Flushed, Job, Landing, LostMove, NoticeFn, OpenW, Queued, REFUSED,
    Refusal, Removal, RenameReq, Renamed, Seen, SentFor, Unlink, Was, Writer, attr_expect,
    dest_expect, node_expect, numbered_anew,
};
use crate::host::gitguard::{self, Guard};
use crate::ignore::rules::{Class, Rules};
use crate::index::tree::StatKey;
use crate::proto::{
    Change, DEPTH_MAX, Expect, FILE_MAX, Hash32, INLINE_MAX, Kind, LinkTarget, Meta, Mk, Name,
    Notice, NoticeKind, PathError, RelPath, Seq, TEXT_MAX, VerKey, Version,
};
use crate::sys;
use crate::sys::fd::{AsFd, BorrowedFd, OwnedFd};
use crate::sys::fs::{AtFlags, Mode, OFlags, Timespec, Timestamps, UTIME_NOW, UTIME_OMIT};
use crate::tui::GitUi;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::OsStr,
    io,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
        atomic::{
            AtomicBool, AtomicU32, AtomicU64,
            Ordering::{Relaxed, SeqCst},
        },
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(any(target_os = "linux", windows))]
pub(super) const TTL: Duration = Duration::from_secs(86_400);
// overlay files can change size behind a passthrough handle, so their attributes are kept short
pub(super) const LOCAL_TTL: Duration = Duration::from_secs(1);
// a cached handle held open this long sees a host edit even if it may be mid-read
const SHOW_LAG: Duration = Duration::from_secs(1);
// the same for a file of one request, counted from its open, when someone else waits to open the edit
const READ_LAG: Duration = Duration::from_millis(300);
const INJ_FH: u64 = 0;
// a macos volume shares one handle between all who have a file open, so waiting for them to let go gains nothing
const PARKS: bool = !cfg!(target_os = "macos");
pub(super) const IO_MAX: u32 = 1 << 20;
const BACKGROUND_MAX: u16 = 64;
// what the host tells along with an answer is here by then
const TOLD_BY: Duration = Duration::from_secs(1);
const STALE_TRIES: u32 = 100;
const STALE_STEP: Duration = Duration::from_millis(10);
// a tree writer that bypasses `tree_write` does not ring, so a wait re-checks at least this often
const STALE_BEAT: Duration = Duration::from_millis(50);
// how long the host's word of a newer version is given before it is asked for one
const ASK_AFTER: Duration = Duration::from_millis(100);
const RESOLVE_TRIES: u32 = 4;
// looks at a name on the host that a change here overtook, before it is left for the next link
const LOOK_TRIES: u32 = 16;
const STRAYED_AT_ONCE: usize = 8;
const STRAYS_MAX: usize = 256;
const VIEW_MAX: u64 = 256 << 20;
const EAGER_GIT_MAX: u64 = 64 << 10;
const GIT_HEAD: u32 = 64 << 10;
const EAGER_TRIES: usize = 4;
const VIEWS_MAX: usize = 64;
// guard verdicts on .git files kept per version and path
const VERDICTS_MAX: usize = 4096;
// a cold open blocks its worker for a round trip, so there are enough of them for a burst of opens; each holds
// a large read buffer, so a small machine runs fewer
#[cfg(target_os = "linux")]
const WORKERS_MIN: usize = 8;
#[cfg(target_os = "linux")]
const WORKERS_MAX: usize = 32;
#[cfg(target_os = "linux")]
fn workers() -> usize {
    std::thread::available_parallelism()
        .map_or(WORKERS_MIN, |n| n.get().saturating_mul(2))
        .clamp(WORKERS_MIN, WORKERS_MAX)
}
#[cfg(target_os = "linux")]
const CAP_SYS_ADMIN: u32 = 21;
#[cfg(target_os = "linux")]
const KEEP_SIZE: i32 = libc::FALLOC_FL_KEEP_SIZE;
// the fuse protocol keeps linux's mode bits and macos has no libc name for this one
#[cfg(any(target_os = "macos", windows))]
const KEEP_SIZE: i32 = 1;
const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const NS: i64 = 1_000_000_000;
// a truncate without a handle waits this long for the write that usually follows it
const TRUNC_HOLD: Duration = Duration::from_millis(20);

type Held = (NodeId, u32, Instant);

struct Hold {
    tx: Sender<Held>,
    join: JoinHandle<()>,
}

// blocks while nothing is held, so an idle mount has no timer; on shutdown everything held is committed
fn hold_loop(core: &Core, rx: &Receiver<Held>) {
    let mut q: VecDeque<Held> = VecDeque::new();
    loop {
        let got = match q.front() {
            Some(&(_, _, due)) => rx.recv_deadline(due),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match got {
            Ok(h) => q.push_back(h),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                for (node, sid, _) in q.drain(..) {
                    let _turn = core.stage_turn(node);
                    core.fire_deferred(node, sid);
                }
                return;
            }
        }
        let now = Instant::now();
        while let Some(&(node, sid, due)) = q.front() {
            if due > now {
                break;
            }
            q.pop_front();
            let _turn = core.stage_turn(node);
            core.fire_deferred(node, sid);
        }
    }
}

// settles closes, creates, deletes and attribute changes that did not wait for the host, one answer at a time
pub fn settle_loop(core: &Core, rx: &Receiver<Job>) {
    while let Ok(job) = rx.recv() {
        if !settle_job(core, job) {
            return;
        }
    }
}

// false for the job that stops the settler
fn settle_job(core: &Core, job: Job) -> bool {
    match job {
        Job::Settle(sid) => core.settle_parked(sid),
        Job::Landed { at, set, what } => {
            let now = core.path_born(at.node, at.born);
            let sent = at.path.clone();
            core.landed(at, set, what);
            core.astray(&sent, now);
        }
        Job::Removed { unlink, what } => core.removed(unlink, what),
        Job::Recheck => {
            core.recheck();
            core.writer.landed_done();
        }
        Job::Past => core.recheck(),
        Job::Stop => return false,
    }
    true
}

#[derive(Default)]
pub struct Counters {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub commits: AtomicU64,
    pub merged: AtomicU64,
    pub refused: AtomicU64,
    pub inflight: AtomicU32,
    pub ops: [AtomicU64; OPS],
}

#[derive(Clone, Copy)]
pub enum Op {
    Lookup,
    Forget,
    Getattr,
    Setattr,
    Open,
    Read,
    Write,
    Flush,
    Release,
    Opendir,
    Readdir,
    Releasedir,
    Create,
    Mutate,
    Other,
}

pub const OPS: usize = Op::Other as usize + 1;
pub const OP_NAMES: [&str; OPS] = [
    "lookup",
    "forget",
    "getattr",
    "setattr",
    "open",
    "read",
    "write",
    "flush",
    "release",
    "opendir",
    "readdir",
    "releasedir",
    "create",
    "mutate",
    "other",
];

impl Counters {
    fn op(&self, o: Op) {
        self.ops[o as usize].fetch_add(1, Relaxed);
    }

    pub fn op_counts(&self) -> [u64; OPS] {
        std::array::from_fn(|i| self.ops[i].load(Relaxed))
    }
}

// what this session knows of the host's git claim; a LAN host never announces it, so everything stays off
#[derive(Default)]
pub struct GitView {
    // the host announced the claim and this session may edit
    writable: AtomicBool,
    state: Mutex<GitUi>,
}

impl GitView {
    // the host's claim announcement: an editor may write .git and sees the claim; a viewer only reads it
    pub fn announce(&self, editor: bool) {
        self.writable.store(editor, SeqCst);
        let mut s = lock(&self.state);
        if editor && *s == GitUi::Off {
            *s = GitUi::Free;
        }
    }

    // a new link starts with no claim held and nobody known to hold it
    pub fn relink(&self) {
        let mut s = lock(&self.state);
        if *s != GitUi::Off {
            *s = GitUi::Free;
        }
    }

    pub fn writable(&self) -> bool {
        self.writable.load(SeqCst)
    }

    pub fn ui(&self) -> GitUi {
        lock(&self.state).clone()
    }

    // the name of another session known to hold the claim
    pub fn busy(&self) -> Option<String> {
        match &*lock(&self.state) {
            GitUi::Busy(who) => Some(who.clone()),
            _ => None,
        }
    }

    // takes the host's word on who holds the claim; true when what this session knows changed
    pub fn apply(&self, n: &Notice) -> bool {
        let next = match n.kind {
            NoticeKind::GitHeld => GitUi::Held,
            NoticeKind::GitReleased => GitUi::Free,
            NoticeKind::GitClaimed if n.path.is_root() => GitUi::Busy("another session".to_owned()),
            NoticeKind::GitClaimed => GitUi::Busy(n.path.as_str().to_owned()),
            _ => return false,
        };
        let mut s = lock(&self.state);
        if *s == GitUi::Off || *s == next {
            return false;
        }
        *s = next;
        true
    }
}

// everything the fuse workers, the apply thread and the rules worker share
pub struct Core {
    pub tree: Arc<RwLock<GTree>>,
    pub cache: Arc<BlobCache>,
    pub writer: Writer,
    pub prefetch: Prefetch,
    pub rules: RwLock<Rules>,
    pub(crate) initial_rules: OnceLock<InitialRules>,
    #[cfg(unix)]
    pub inj: OnceLock<Arc<Injector>>,
    pub inval: OnceLock<Inval>,
    pub overlay: OwnedFd,
    pub uid: u32,
    pub gid: u32,
    pub ctr: Arc<Counters>,
    // effects from fuse workers; the channel only wakes the apply thread, so nothing is ever dropped
    pub kicked: Mutex<Vec<Effect>>,
    pub kick: Sender<()>,
    pub case_fold: AtomicBool,
    pub norm_fold: AtomicBool,
    pub passthrough: AtomicBool,
    pub notice: NoticeFn,
    // nodes holding an error from a commit that failed after their last close; lets write skip the tree when none do
    pub werrs: AtomicU32,
    // nodes whose staged copy is being opened, committed, truncated or dropped; one step at a time each
    pub staging_busy: Mutex<FxHashSet<NodeId>>,
    pub staging_done: Condvar,
    // guest-only files a rule change made synced while they were open; promoted at their last close
    pub promote_later: Mutex<FxHashSet<NodeId>>,
    // directories whose rule file this guest wrote: only there does a host remove of a now-ignored entry mean demote
    pub own_scopes: Mutex<FxHashSet<RelPath>>,
    // modes and times that came to a name the host has nothing at, for when it tells where that went
    pub strays: Mutex<VecDeque<Stray>>,
    // written to while a guest's own files have changed names on the disk and not yet here. taken before the tree
    pub names: RwLock<()>,
    pub git: GitView,
    #[cfg(target_os = "macos")]
    pub redrives: Mutex<Redrives>,
    // the open files are kept with what serves them
    pub(crate) served: Mutex<Weak<Served>>,
}

// a mode or time that is still to find its file
pub struct Stray {
    at: SentFor,
    set: AttrSet,
}

// opens the kernel was sent back to the path with, by file, its generation and thread, and since when: it tries ten
// times in 400 ms, and the program gets the last answer
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
pub struct Redrives(FxHashMap<((NodeId, u64), u32), Instant>);

#[cfg(any(target_os = "macos", test))]
impl Redrives {
    const LONGEST: Duration = Duration::from_millis(350);
    // by then all who began with the first have had their answer, where threads are not told apart
    const OVER: Duration = Duration::from_secs(1);

    fn again(&mut self, file: (NodeId, u64), pid: u32, now: Instant) -> bool {
        self.0
            .retain(|_, first| now.saturating_duration_since(*first) < Self::OVER);
        let first = *self.0.entry((file, pid)).or_insert(now);
        now.saturating_duration_since(first) < Self::LONGEST
    }
}

pub(crate) type InitialRules = Box<dyn Fn(&Core) + Send + Sync>;

// the turn on one node's staged copy, given back on drop
pub struct StageTurn<'a> {
    core: &'a Core,
    id: NodeId,
}

impl<'a> StageTurn<'a> {
    fn begin(core: &'a Core, id: NodeId) -> Self {
        if let Some(n) = core.t().get(id) {
            n.turn.store(true, Relaxed);
        }
        Self { core, id }
    }
}

impl Drop for StageTurn<'_> {
    fn drop(&mut self) {
        let waits = {
            let t = self.core.t();
            t.get(self.id).is_some_and(|n| {
                n.turn.store(false, Relaxed);
                n.waits_for_turn()
            })
        };
        if waits {
            let mut fx = Vec::new();
            self.core.tw().end_turn(self.id, &mut fx);
            self.core.kick(fx);
        }
        lock(&self.core.staging_busy).remove(&self.id);
        self.core.staging_done.notify_all();
    }
}

// a move sent to the host, registered until the worker has made it in the tree or given up
pub struct Moving<'a> {
    core: &'a Core,
    of: Option<NodeId>,
    no: u64,
}

impl Moving<'_> {
    // the host has answered: what it told of the old name until then, and later news is of what is there now
    fn settle(&mut self, t: &mut GTree) -> Renaming {
        let n = self.of.take().and_then(|id| t.get_mut(id));
        n.map_or(Renaming::No, |n| std::mem::take(&mut n.renaming))
    }
}

impl Drop for Moving<'_> {
    fn drop(&mut self) {
        if self.of.is_some() {
            self.settle(&mut self.core.tw());
        }
        self.core.writer.moves.end(self.no);
    }
}

impl Core {
    // `alone`: once it has its answer, nothing else has to be asked before it is made here
    pub fn begin_move(
        &self,
        of: Option<NodeId>,
        from: &RelPath,
        to: &RelPath,
        alone: bool,
    ) -> Moving<'_> {
        if let Some(id) = of
            && let Some(n) = self.tw().get_mut(id)
        {
            n.renaming = Renaming::Sent;
        }
        let no = self.writer.moves.begin(from, to, alone);
        Moving { core: self, of, no }
    }

    // called with the node's turn held before its copy may be committed; a move under way settles the name itself
    pub fn place(&self, node: NodeId, sid: u32) {
        let path = self.t().rel_path(node);
        let Some(path) = path else { return };
        let m = self.writer.moves.list();
        if !m.touches(&path) {
            drop(m);
            self.writer.place(sid, path);
        }
    }
}

fn en(e: i32) -> Errno {
    Errno::from_i32(e)
}

pub(super) fn stamps(mtime_ns: i64) -> Timestamps {
    let t = Timespec {
        tv_sec: mtime_ns.div_euclid(1_000_000_000),
        tv_nsec: mtime_ns.rem_euclid(1_000_000_000) as _,
    };
    Timestamps {
        last_access: t,
        last_modification: t,
    }
}

fn eio(e: &io::Error) -> Errno {
    en(crate::sys::errno::of_io(e))
}

fn erx(e: crate::sys::fs::Errno) -> Errno {
    en(e.raw_os_error())
}

pub fn systime(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_nanos(ns.unsigned_abs()))
            .unwrap_or(UNIX_EPOCH)
    }
}

pub fn ns_of(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX),
    }
}

fn now_ns() -> i64 {
    ns_of(SystemTime::now())
}

fn file_type(k: Kind) -> FileType {
    match k {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    }
}

fn node_type(n: &GNode) -> FileType {
    match n.special {
        Special::None => file_type(n.meta.kind),
        Special::Fifo => FileType::NamedPipe,
        Special::Socket => FileType::Socket,
    }
}

// git expects renamed refs and packs to show at once, which a cached dentry only does after the injector catches up
fn ttl_of(n: &GNode) -> Duration {
    match n.domain {
        GDomain::Local => LOCAL_TTL,
        GDomain::GitRo => Duration::ZERO,
        GDomain::Synced => synced_ttl(),
    }
}

#[cfg(any(target_os = "linux", windows))]
fn synced_ttl() -> Duration {
    TTL
}

// macfuse backends honour a synced entry's lifetime differently, so the startup self-test sets it
#[cfg(target_os = "macos")]
fn synced_ttl() -> Duration {
    coherence::synced_ttl()
}

fn meta_from_key(k: &StatKey, link: Option<LinkTarget>) -> Option<Meta> {
    let kind = sys::kind_of_mode(k.mode)?;
    Some(Meta {
        kind,
        perm: (k.mode & 0o7777) as u16,
        size: k.size,
        mtime_ns: k.mtime_ns,
        ctime_ns: k.ctime_ns,
        hash: None,
        link,
        git_ro: false,
    })
}

// a fifo or socket is named as an empty file; its node's special says what the kernel shows
fn special_meta(k: &StatKey) -> Meta {
    Meta {
        kind: Kind::File,
        perm: (k.mode & 0o7777) as u16,
        size: 0,
        mtime_ns: k.mtime_ns,
        ctime_ns: k.ctime_ns,
        hash: None,
        link: None,
        git_ro: false,
    }
}

fn name_of(os: &OsStr) -> Result<Name, Errno> {
    let s = os.to_str().ok_or(Errno::EINVAL)?;
    Name::new(s).map_err(|e| match e {
        PathError::TooLong => Errno::ENAMETOOLONG,
        PathError::Reserved => Errno::EPERM,
        _ => Errno::EINVAL,
    })
}

// an overlay hard link is reached through the name it was looked up by, not the node's own
fn name_path(t: &GTree, id: NodeId, n: &GNode, parent: NodeId, name: &str) -> Option<RelPath> {
    if n.domain == GDomain::Local && (n.parent != parent || n.name.as_str() != name) {
        return t.rel_path(parent)?.join(&Name::new(name).ok()?).ok();
    }
    t.rel_path(id)
}

fn refuse_errno(r: Refuse) -> Errno {
    match r {
        Refuse::ReadOnly => Errno::EROFS,
        Refuse::Invalid => Errno::EPERM,
    }
}

fn timespec(t: Option<TimeOrNow>) -> Timespec {
    match t {
        None => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        Some(TimeOrNow::Now) => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_NOW,
        },
        Some(TimeOrNow::SpecificTime(s)) => {
            let ns = ns_of(s);
            Timespec {
                tv_sec: ns.div_euclid(NS) as _,
                tv_nsec: ns.rem_euclid(NS) as _,
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn has_cap_sys_admin() -> bool {
    let Ok(s) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    s.lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .is_some_and(|c| c & (1 << CAP_SYS_ADMIN) != 0)
}

fn remove_at(dir: BorrowedFd<'_>, name: &str, depth: usize) {
    match crate::sys::fs::unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) | Err(crate::sys::fs::Errno::NOENT) => return,
        Err(crate::sys::fs::Errno::ISDIR | crate::sys::fs::Errno::PERM) if depth < DEPTH_MAX => {}
        Err(_) => return,
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if let Ok(sub) = crate::sys::fs::openat(dir, name, flags, Mode::empty()) {
        let mut ents = Vec::new();
        if sys::read_dir_plus(sub.as_fd(), &mut ents).is_ok() {
            for e in &ents {
                remove_at(sub.as_fd(), e.name.as_str(), depth + 1);
            }
        }
    }
    let _ = crate::sys::fs::unlinkat(dir, name, AtFlags::REMOVEDIR);
}

// into a directory that is there already goes what is in the one that moves. only this guest has these files, so what
// else has the name is not replaced: it goes where the one that moves was
fn move_entry(sd: BorrowedFd<'_>, from: &str, dd: BorrowedFd<'_>, to: &str, depth: usize) {
    use crate::sys::fs::{RenameFlags, openat, renameat, renameat_with};
    let file = |up, name| sys::stat_key_at(up, name).ok().map(|k| (k.dev, k.ino));
    let there = file(dd, to);
    // another spelling of a name can find the entry itself
    if there.is_none() || there == file(sd, from) {
        let _ = renameat(sd, from, dd, to);
        return;
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = |up: BorrowedFd<'_>, name| {
        let there = depth < DEPTH_MAX;
        there.then(|| openat(up, name, flags, Mode::empty()).ok())?
    };
    let (Some(src), Some(dst)) = (dir(sd, from), dir(dd, to)) else {
        let aside = format!("{}aside", crate::proto::path::TMP_PREFIX);
        if renameat_with(dd, to, sd, &aside, RenameFlags::NOREPLACE).is_ok() {
            let went = renameat(sd, from, dd, to).is_ok();
            let (up, name) = if went { (sd, from) } else { (dd, to) };
            let _ = renameat(sd, &aside, up, name);
        }
        return;
    };
    let mut ents = Vec::new();
    let _ = sys::read_dir_plus(src.as_fd(), &mut ents);
    for e in &ents {
        let name = e.name.as_str();
        move_entry(src.as_fd(), name, dst.as_fd(), name, depth + 1);
    }
    drop(src);
    let _ = crate::sys::fs::unlinkat(sd, from, AtFlags::REMOVEDIR);
}

// rung once per tree write; a waiter reads the epoch before it checks the tree, so a write in between is never missed
struct TreeBell {
    epoch: AtomicU64,
    waiters: AtomicU32,
    gate: Mutex<()>,
    cv: Condvar,
}

static TREE_BELL: TreeBell = TreeBell::new();

impl TreeBell {
    const fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
            gate: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(SeqCst)
    }

    fn ring(&self) {
        self.epoch.fetch_add(1, SeqCst);
        if self.waiters.load(SeqCst) > 0 {
            // a waiter between its epoch check and its wait holds the gate, so the notify cannot slip past it
            drop(lock(&self.gate));
            self.cv.notify_all();
        }
    }

    // returns once the epoch has moved past `seen`, or at `until`
    fn wait_past(&self, seen: u64, until: Instant) {
        self.waiters.fetch_add(1, SeqCst);
        let mut g = lock(&self.gate);
        while self.epoch.load(SeqCst) == seen {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = self
                .cv
                .wait_timeout(g, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(g);
        self.waiters.fetch_sub(1, SeqCst);
    }
}

// a write guard on a guest tree that rings the bell when it is released
pub struct TreeWrite<'a>(RwLockWriteGuard<'a, GTree>);

impl Deref for TreeWrite<'_> {
    type Target = GTree;
    fn deref(&self) -> &GTree {
        &self.0
    }
}

impl DerefMut for TreeWrite<'_> {
    fn deref_mut(&mut self) -> &mut GTree {
        &mut self.0
    }
}

impl Drop for TreeWrite<'_> {
    fn drop(&mut self) {
        TREE_BELL.ring();
    }
}

pub(super) fn tree_write(tree: &RwLock<GTree>) -> TreeWrite<'_> {
    TreeWrite(tree.write().unwrap_or_else(|e| e.into_inner()))
}

// waits for the next tree write, at most one beat; callers hold no tree lock and re-check their condition after
fn tree_wait(seen: u64, until: Instant) {
    TREE_BELL.wait_past(seen, until.min(Instant::now() + STALE_BEAT));
}

// true once the node moved on, learned a hash or is gone; false if none of that happens by the deadline
fn await_ver_change(tree: &RwLock<GTree>, id: NodeId, ver: Seq, deadline: Instant) -> bool {
    let until = deadline.min(Instant::now() + STALE_STEP * STALE_TRIES);
    loop {
        let seen = TREE_BELL.epoch();
        {
            let t = tree.read().unwrap_or_else(|e| e.into_inner());
            match t.get(id) {
                Some(n) if n.latest().1 == ver && n.meta.hash.is_none() && n.attached() => {}
                _ => return true,
            }
        }
        if Instant::now() >= until {
            return false;
        }
        tree_wait(seen, until);
    }
}

// the tree learns a resolved hash only while the node still holds the host entry that was asked about
fn resolve_node(
    tree: &RwLock<GTree>,
    id: NodeId,
    deadline: Instant,
    ask: impl Fn(&RelPath, Seq) -> bool,
    mut resolve: impl FnMut(&RelPath, VerKey, bool, Instant) -> Result<Version, i32>,
) -> Result<Version, Errno> {
    for _ in 0..RESOLVE_TRIES {
        let (path, key) = {
            let t = tree.read().unwrap_or_else(|e| e.into_inner());
            let n = t.get(id).ok_or(Errno::ENOENT)?;
            if n.meta.kind != Kind::File {
                return Err(Errno::EINVAL);
            }
            if let Some(v) = n.meta.version() {
                return Ok(v);
            }
            if n.domain == GDomain::Local || n.ver == 0 {
                return Err(Errno::ENOENT);
            }
            // the host has another by now, and what is shown here has no hash to be fetched by
            if n.held.is_some() {
                return Err(Errno::ESTALE);
            }
            let key = n.ver_key(t.index_id()).ok_or(Errno::EIO)?;
            (t.rel_path(id).ok_or(Errno::ESTALE)?, key)
        };
        match resolve(&path, key, key.size <= INLINE_MAX as u64, deadline) {
            Ok(v) => {
                let mut t = tree_write(tree);
                if t.learn_hash(id, key.ver, v.hash) {
                    return Ok(v);
                }
                let same = t
                    .get(id)
                    .is_some_and(|n| n.ver == key.ver && n.meta.size == key.size);
                if same {
                    return Ok(v);
                }
            }
            Err(crate::sys::errno::ESTALE) => {
                let soon = deadline.min(Instant::now() + ASK_AFTER);
                if !await_ver_change(tree, id, key.ver, soon)
                    && !ask(&path, key.ver)
                    && !await_ver_change(tree, id, key.ver, deadline)
                {
                    return Err(Errno::ESTALE);
                }
            }
            Err(e) => return Err(en(e)),
        }
    }
    Err(Errno::ESTALE)
}

impl Core {
    // a file the host has not hashed yet is resolved first, so no caller acts on an unknown hash
    pub fn version_of(&self, id: NodeId, deadline: Instant) -> Result<Version, Errno> {
        let ask = |p: &RelPath, ver| self.ask_anew(id, p, ver);
        resolve_node(&self.tree, id, deadline, ask, |p, key, inline, d| {
            self.cache.resolve(p, key, inline, d)
        })
    }

    // the host says nothing to a guest of its own changes, so word of the file before one that is heard after its answer
    // would stand for good: what the host has there now is asked for
    fn ask_anew(&self, id: NodeId, path: &RelPath, ver: Seq) -> bool {
        let Seen::File(meta) = self.writer.look_now(path) else {
            return false;
        };
        let mut fx = Vec::new();
        {
            let mut t = self.tw();
            let same = t.resolve(path) == Some(id)
                && t.get(id)
                    .is_some_and(|n| n.latest().1 == ver && n.is_pending());
            if !same {
                return true;
            }
            let path = path.clone();
            t.apply(&Change::Upsert { path, meta, ver }, &mut fx);
        }
        self.kick(fx);
        true
    }

    // None only for a file this guest made and the host has not reported: it has no host content to name
    pub fn version_or_new(&self, id: NodeId, deadline: Instant) -> Result<Option<Version>, Errno> {
        let new = self
            .t()
            .get(id)
            .is_some_and(|n| n.meta.hash.is_none() && (n.ver == 0 || n.domain == GDomain::Local));
        if new {
            return Ok(None);
        }
        self.version_of(id, deadline).map(Some)
    }

    // a failed page cache read reaches the reader as EIO, so a small cold file is fetched before its open answers
    pub fn fetch_for_open(
        &self,
        id: NodeId,
        ver: Version,
        path: &RelPath,
        most: u64,
    ) -> Result<(Version, RelPath), Errno> {
        let start = Instant::now();
        let (mut v, mut at) = (ver, path.clone());
        while v.size > 0 && v.size <= most {
            let deadline = start + WAIT + Duration::from_millis(v.size >> 12);
            match self.cache.fetch_whole(&v.hash, &at, v.size, deadline) {
                Ok(_) => break,
                Err(crate::sys::errno::ESTALE) if Instant::now() < deadline => {
                    (v, at) = self.replaced(id, v, deadline).ok_or(Errno::ESTALE)?;
                }
                Err(e) => return Err(en(e)),
            }
        }
        Ok((v, at))
    }

    // the injector's own create, counted as looked up from then on so that nothing takes its number before the answer
    fn complete_create(&self, parent: NodeId, name: &Name, kind: Kind) -> Option<NodeId> {
        let id = {
            let mut t = self.tw();
            let of = t.child(parent, name.as_str()).and_then(|id| t.get(id));
            of.filter(|n| n.meta.kind == kind)?;
            let id = t.complete_create(parent, name.as_str())?;
            t.add_lookup(id);
            t.note(id);
            id
        };
        #[cfg(target_os = "macos")]
        LOOKED.settle(parent, name.as_str());
        Some(id)
    }

    // the kernel has yet to answer the injector for this entry, and with that answer goes back to the host's size
    fn appearing(&self, id: NodeId) -> bool {
        cfg!(target_os = "linux")
            && self.t().get(id).is_some_and(|n| {
                (n.making || n.vis == Vis::PendingCreate) && n.meta.kind == Kind::File
            })
    }

    fn await_made(&self, id: NodeId, until: Instant) {
        loop {
            let seen = TREE_BELL.epoch();
            if !self.appearing(id) || Instant::now() >= until {
                return;
            }
            tree_wait(seen, until);
        }
    }

    // macfuse forgets a file's pages when it is emptied, which the injector does to show the host's. a program that
    // empties it to save it cannot be told from that, so it gets its file after
    #[cfg(target_os = "macos")]
    fn await_zeroed(&self, id: NodeId) {
        let until = Instant::now() + SHOW_LAG;
        while self.inj.get().is_some_and(|i| i.zeroing(id)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // whether the kernel finds another file by going back to the name this one had, which is then shown to it first.
    // false once it asked too often to do that again, and None where there is no other
    #[cfg(target_os = "macos")]
    fn redrive(&self, id: NodeId, pid: u32) -> Option<bool> {
        let (due, born) = {
            let t = self.t();
            let n = t.get(id).filter(|_| t.was_replaced(id))?;
            (t.due_move(id), n.r#gen)
        };
        match (due, self.inj.get()) {
            (Some(m), Some(i)) => i.hurry_move(m),
            _ => self.kept_name(id),
        }
        coherence::native_module().then(|| self.redrive_soon((id, born), pid))
    }

    // the kernel still finds a replaced file by its name, so what that shows is looked at
    #[cfg(target_os = "macos")]
    fn kept_name(&self, id: NodeId) {
        let at = {
            let t = self.t();
            let now = t.taken_by(id).and_then(|n| t.get(n));
            now.map(|n| (n.parent, n.name.clone()))
        };
        if let (Some((parent, name)), Some(i)) = (at, self.inj.get()) {
            i.forgets(parent, &name);
        }
    }

    #[cfg(target_os = "macos")]
    fn redrive_soon(&self, file: (NodeId, u64), pid: u32) -> bool {
        coherence::native_module() && lock(&self.redrives).again(file, pid, Instant::now())
    }

    // what is known of a guest's own file that lost its name to another just now, as a disk tells of one that is gone:
    // macos asks before it opens a file, and a program would hear that there is none
    fn last_attr(&self, id: NodeId) -> Option<(FileAttr, Duration)> {
        let t = self.t();
        let n = t.get(id).filter(|_| t.was_replaced(id))?;
        Some((self.attr(id, n), Duration::ZERO))
    }

    // returns once the kernel shows the file as the host last had it, or at the deadline
    fn await_shown(&self, id: NodeId, until: Instant) {
        let mut asked = false;
        loop {
            let seen = TREE_BELL.epoch();
            let (moving, sized) = self
                .t()
                .get(id)
                .filter(|n| n.attached() && n.domain == GDomain::Synced && n.staging.is_none())
                .map_or((false, None), |n| {
                    let moving = n.kernel_ver() != n.meta.version();
                    (moving, n.size_pending.then_some(n.size_gen))
                });
            let moving = moving || self.inval.get().is_some_and(|k| k.switching(id));
            if !moving && sized.is_none() || Instant::now() >= until {
                return;
            }
            #[cfg(target_os = "linux")]
            if !moving
                && super::inject::SIZES_FROM_ATTRS.load(Relaxed)
                && let Some(gen_) = sized
            {
                self.learn_size(id, gen_);
                continue;
            }
            if !std::mem::replace(&mut asked, true) {
                self.kick(vec![Effect::Reshow(id)]);
                #[cfg(target_os = "linux")]
                if sized.is_some()
                    && let Some(i) = self.inj.get()
                {
                    i.hurry(id);
                }
            }
            tree_wait(seen, until);
        }
    }

    // linux marks new attributes valid just before it writes the size, so whoever asks at that instant gets the old one:
    // the size is asked for here, while every open of the file still waits
    #[cfg(target_os = "linux")]
    fn learn_size(&self, id: NodeId, gen_: u32) {
        let path = self.t().rel_path(id);
        if let (Some(p), Some(i)) = (path, self.inj.get()) {
            i.look(&p);
        }
        if let Some(n) = self.tw().get_mut(id)
            && n.size_gen == gen_
        {
            n.size_pending = false;
        }
    }

    // the host's change that made a fetch of old gone is on its way: the version that replaced it
    fn replaced(&self, id: NodeId, old: Version, deadline: Instant) -> Option<(Version, RelPath)> {
        let until = Instant::now() + STALE_STEP * STALE_TRIES;
        loop {
            let seen = TREE_BELL.epoch();
            let (held, path) = {
                let t = self.t();
                let n = t
                    .get(id)
                    .filter(|n| n.meta.kind == Kind::File && n.held.is_none())?;
                (n.meta.version(), t.rel_path(id)?)
            };
            match held {
                Some(v) if v == old => {}
                Some(v) => return Some((v, path)),
                None => return self.version_or_new(id, deadline).ok()?.map(|v| (v, path)),
            }
            if Instant::now() >= until {
                return None;
            }
            tree_wait(seen, until);
        }
    }

    // what is cached of a file being written is the writer's, so a change of the host's waits until that ends
    fn owe(&self, id: NodeId) -> bool {
        if self.t().get(id).is_none_or(|n| n.staging.is_none()) {
            return false;
        }
        let mut t = self.tw();
        let n = t.get_mut(id).filter(|n| n.staging.is_some());
        n.is_some_and(|n| {
            n.owed = true;
            true
        })
    }

    // whether the injector may still set this date: a program can have given the file another, or be writing to it,
    // since it set out. a time without the other is the kernel's own, which keeps a refusal as a writeback error
    fn is_dated(&self, id: NodeId, atime: Option<TimeOrNow>, mtime: Option<TimeOrNow>) -> bool {
        let (Some(_), Some(TimeOrNow::SpecificTime(at))) = (atime, mtime) else {
            return true;
        };
        let as_is = |n: &GNode| n.staging.is_none() && n.meta.mtime_ns == ns_of(at);
        self.t().get(id).is_some_and(as_is)
    }

    // waits for any other step on this node's staged copy, so each one sees the state the last left
    pub fn stage_turn(&self, id: NodeId) -> StageTurn<'_> {
        let mut busy = lock(&self.staging_busy);
        while busy.contains(&id) {
            busy = self
                .staging_done
                .wait(busy)
                .unwrap_or_else(|e| e.into_inner());
        }
        busy.insert(id);
        drop(busy);
        StageTurn::begin(self, id)
    }

    // None while another step has the turn, for a caller that must not wait for it
    fn try_stage_turn(&self, id: NodeId) -> Option<StageTurn<'_>> {
        let fresh = lock(&self.staging_busy).insert(id);
        fresh.then(|| StageTurn::begin(self, id))
    }

    pub fn t(&self) -> RwLockReadGuard<'_, GTree> {
        self.tree.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn tw(&self) -> TreeWrite<'_> {
        tree_write(&self.tree)
    }

    // on proj's own macos volume every version of a file is a file of its own, here and in the copies being written
    pub fn replace_files(&self, forgets: bool) {
        self.writer.keep_copies(true);
        self.tw().replace_files(forgets);
    }

    fn names_stand(&self) -> RwLockReadGuard<'_, ()> {
        self.names.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn names_move(&self) -> RwLockWriteGuard<'_, ()> {
        self.names.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn rules(&self) -> RwLockReadGuard<'_, Rules> {
        self.rules.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn rules_mut(&self) -> RwLockWriteGuard<'_, Rules> {
        self.rules.write().unwrap_or_else(|e| e.into_inner())
    }

    fn ready_rules(&self) {
        if let Some(load) = self.initial_rules.get() {
            load(self);
        }
    }

    // workers never wait on the apply thread; a full wake channel means a drain is already due
    fn drop_open(&self, id: NodeId) {
        let last = self.t().drop_open(id);
        if last {
            self.tw().reap(id);
        }
    }

    // a forget storm only counts down under the read lock; the write lock is for the slot that reaches zero
    fn forget(&self, id: NodeId, n: u64) {
        let last = self.t().drop_lookups(id, n);
        if last {
            self.tw().reap(id);
        }
    }

    pub fn kick(&self, mut fx: Vec<Effect>) {
        if !fx.is_empty() {
            lock(&self.kicked).append(&mut fx);
            let _ = self.kick.try_send(());
        }
    }

    pub fn take_kicked(&self) -> Vec<Effect> {
        std::mem::take(&mut *lock(&self.kicked))
    }

    fn say(&self, kind: NoticeKind, path: RelPath) {
        (self.notice)(Notice { kind, path });
    }

    // the host never echoes this guest's own rule edit back, so the guest's rules narrow here
    fn own_rule(&self, node: NodeId, v: Option<Version>) {
        let Some(v) = v.filter(|v| v.size <= TEXT_MAX as u64) else {
            return;
        };
        let Some(p) = self.t().rel_path(node) else {
            return;
        };
        if !self.rules().is_rule_file(&p) {
            return;
        }
        // a new file's first commit is still in flight, so its text is read from the staged copy
        let staged = || {
            // a copy is looked up with the tree let go: whoever holds it may be waiting for the tree
            let sid = self.t().get(node)?.staging?;
            let fd = self.writer.staging_fd(sid)?;
            let mut buf = vec![0; v.size as usize];
            let n = pread_full(fd.as_fd(), &mut buf, 0).ok()?;
            (n == buf.len() && blake3::hash(&buf).as_bytes() == &v.hash).then_some(buf)
        };
        let text = match v.size {
            0 => Some(Vec::new()),
            _ => self
                .cache
                .get(&v.hash)
                .and_then(|b| b.read_all(TEXT_MAX as u64).ok())
                .or_else(staged),
        };
        if let Some(text) = text {
            let mut r = self.rules_mut();
            r.note_guest_rule(&p, Some(v.hash));
            r.update_rule_file(&p, Some(&text));
            drop(r);
            self.own_scope(&p);
        }
    }

    fn own_scope(&self, rule: &RelPath) {
        let Some(dir) = rule.split_last().and_then(|(d, _)| RelPath::new(d).ok()) else {
            return;
        };
        let mut s = lock(&self.own_scopes);
        if s.len() < 4096 {
            s.insert(dir);
        }
    }

    // a rule file that ignores itself lives in the overlay but still governs its synced directory, as in git
    pub fn local_rule(&self, p: &RelPath) {
        let Ok(fd) = sys::open_beneath(self.overlay.as_fd(), p, OFlags::RDONLY | OFlags::NONBLOCK)
        else {
            return;
        };
        let Some(len) = fsops::stat_fd(fd.as_fd())
            .ok()
            .and_then(|st| usize::try_from(st.size).ok())
            .filter(|&l| l <= TEXT_MAX)
        else {
            return;
        };
        let mut buf = vec![0; len];
        let Ok(n) = pread_full(fd.as_fd(), &mut buf, 0) else {
            return;
        };
        buf.truncate(n);
        let mut r = self.rules_mut();
        r.note_guest_rule(p, Some(*blake3::hash(&buf).as_bytes()));
        r.update_rule_file(p, Some(&buf));
        drop(r);
        self.own_scope(p);
    }

    // sends what a copy holds as its last writer closes it. `has`: the date and length the kernel notes of it, which it
    // is told from here on, whatever becomes of the save
    fn save_closed(&self, node: NodeId, sid: u32, has: Option<(i64, u64)>) -> Result<(), Errno> {
        if self.t().replaces() {
            // with no answer the length is known all the same
            let copy = || self.writer.staged_stat(sid);
            let has = has.or_else(|| copy().map(|k| (k.mtime_ns, k.size)));
            self.tw().tell(node, has.unwrap_or_default());
        }
        let _turn = self.stage_turn(node);
        self.place(node, sid);
        self.finish(node, self.writer.flush(sid, false))
    }

    pub fn finish(&self, node: NodeId, r: Result<Flushed, Refusal>) -> Result<(), Errno> {
        let lost = r.as_ref().err().filter(|e| !e.refused);
        let (lost, over) = lost.map_or((None, None), |e| {
            (e.own.clone(), e.over.as_deref().copied())
        });
        let differs = |n: &GNode| n.lost != lost || n.over != n.goes_over(over);
        if self.t().get(node).is_some_and(differs)
            && let Some(n) = self.tw().get_mut(node)
        {
            n.over = n.goes_over(over);
            n.lost = lost;
        }
        match r {
            Ok(Flushed::Clean) => Ok(()),
            Ok(Flushed::Sent(v)) => {
                let sid = self.t().get(node).and_then(|n| n.staging);
                let mixed = sid.is_some_and(|s| self.writer.mixed(s));
                if let Some(n) = self.tw().get_mut(node) {
                    let others = mixed && n.meta.hash != Some(v.hash);
                    n.sends(v);
                    if others {
                        n.theirs();
                    }
                    n.over = None;
                    n.meta.mtime_ns = now_ns();
                    n.read_ver = Some(v);
                }
                self.own_rule(node, Some(v));
                Ok(())
            }
            Ok(Flushed::Committed {
                meta,
                merged,
                anew,
                own,
            }) => {
                self.ctr.commits.fetch_add(1, Relaxed);
                let saved = meta.version();
                self.own_rule(node, saved);
                {
                    let mut t = self.tw();
                    if let Some(n) = t.get_mut(node) {
                        n.read_ver = meta.version();
                    }
                    t.answered(node, meta.clone());
                }
                self.taken(node, None);
                if merged {
                    let mut fx = Vec::new();
                    let mut t = self.tw();
                    // it can have been told of a newer one since
                    let now = t.get(node).map_or(meta, |n| n.latest().0.clone());
                    if own.is_none() || !t.cede(node, own, now, &mut fx) {
                        t.host_won(node, &mut fx);
                    }
                    drop(t);
                    self.kick(fx);
                }
                // taken from view when the host told that it was gone, or had something else there, and a host tells
                // nobody of their own files
                let unseen = || {
                    let t = self.t();
                    let n = t.get(node).filter(|n| !n.attached())?;
                    self.writer.path_of(n.staging?)
                };
                if let Some(path) = anew.or_else(unseen) {
                    self.look_again(path.clone());
                    // the file that took its name holds what was saved here, which counts as read
                    let mut t = self.tw();
                    let there = t.resolve(&path).and_then(|id| t.get_mut(id));
                    if let Some(n) = there.filter(|n| saved.is_some() && n.meta.version() == saved)
                    {
                        n.read_ver = saved;
                    }
                }
                Ok(())
            }
            Err(e) => {
                if e.refused {
                    self.follow_host(node, e.current, e.own.map(|v| *v));
                }
                Err(en(e.errno))
            }
        }
    }

    // the entry becomes what the host said it has there when it refused the edit
    fn follow_host(&self, node: NodeId, current: Option<Meta>, own: Option<Version>) {
        let gone = current.is_none();
        let mut t = self.tw();
        let word = t.get_mut(node).and_then(|n| {
            n.unacked = None;
            n.word.take()
        });
        let path = t.rel_path(node);
        let mut fx = Vec::new();
        match current {
            // what the host has there is in view already
            _ if t.is_aside(node) => t.remove(node),
            Some(m) if t.get(node).is_some_and(|n| n.meta.kind == m.kind) => {
                if !t.cede(node, own, m.clone(), &mut fx) {
                    t.answered(node, m);
                    t.host_won(node, &mut fx);
                }
            }
            // the kernel fails an inode whose type changes, so another kind of entry gets a new node
            Some(m) => {
                if let Some(path) = path.clone() {
                    let up = Change::Upsert {
                        path,
                        meta: m,
                        ver: 0,
                    };
                    t.apply(&up, &mut fx);
                }
            }
            // the host has no such file: the guest copy goes too, unless it was demoted to the overlay
            None => {
                let at = t
                    .get(node)
                    .filter(|n| n.attached() && n.domain != GDomain::Local)
                    .map(|n| (n.parent, n.name.clone()));
                // whoever has it open goes on with what was written
                if let Some((v, n)) = own.zip(t.get_mut(node)) {
                    (n.meta.hash, n.meta.size) = (Some(v.hash), v.size);
                }
                if let Some((parent, name)) = at {
                    t.remove(node);
                    fx.push(Effect::InvalEntry(parent, name));
                    fx.push(Effect::InvalInode(parent));
                    fx.push(Effect::InvalInode(node));
                    t.prune(parent, &mut fx);
                }
            }
        }
        let stands = path.as_ref().and_then(|p| t.standing(p));
        drop(t);
        self.kick(fx);
        match (self.said_since(node, word), path) {
            (Some(w), Some(p)) => {
                self.look_or(p, Some((w, stands)));
            }
            // it may have been asked for at a name its directory had left
            (None, Some(p)) if gone => {
                self.look_again(p);
            }
            // the host may have told of a later one before this answer was dealt with
            (None, Some(p)) => {
                self.writer.ask_later(p);
                self.writer.recheck();
            }
            _ => {}
        }
    }

    // the host has the entry; what it said of the name before is overtaken by the answer, and said after
    // it, it is asked about
    fn taken(&self, node: NodeId, born: Option<u64>) {
        let mut fx = Vec::new();
        let mut t = self.tw();
        let same = |n: &&mut GNode| born.is_none_or(|b| n.r#gen == b);
        let Some(n) = t.get_mut(node).filter(same) else {
            return;
        };
        n.unacked = None;
        let word = n.word.take();
        let path = t.rel_path(node);
        let mine = t.get(node).map(|n| (n.meta.kind, n.meta.version()));
        let unsure = word
            .as_ref()
            .is_some_and(|w| t.get(node).is_some_and(|n| w.may_follow(&n.meta)));
        let heard = self.writer.take_heard(node);
        let since = Self::said_after(heard.as_ref().map(|h| h.0), word);
        let mut behind = since.is_some() && t.is_aside(node);
        // a rename under way still has to learn that the host moved the directory
        if let Some(n) = t.get_mut(node).filter(|n| n.is_dir()) {
            n.word = since.clone().filter(|w| w.sure && w.holds.is_none());
        }
        if behind && let Some(p) = &path {
            drop(t);
            behind = match (self.writer.look_now(p), mine) {
                (Seen::File(m), Some((Kind::File, v))) => m.version() != v,
                (Seen::Dir, Some((Kind::Dir, _))) | (Seen::Link, Some((Kind::Symlink, _))) => false,
                _ => true,
            };
            t = self.tw();
        }
        if behind && t.get(node).is_some_and(GNode::is_dir) {
            // what waits in it is still to be told of
            t.prune(node, &mut fx);
        } else if behind {
            t.remove(node);
        } else {
            t.bring_back(node, &mut fx);
            t.note_acked(node);
            t.prune_aside(node, &mut fx);
        }
        let stands = path.as_ref().and_then(|p| t.standing(p));
        drop(t);
        self.kick(fx);
        match (since, path) {
            (Some(w), Some(p)) => {
                self.look_or(p, Some((w, stands)));
            }
            (None, Some(p)) if unsure => {
                self.look_again(p);
            }
            _ => {}
        }
        // a creation's answer is looked at where it comes in
        if let Some((_, sent)) = heard.filter(|_| born.is_none()) {
            let now = self.t().rel_path(node);
            self.astray(&sent, now);
        }
    }

    // what the host said of an entry's name, unless it answered for the entry later
    fn said_since(&self, node: NodeId, word: Option<Word>) -> Option<Word> {
        let heard = self.writer.take_heard(node);
        Self::said_after(heard.map(|h| h.0), word)
    }

    fn said_after(heard: Option<Instant>, word: Option<Word>) -> Option<Word> {
        word.filter(|w| heard.is_none_or(|h| h <= w.at))
    }

    // makes what is shown at a path what the host has there; without a link that has to wait for one,
    // and the answer is false
    fn look_again(&self, path: RelPath) -> bool {
        self.look_or(path, None)
    }

    // what the host said of the path before, while that was what stood there, says more than no answer
    // and knows where a link points
    fn look_or(&self, path: RelPath, told: Option<(Word, Standing)>) -> bool {
        let link = |w: &Word| matches!(&w.holds, Some((m, _)) if m.kind == Kind::Symlink);
        let told = told.filter(|(w, _)| w.sure || link(w));
        for _ in 0..LOOK_TRIES {
            let began = self.writer.moves.settled(&path);
            let before = self.t().standing(&path);
            let seen = self.writer.look_now(&path);
            let word = told.as_ref().filter(|(w, stood)| {
                *stood == before
                    && (seen == Seen::Unknown && w.sure || seen == Seen::Link && link(w))
            });
            if seen == Seen::Unknown && word.is_none() {
                break;
            }
            // an answer from before the path changed here says nothing of what is there now
            let moves = self.writer.moves.list();
            if moves.begun != began {
                continue;
            }
            let mut t = self.tw();
            if t.standing(&path) != before {
                continue;
            }
            match &seen {
                Seen::File(m) if word.is_none() => self.told_there(&t, &path, Some(m)),
                Seen::Gone if word.is_none() => self.told_there(&t, &path, None),
                _ => {}
            }
            let mut fx = Vec::new();
            let there = matches!(seen, Seen::File(_) | Seen::Dir | Seen::Link);
            match word {
                Some((w, _)) => show_word(&mut t, &path, w, &mut fx),
                None => show_seen(&mut t, &path, seen, &mut fx),
            }
            let up = path.parent().filter(|_| there);
            let up = up.filter(|p| t.resolve(p).is_none());
            drop(t);
            drop(moves);
            self.kick(fx);
            // the directory it is in is still to be told of
            if let Some(up) = up {
                if self.look_again(up.clone()) && self.t().resolve(&up).is_some() {
                    continue;
                }
                self.writer.ask_later(path);
            }
            return true;
        }
        self.writer.ask_later(path);
        false
    }

    pub fn told_of(&self, t: &GTree, c: &Change) {
        match c {
            Change::Upsert { path, meta, .. } => self.told_there(t, path, Some(meta)),
            Change::Remove { path } => self.told_there(t, path, None),
            Change::Rename { .. } => {}
        }
    }

    // what the host has at a name tells which of the saves lost there can still land
    fn told_there(&self, t: &GTree, path: &RelPath, has: Option<&Meta>) {
        let content = has.map(Meta::version);
        if !self.writer.has_unheard() || content == Some(None) {
            return;
        }
        let busy = |n: &GNode| {
            n.staging.is_some() || n.unacked.is_some() || n.attrs > 0 || n.turn.load(Relaxed)
        };
        let waits = t.resolve(path).and_then(|id| t.get(id)).is_some_and(busy);
        let waits = waits || self.writer.delete_pending(path);
        self.writer.told_of(path, content.flatten(), waits);
    }

    // nothing is made at a name while a rename nobody got an answer to may have changed it on the host
    fn settle_doubts(&self, doubts: Vec<LostMove>) -> Result<(), Errno> {
        for d in doubts {
            let past = || d.past || self.writer.linked() && self.writer.is_past(&d.to);
            if !past() || !self.settle_doubt(&d, true) {
                return Err(Errno::EIO);
            }
        }
        Ok(())
    }

    // shows how a rename that got no answer ended, or how it stands. false when the host cannot be asked
    fn settle_doubt(&self, d: &LostMove, past: bool) -> bool {
        if !self.show_landed(&d.from, &d.to) && self.writer.ask_again_of(d) {
            return false;
        }
        let seen = self.look_again(d.from.clone()) && self.look_again(d.to.clone());
        if seen {
            self.follow_landed(&d.from, &d.to);
            self.writer.settled_doubt(d, past);
        }
        seen
    }

    // the host tells a guest nothing of its own rename: with its answer lost, a directory is renamed here as if somebody
    // else had done it, or what is in it would go from view. a file is only looked at under both names: whoever writes to
    // it was told that it still has the old one. false when it cannot be told yet
    fn show_landed(&self, from: &RelPath, to: &RelPath) -> bool {
        let stood = |t: &GTree| (t.standing(from), t.standing(to));
        for _ in 0..LOOK_TRIES {
            let began = self.writer.moves.settled(from);
            let (inside, before) = {
                let t = self.t();
                let dir = |p| t.resolve(p).and_then(|id| Some((id, t.get(id)?.is_dir())));
                let Some((id, true)) = dir(from) else {
                    return true;
                };
                // the host has told what is in it already
                if dir(to).is_some_and(|(at, is)| !is || !t.some_synced(at).is_empty()) {
                    return true;
                }
                (t.some_synced(id), stood(&t))
            };
            let landed = match self.writer.look_now(from) {
                Seen::Gone => self.writer.has_dir(to, &inside),
                Seen::Unknown => None,
                _ => Some(false),
            };
            match landed {
                None => return false,
                Some(false) => return true,
                Some(true) => {}
            }
            let mut fx = Vec::new();
            let change = Change::Rename {
                from: from.clone(),
                to: to.clone(),
            };
            let names = self.names_move();
            {
                let moves = self.writer.moves.list();
                let mut t = self.tw();
                if moves.begun != began || stood(&t) != before {
                    continue;
                }
                t.apply(&change, &mut fx);
            }
            self.carry_local(from, to, &mut fx);
            drop(names);
            self.moved_by_host(from, to, &[]);
            self.kick(fx);
            return true;
        }
        false
    }

    // the host's view on a new link is in: it tells how renames that got no answer ended, and what is
    // queued goes out
    pub fn resume(&self) {
        self.tw().catch_up(false);
        for d in self.writer.all_doubts() {
            if self.follow_landed(&d.from, &d.to) {
                self.writer.settled_doubt(&d, true);
            }
        }
        self.writer.resume();
        if !lock(&self.strays).is_empty() {
            self.writer.recheck();
        }
    }

    // a mode or time that waits to find its file can be for one the host just told of
    pub fn told_all(&self, t: &mut GTree) {
        if std::mem::take(&mut t.astray_told) {
            self.writer.recheck();
        }
    }

    // what is written here of something the host moved is saved where that is now. `told`: what it told of with that
    pub fn moved_by_host(&self, from: &RelPath, to: &RelPath, told: &[Change]) {
        self.writer.moved(from, to, &|id| self.is_inside(id, to));
        let lacks = self.t().lacks(to);
        if lacks {
            self.writer.ask_later(to.clone());
        }
        for was in self.writer.arrived_in(from, to, told) {
            if let Some(now) = super::pipe::moved(&was, from, to) {
                self.stray(&was, &now);
            }
        }
        if lacks || self.writer.has_strayed() || self.strays_moved() {
            self.writer.recheck();
        }
    }

    // `sent`: the name something made here reached the host by, which has another here since
    fn stray(&self, sent: &RelPath, now: &RelPath) {
        let all = self.t().with_below(now);
        let sent_by = |(p, link)| Some((super::pipe::moved(&p, now, sent)?, (p, link)));
        self.writer
            .stray(all.into_iter().filter_map(sent_by).collect());
    }

    // a few at a time: closes and deletes wait behind it
    fn find_strayed(&self) {
        for _ in 0..STRAYED_AT_ONCE {
            let Some((was, (now, link))) = self.writer.next_strayed() else {
                return;
            };
            let points = link.clone().map(|m| Word::new(Some((m, 0)), false));
            let points = points.map(|w| (w, self.t().standing(&was)));
            if !self.look_or(was.clone(), points) || !self.look_again(now.clone()) {
                // a new link has it asked again
                self.writer.stray([(was, (now, link))].into());
                return;
            }
        }
        if self.writer.has_strayed() {
            self.writer.recheck();
        }
    }

    fn is_inside(&self, id: NodeId, dir: &RelPath) -> bool {
        let t = self.t();
        t.resolve(dir).is_some_and(|d| t.is_within(id, d))
    }

    // what waits in a directory goes where the host was found to have moved it
    fn follow_landed(&self, from: &RelPath, to: &RelPath) -> bool {
        let mut fx = Vec::new();
        let names = self.names_move();
        let (followed, went) = {
            let mut moves = self.writer.moves.list();
            let mut t = self.tw();
            let went = t.resolve(from).is_none_or(|id| t.left(id));
            let followed = t.follow_move(from, to, &mut fx);
            if followed {
                moves.rebase(from, to, None);
            }
            (followed, went)
        };
        if went {
            self.carry_local(from, to, &mut fx);
        }
        drop(names);
        if followed {
            self.writer.followed(from, to, &|id| self.is_inside(id, to));
        }
        self.kick(fx);
        followed
    }

    // a link is back, and the names nobody could be asked about are asked about now
    fn recheck(&self) {
        let strays = std::mem::take(&mut *lock(&self.strays));
        for s in strays {
            self.set_again(s, true);
        }
        for d in self.writer.all_doubts() {
            self.settle_doubt(&d, false);
        }
        self.find_strayed();
        for (path, saved) in self.writer.take_unsure() {
            let is_at = || saved.and_then(|n| self.t().rel_path(n));
            let now = self
                .writer
                .moves
                .place(|| is_at().unwrap_or_else(|| path.clone()));
            if now != path {
                self.look_again(now);
            }
            self.look_again(path);
        }
    }

    // takes off the host what a rename left there under its old name
    fn clear_left(&self) {
        for (path, v) in self.writer.take_left() {
            let slot = self.writer.extra_delete(&path);
            let meta = Meta {
                kind: Kind::File,
                size: v.size,
                hash: Some(v.hash),
                ..dir_meta(0o644)
            };
            // with something else at the name already there is nothing to stand in for
            let stand = self.tw().stand_in(&path, meta).unwrap_or((DETACHED, 0));
            let sent = self.writer.remove_async(Unlink {
                key: slot.key(),
                path,
                expect: Expect::Is(v),
                ours: Vec::new(),
                shown: None,
                stand,
                retried: false,
                quiet: true,
            });
            if sent.is_ok() {
                slot.sent();
            } else {
                self.tw().discard_buried(stand);
            }
        }
    }

    // once the writer let go of a node's staging copy, so does the node
    fn drop_staging(&self, node: NodeId, sid: u32) {
        if self.writer.staging_fd(sid).is_some() {
            return;
        }
        let mut fx = Vec::new();
        let (word, path, stands, unmade) = {
            let mut t = self.tw();
            if t.get(node).is_none_or(|n| n.staging != Some(sid)) {
                return;
            }
            t.end_copy(node, &mut fx);
            let Some(n) = t.get_mut(node) else { return };
            let unmade = n.unacked.take().is_some();
            let word = n.word.take();
            let path = t.rel_path(node);
            let stands = path.as_ref().and_then(|p| t.standing(p));
            t.prune_aside(node, &mut fx);
            (word, path, stands, unmade)
        };
        self.kick(fx);
        let word = self.said_since(node, word);
        let Some(path) = path else { return };
        // the host never took the file, and what it has there instead is not known
        if unmade {
            self.look_again(path);
        } else if let Some(w) = word {
            self.look_or(path, Some((w, stands)));
        }
    }

    // the error of a commit that failed after the node's last close, given out once
    pub fn take_werr(&self, node: NodeId) -> Result<(), Errno> {
        if self.werrs.load(Relaxed) == 0 {
            return Ok(());
        }
        let e = self.tw().take_werr(node);
        if e == 0 {
            return Ok(());
        }
        self.werrs.fetch_sub(1, Relaxed);
        Err(en(e))
    }

    // the rest of a close that left a new file's commit to the host's answer, off the fuse workers
    pub fn settle_parked(&self, sid: u32) {
        let Some(node) = self.writer.parked_node(sid) else {
            return;
        };
        let _turn = self.stage_turn(node);
        // the queue is not empty before the tree shows what came of it
        let _queued = self.writer.hold_queue();
        self.place(node, sid);
        if let Some(r) = self.writer.settle_parked(sid) {
            let errno = r.as_ref().err().map_or(0, |e| e.errno);
            if self.finish(node, r).is_err() {
                let mut fx = Vec::new();
                self.tw().save_failed(node, &mut fx);
                self.kick(fx);
                if errno != 0 && self.tw().set_werr(node, errno) {
                    self.werrs.fetch_add(1, Relaxed);
                }
            }
        }
        self.drop_staging(node, sid);
    }

    fn path_born(&self, node: NodeId, born: u64) -> Option<RelPath> {
        let t = self.t();
        t.path_born(t.heir_of((node, born)))
    }

    // an answer for a name whose directory the host moved before it got to the change: what came of it at either name
    // is asked about
    fn astray(&self, sent: &RelPath, now: Option<RelPath>) {
        let astray = |p: &RelPath| p != sent && !self.writer.closed() && self.t().left_behind(sent);
        if let Some(now) = now.filter(astray) {
            self.stray(sent, &now);
            self.writer.recheck();
        }
    }

    // a node whose slot moved to another generation is not the one that was asked about
    pub fn landed(&self, at: SentFor, set: Option<AttrSet>, what: Landing) {
        let SentFor { node, born, .. } = at;
        // shutdown fails what is still queued; nothing further can reach the host and nobody is left to tell
        if !self.writer.closed() {
            match (set, what) {
                (Some(set), what) => self.attr_landed(at, set, what),
                (None, Landing::Done(_)) => self.acknowledge(node, born),
                (None, Landing::Ignored) => self.mk_ignored(node, born),
                (None, Landing::Conflict(_)) => self.mk_refused(node, born, REFUSED),
                (None, Landing::Gone) => self.mk_refused(node, born, libc::EIO),
                (None, Landing::Failed(e)) => self.mk_refused(node, born, e),
            }
        }
        self.writer.landed_done();
    }

    // the answer to a mode or time set without waiting
    fn attr_landed(&self, at: SentFor, set: AttrSet, what: Landing) {
        let mut t = self.tw();
        let (node, born) = t.heir_of((at.node, at.born));
        let at = SentFor { node, born, ..at };
        let path = t.path_born((node, born));
        let here = t.get_mut(node).filter(|n| n.r#gen == born && n.attached());
        let of = here.map(|n| {
            n.attrs = n.attrs.saturating_sub(1);
            let known = n.said.is_none().then_some(n.ver);
            let said = if n.attrs == 0 { n.said.take() } else { None };
            let waits = n.unacked.is_some();
            // counted at once: another version of the file can come before it is with the others
            n.astray += u32::from(matches!(what, Landing::Gone) && !waits);
            (waits, said, known)
        });
        t.end_heirs((node, born));
        drop(t);
        let Some((waits, said, known)) = of else {
            return;
        };
        match what {
            Landing::Done(at) => {
                if let Some(m) = said.filter(|m| m.ctime_ns >= at) {
                    self.said_later(node, *m);
                }
            }
            Landing::Conflict(None) => {}
            // the creation it follows is being sent again, and carries the change
            Landing::Conflict(_) | Landing::Gone if waits => {}
            Landing::Gone => self.follow(at, set, known),
            // a rename from here got there first, though its program heard that it failed: the file has the name now
            Landing::Conflict(Some(m)) if self.put_here(&at.path, &m) => {
                self.follow_host(node, Some(m), None);
                let found = {
                    let mut t = self.tw();
                    let now = t.resolve(&at.path);
                    now.and_then(|id| Some((id, t.get_mut(id)?)))
                        .map(|(id, n)| {
                            n.astray += 1;
                            (id, n.r#gen, n.was())
                        })
                };
                if let Some((node, born, now)) = found {
                    let was = Was {
                        sets: set.was.sets,
                        attrs: None,
                        ..now
                    };
                    let at = SentFor { node, born, ..at };
                    let set = AttrSet { was, ..set };
                    self.set_again(Stray { at, set }, true);
                }
            }
            // a host save won while the change was queued: the host's entry stands, as for a synchronous one
            Landing::Conflict(Some(m)) => {
                self.writer.lose();
                self.host_won((node, born), path, m);
            }
            Landing::Ignored => {
                self.writer.lose();
                self.late_error((node, born), path, libc::EPERM);
            }
            Landing::Failed(e) => {
                self.writer.lose();
                self.late_error((node, born), path, e);
            }
        }
    }

    fn put_here(&self, path: &RelPath, m: &Meta) -> bool {
        m.version().is_some_and(|v| self.writer.put_here(path, v))
    }

    // the host moved an entry before a mode or time set here got to it: that goes to where the entry is now, or
    // will be told to be. one the host deleted, or put another file over, takes it along. `known`: the last the host
    // had told of it as the answer came, if nothing came since the change was made
    fn follow(&self, at: SentFor, set: AttrSet, known: Option<Seq>) {
        let mut dropped = None;
        let news = {
            let mut q = lock(&self.strays);
            let mut t = self.tw();
            let of = t.heir_of((at.node, at.born));
            let (node, born) = of;
            let now = t.path_born(of).and_then(|p| Some((p, t.get(node)?)));
            let Some((now, n)) = now else {
                return t.end_heirs(of);
            };
            let news = now != at.path || n.others != set.was.others || known != Some(n.ver);
            let at = SentFor { node, born, ..at };
            let mut mine = q
                .iter_mut()
                .filter(|s| t.heir_of((s.at.node, s.at.born)) == of);
            let both = mine.find_map(|s| Some((s.set.then(set)?, s)));
            if let Some((set, s)) = both {
                *s = Stray { at, set };
                if let Some(n) = t.get_mut(node) {
                    n.astray = n.astray.saturating_sub(1);
                }
            } else {
                if q.len() >= STRAYS_MAX {
                    dropped = q.pop_front();
                }
                q.push_back(Stray { at, set });
            }
            news
        };
        if news {
            self.writer.recheck();
        }
        if let Some(s) = dropped {
            self.set_again(s, false);
        }
    }

    // `room`: false for one that cannot be kept any longer
    fn set_again(&self, stray: Stray, room: bool) {
        let Stray { at, set } = stray;
        let (node, born, path, set, link) = {
            let mut t = self.tw();
            let index = t.index_id();
            let (node, born) = t.heir_of((at.node, at.born));
            if let Some(n) = t.get_mut(node).filter(|n| n.r#gen == born) {
                n.astray = n.astray.saturating_sub(1);
            }
            t.end_heirs((node, born));
            let Some(path) = t.path_born((node, born)) else {
                return;
            };
            let Some(n) = t.get_mut(node) else { return };
            // somebody else's content can have the name by now, which this was not meant for
            let theirs = n.others != set.was.others;
            let mut set = if theirs {
                set.last(n.sets)
            } else {
                set.still(n.was(), n.meta.perm, n.meta.mtime_ns)
            };
            if set.perm.is_none() && set.mtime_ns.is_none() {
                return;
            }
            if theirs || !room {
                drop(t);
                self.writer.lose();
                return self.say(NoticeKind::Refused, path);
            }
            n.attrs += 1;
            // the host's word of the move had what it was before
            n.meta.perm = set.perm.unwrap_or(n.meta.perm);
            n.meta.mtime_ns = set.mtime_ns.unwrap_or(n.meta.mtime_ns);
            set.expect = attr_expect(n, index);
            (node, born, path, set, n.meta.link.clone())
        };
        self.kick(vec![Effect::InvalInode(node)]);
        let sent = self
            .writer
            .attr_async(&path, set, (node, born), None, link.as_ref());
        if let Err(e) = sent {
            let of = self.not_sent((node, born));
            self.writer.lose();
            self.late_error(of, Some(path), e);
        }
    }

    // a mode or time was counted as on its way, and is not
    fn not_sent(&self, of: (NodeId, u64)) -> (NodeId, u64) {
        let mut t = self.tw();
        let of = t.heir_of(of);
        if let Some(n) = t.get_mut(of.0).filter(|n| n.r#gen == of.1) {
            n.attrs = n.attrs.saturating_sub(1);
        }
        t.end_heirs(of);
        of
    }

    fn strays_moved(&self) -> bool {
        let q = lock(&self.strays);
        q.iter().any(|s| {
            let now = self.path_born(s.at.node, s.at.born);
            now.is_some_and(|p| p != s.at.path)
        })
    }

    // the host's own word on a mode or time came after its answer to ours
    fn said_later(&self, node: NodeId, m: Meta) {
        let mut fx = Vec::new();
        let look = {
            let mut t = self.tw();
            let Some(path) = t.rel_path(node) else { return };
            let Some(n) = t.get(node) else { return };
            if n.meta.kind == Kind::File {
                Some(path)
            } else {
                let (ver, now) = (n.ver, n.meta.clone());
                let meta = Meta {
                    perm: m.perm,
                    mtime_ns: m.mtime_ns,
                    ctime_ns: m.ctime_ns,
                    ..now
                };
                t.apply(&Change::Upsert { path, meta, ver }, &mut fx);
                None
            }
        };
        self.kick(fx);
        if let Some(p) = look {
            self.look_again(p);
        }
    }

    // the host's answer to a mode or time set here, unless it told of the entry since the change was sent: `ver` is
    // the number the entry had then
    fn attrs_set(&self, node: NodeId, ver: Seq, m: &Meta, mode: bool) {
        let look = {
            let mut t = self.tw();
            let path = t.rel_path(node);
            let Some(n) = t.get_mut(node) else { return };
            // or it was saved there just before
            let other = m.hash.is_some() && m.version() != n.latest().0.version();
            let told = other || n.latest().1 != ver;
            let held = n.held.as_mut().map(|h| &mut h.now);
            for at in std::iter::once(&mut n.meta).chain(held) {
                if !other && (!told || m.ctime_ns >= at.ctime_ns) {
                    if mode {
                        at.perm = m.perm;
                    }
                    at.mtime_ns = m.mtime_ns;
                    at.ctime_ns = m.ctime_ns;
                }
            }
            // so is what it said while an earlier change waited for its answer
            n.said = n.said.take().filter(|s| s.ctime_ns > m.ctime_ns);
            path.filter(|_| told && n.meta.kind == Kind::File)
        };
        if let Some(p) = look {
            self.look_again(p);
        }
    }

    fn acknowledge(&self, node: NodeId, born: u64) {
        self.taken(node, Some(born));
    }

    // `path` is the name the file had with the answer: a newer version can have taken it since
    fn host_won(&self, of: (NodeId, u64), path: Option<RelPath>, current: Meta) {
        let now = self.t().path_born(of);
        if now.is_some() {
            let _ = self.finish(
                of.0,
                Err(Refusal {
                    errno: REFUSED,
                    refused: true,
                    current: Some(current),
                    own: None,
                    over: None,
                }),
            );
        }
        if let Some(p) = now.or(path) {
            self.say(NoticeKind::Refused, p);
        }
    }

    // an open handle gets the errno; with none, the notice is all that tells of it
    fn late_error(&self, of: (NodeId, u64), path: Option<RelPath>, errno: i32) {
        let now = {
            let mut t = self.tw();
            let here = t.get(of.0).is_some_and(|n| n.r#gen == of.1);
            if here && t.set_werr(of.0, errno) {
                self.werrs.fetch_add(1, Relaxed);
            }
            t.path_born(of)
        };
        if let Some(p) = now.or(path) {
            self.say(NoticeKind::Refused, p);
        }
    }

    // the answer to a delete the program was already told succeeded
    pub fn removed(&self, mut unlink: Unlink, what: Removal) {
        // shutdown fails what is still queued; nobody is left to tell
        if self.writer.closed() {
            self.writer.delete_done(unlink.key);
            return;
        }
        // the directory it is in turned out to have another name, and it was sent under that
        if what != Removal::Missing
            && let Some(now) = self
                .t()
                .buried_path(unlink.stand)
                .or_else(|| self.writer.delete_path(unlink.key))
        {
            self.writer.delete_moved(unlink.key, &now);
            unlink.path = now;
        }
        // a delete below it the host was too busy for runs after this one: try again while any is unanswered, then once
        if what == Removal::NotEmpty {
            let below = self.writer.delete_pending_below(&unlink.path);
            if below || !unlink.retried {
                unlink.retried |= !below;
                if self.writer.remove_async(unlink.clone()).is_ok() {
                    return;
                }
            }
        }
        if let Removal::Kept { current, .. } = &what
            && let Some(e) = numbered_anew(unlink.expect, unlink.shown.as_deref(), current.as_ref())
        {
            unlink.expect = e;
            if self.writer.remove_async(unlink.clone()).is_ok() {
                return;
            }
        }
        // it holds what an earlier send of the same file left there, whose answer was lost. where no program deleted
        // the file, only a refused rename gave up its own copy, that save is all there is
        let saved = |v| !unlink.quiet && self.writer.left_here(&unlink.path, v, unlink.expect);
        if let Removal::Kept {
            current: Some(m), ..
        } = &what
            && let Some(v) = m.version()
            && unlink.expect != Expect::Is(v)
            && (unlink.ours.contains(&v) || saved(v))
        {
            unlink.ours.retain(|o| *o != v);
            unlink.expect = Expect::Is(v);
            if self.writer.remove_async(unlink.clone()).is_ok() {
                return;
            }
        }
        // the host moved its directory before it got to this: it goes where it is now
        if what == Removal::Missing
            && let Some(now) = self.t().buried_path(unlink.stand)
            && now != unlink.path
        {
            self.writer.delete_moved(unlink.key, &now);
            unlink.path = now;
            if self.writer.remove_async(unlink.clone()).is_ok() {
                return;
            }
        }
        let (done, current, inline) = match what {
            Removal::Done | Removal::Missing => (true, None, None),
            Removal::NotEmpty => (false, None, None),
            Removal::Kept { current, inline } => (false, current, inline),
        };
        if done {
            self.writer.removed(&unlink.path, unlink.expect);
        }
        let up = unlink.path.parent();
        for tries in 1.. {
            let stood = self.t().buried_state(unlink.stand).map(|(s, _)| s);
            let touched = stood.map(Spoken::touched);
            let seen = match &current {
                _ if done && touched != Some(true) => Seen::Gone,
                // with the stand-in gone the host moved or removed what it kept since
                Some(m) if touched == Some(false) => match m.kind {
                    Kind::File => Seen::File(m.clone()),
                    Kind::Dir => Seen::Dir,
                    Kind::Symlink => Seen::Link,
                },
                _ => self.writer.look_now(&unlink.path),
            };
            let kept = !done && !unlink.quiet && seen != Seen::Gone;
            // the host may tell of the name again meanwhile, and then this is not what it has there
            let last = tries == LOOK_TRIES;
            let same = |t: &GTree| last || t.buried_state(unlink.stand).map(|(s, _)| s) == stood;
            let mut fx = Vec::new();
            let known = {
                let mut t = self.tw();
                if !same(&t) {
                    continue;
                }
                if kept {
                    self.writer.mark_kept(&unlink.path);
                }
                match &seen {
                    // the host keeps what its rules now ignore, which a done delete cannot have left. that it did
                    // delete it is known, and whether something is there again can only be asked later
                    Seen::Gone => t.discard_buried(unlink.stand),
                    Seen::Ignored | Seen::Unknown if done => t.discard_buried(unlink.stand),
                    Seen::Unknown if stood.is_none() => {}
                    _ => restore_deleted(&mut t, &unlink, &seen, current.as_ref(), &mut fx),
                }
                seen != Seen::Unknown && !last
            };
            self.kick(fx);
            if kept {
                self.writer.tell_kept(&unlink.path, current, inline);
            }
            if !known {
                self.writer.ask_later(unlink.path.clone());
            }
            // nothing else would have it asked while the link stands
            if last {
                self.writer.recheck();
            }
            break;
        }
        // a directory the host no longer has may have been waiting for this alone
        let mut fx = Vec::new();
        {
            let mut t = self.tw();
            if let Some(up) = up.and_then(|p| t.resolve(&p)) {
                t.prune(up, &mut fx);
            }
        }
        self.kick(fx);
        self.writer.delete_done(unlink.key);
    }

    // queued ops below the refused entry are dropped; sent ones fail on the host and find the node gone
    fn mk_refused(&self, node: NodeId, born: u64, errno: i32) {
        let (path, synced) = {
            let t = self.t();
            match t.get(node) {
                Some(n) if n.r#gen == born && n.unacked.is_some() => {
                    (t.rel_path(node), n.domain != GDomain::Local)
                }
                _ => return,
            }
        };
        // detached by a host change, or moved to the overlay: there is nothing on the host to be refused
        let Some(path) = path.filter(|_| synced) else {
            self.acknowledge(node, born);
            return;
        };
        self.writer.take_heard(node);
        // counted before abandon lowers the queue for the closes under it
        self.writer.lose();
        self.writer.drop_under(&path);
        let mut fx = Vec::new();
        let (staging, told) = {
            let mut t = self.tw();
            // behind an entry of the host's own it hid nothing
            let hid = !t.is_aside(node);
            let word = t.get_mut(node).and_then(|n| n.word.take()).filter(|_| hid);
            let up = t.get(node).map(|n| n.parent);
            let out = t.rollback(node, errno, &mut fx);
            // what the host has there instead was out of view until now
            if let Some((meta, _)) = word.and_then(|w| w.holds) {
                restore_left(&mut t, &path, meta, &mut fx);
            } else if let Some(up) = up {
                t.prune(up, &mut fx);
            }
            out
        };
        self.werrs.fetch_add(told, Relaxed);
        self.writer.abandon(&staging);
        self.kick(fx);
        self.say(NoticeKind::Refused, path);
    }

    // entries move to the overlay instead of going away only when this guest's rules agree; otherwise it is a refusal
    fn mk_ignored(&self, node: NodeId, born: u64) {
        let path = {
            let t = self.t();
            t.get(node)
                .filter(|n| n.r#gen == born && n.unacked.is_some() && n.domain == GDomain::Synced)
                .and_then(|_| t.rel_path(node))
        };
        let Some(path) = path else {
            return self.mk_refused(node, born, libc::EPERM);
        };
        self.demote(&path);
        let moved = self
            .t()
            .get(node)
            .is_some_and(|n| n.r#gen == born && n.domain == GDomain::Local);
        if moved {
            self.acknowledge(node, born);
        } else {
            self.mk_refused(node, born, libc::EPERM);
        }
    }

    // an open file's staging copy mtime is what getattr reports while it exists
    fn note_attr(
        &self,
        id: NodeId,
        staging: Option<u32>,
        perm: Option<u16>,
        mtime_ns: Option<i64>,
    ) -> Result<(), Errno> {
        if let Some(n) = self.tw().get_mut(id) {
            if let Some(p) = perm {
                n.meta.perm = p;
            }
            if let Some(m) = mtime_ns {
                n.meta.mtime_ns = m;
            }
            n.meta.ctime_ns = now_ns();
        }
        if let Some(m) = mtime_ns
            && let Some(fd) = staging.and_then(|s| self.writer.staging_fd(s))
        {
            let ts = Timestamps {
                last_access: timespec(None),
                last_modification: timespec(Some(TimeOrNow::SpecificTime(systime(m)))),
            };
            crate::sys::fs::futimens(&*fd, &ts).map_err(erx)?;
        }
        Ok(())
    }

    fn attr_with(&self, id: NodeId, n: &GNode, size: u64, mtime_ns: i64) -> FileAttr {
        let m = &n.meta;
        let mut perm = m.perm & 0o7777;
        if n.domain == GDomain::GitRo && !self.git.writable() {
            perm &= !0o222;
            // or the kernel would let nothing be replayed there; a user's change is refused here all the same
            #[cfg(target_os = "macos")]
            if coherence::may_be_deaf() {
                perm |= m.perm & 0o200;
            }
        }
        let mtime = systime(mtime_ns);
        FileAttr {
            ino: INodeNo(id),
            size,
            blocks: size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: systime(m.ctime_ns),
            crtime: mtime,
            kind: node_type(n),
            perm,
            nlink: if m.kind == Kind::Dir {
                2
            } else {
                u32::from(n.attached())
            },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    pub fn attr(&self, id: NodeId, n: &GNode) -> FileAttr {
        let size = match (&n.meta.kind, &n.meta.link) {
            (Kind::Symlink, Some(l)) => l.as_str().len() as u64,
            _ => n.kernel_size(),
        };
        // nobody is ever told others of a guest's own file than it has
        let has = (n.meta.mtime_ns, size);
        let (date, size) = match n.domain {
            GDomain::Local => has,
            _ => n.told(has),
        };
        self.attr_with(id, n, size, date)
    }

    // entry replies must not undo a local size the host has not seen; an overlay file's size comes from the file itself
    fn entry_attr(&self, t: &GTree, id: NodeId, n: &GNode) -> FileAttr {
        if n.domain == GDomain::Local
            && let Some(st) = t
                .rel_path(id)
                .and_then(|p| fsops::stat_beneath(self.overlay.as_fd(), &p).ok())
        {
            return self.stat_attr(id, n, &st);
        }
        match n.staging.and_then(|s| self.writer.staged_stat(s)) {
            Some(k) => {
                let (date, size) = n.told((k.mtime_ns, k.size));
                self.attr_with(id, n, size, date)
            }
            None => self.attr(id, n),
        }
    }

    // hard links share the backing inode, so its links, owner and size are what every name reports
    fn stat_attr(&self, id: NodeId, n: &GNode, st: &fsops::LStat) -> FileAttr {
        let mtime = systime(st.mtime_ns);
        FileAttr {
            ino: INodeNo(id),
            size: if n.is_dir() { 0 } else { st.size },
            blocks: st.blocks,
            atime: systime(st.atime_ns),
            mtime,
            ctime: systime(st.ctime_ns),
            crtime: mtime,
            kind: node_type(n),
            perm: (st.mode & 0o7777) as u16,
            nlink: st.nlink,
            uid: st.uid,
            gid: st.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn fire_deferred(&self, node: NodeId, sid: u32) {
        if let Some(r) = self.writer.end_deferred(sid)
            && self.finish(node, r).is_err()
        {
            let mut fx = Vec::new();
            self.tw().save_failed(node, &mut fx);
            self.kick(fx);
        }
        self.drop_staging(node, sid);
    }

    // the node is being removed or replaced: its unadopted truncate never reaches the host
    fn drop_deferred(&self, node: NodeId) {
        let Some(sid) = self.t().get(node).and_then(|n| n.staging) else {
            return;
        };
        self.drop_copy(node, sid);
    }

    fn drop_copy(&self, node: NodeId, sid: u32) {
        self.writer.cancel_deferred(sid);
        if self.writer.staging_fd(sid).is_none()
            && let Some(n) = self.tw().get_mut(node)
            && n.staging == Some(sid)
        {
            (n.staging, n.unacked) = (None, None);
        }
    }

    // a node being written reports its staging copy's size and mtime
    fn live_attr(&self, id: NodeId) -> Result<(FileAttr, Duration, u64), Errno> {
        let (domain, staging) = {
            let t = self.t();
            let n = t.get(id).ok_or(Errno::ENOENT)?;
            (n.domain, n.staging)
        };
        if domain == GDomain::Local {
            let st = {
                let _still = self.names_stand();
                let path = self.t().rel_path(id);
                match (path, self.open_last(id, OFlags::RDONLY)) {
                    (Some(p), _) => fsops::stat_beneath(self.overlay.as_fd(), &p),
                    (None, Some(fd)) => fsops::stat_fd(fd.as_fd()),
                    (None, None) => Err(libc::ENOENT),
                }
            };
            let st = st.map_err(en)?;
            let t = self.t();
            let n = t.get(id).ok_or(Errno::ENOENT)?;
            return Ok((self.stat_attr(id, n, &st), ttl_of(n), n.r#gen));
        }
        let over = staging.and_then(|s| self.writer.staged_stat(s));
        let t = self.t();
        let n = t.get(id).ok_or(Errno::ENOENT)?;
        let a = match over {
            Some(k) => {
                let (date, size) = n.told((k.mtime_ns, k.size));
                self.attr_with(id, n, size, date)
            }
            None => self.attr(id, n),
        };
        Ok((a, ttl_of(n), n.r#gen))
    }

    // the file a node was until another took its name, opened anew
    #[cfg(target_os = "linux")]
    fn open_last(&self, id: NodeId, how: OFlags) -> Option<OwnedFd> {
        use std::os::fd::AsRawFd;
        let last = self.t().last_of(id)?;
        let at = format!("/proc/self/fd/{}", last.as_raw_fd());
        crate::sys::fs::open(at.as_str(), how | OFlags::CLOEXEC, Mode::empty()).ok()
    }

    #[cfg(not(target_os = "linux"))]
    fn open_last(&self, _id: NodeId, _how: OFlags) -> Option<OwnedFd> {
        None
    }

    fn refresh_local(&self, id: NodeId) -> Result<(), Errno> {
        let path = self.t().rel_path(id).ok_or(Errno::ENOENT)?;
        let k = fsops::stat_key_beneath(self.overlay.as_fd(), &path).map_err(|e| eio(&e))?;
        let mut t = self.tw();
        if let Some(n) = t.get_mut(id) {
            let link = n.meta.link.take();
            match meta_from_key(&k, link.clone()) {
                Some(m) => n.meta = m,
                None if n.special != Special::None => n.meta = special_meta(&k),
                None => n.meta.link = link,
            }
        }
        Ok(())
    }

    // overlay directory for a relative dir path, created on demand; never follows symlinks
    pub fn overlay_dir(&self, dir: &str, create: bool) -> io::Result<OwnedFd> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut cur = crate::sys::fs::openat(&self.overlay, ".", flags, Mode::empty())?;
        for c in dir.split('/').filter(|c| !c.is_empty()) {
            let next = match crate::sys::fs::openat(&cur, c, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(crate::sys::fs::Errno::NOENT) if create => {
                    match crate::sys::fs::mkdirat(&cur, c, Mode::from_bits_truncate(0o755)) {
                        Ok(()) | Err(crate::sys::fs::Errno::EXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                    crate::sys::fs::openat(&cur, c, flags, Mode::empty())?
                }
                Err(e) => return Err(e.into()),
            };
            cur = next;
        }
        Ok(cur)
    }

    // a synced directory has another name on the host, and what only this guest has in it goes along
    pub fn carry_local(&self, from: &RelPath, to: &RelPath, fx: &mut Vec<Effect>) {
        let synced = |p: &RelPath| {
            let t = self.t();
            let there = t.resolve(p).and_then(|id| Some((id, t.get(id)?)));
            there
                .filter(|(_, n)| n.is_dir() && n.domain != GDomain::Local)
                .map(|(id, _)| id)
        };
        let (Some((fdir, fname)), Some((tdir, tname))) = (from.split_last(), to.split_last())
        else {
            return;
        };
        let Ok(sd) = self.overlay_dir(fdir, false) else {
            return;
        };
        if synced(to).is_none() || sys::stat_key_at(sd.as_fd(), fname).is_err() {
            return;
        }
        let Ok(dd) = self.overlay_dir(tdir, true) else {
            return;
        };
        move_entry(sd.as_fd(), fname, dd.as_fd(), tname, 0);
        // a look at it before that found none of these
        let mut walk = vec![to.clone()];
        while let Some(dir) = walk.pop() {
            let Some(id) = synced(&dir) else { continue };
            self.t().unload_local(id);
            fx.push(Effect::InvalInode(id));
            let mut ents = Vec::new();
            if let Ok(d) = self.overlay_dir(dir.as_str(), false) {
                let _ = sys::read_dir_plus(d.as_fd(), &mut ents);
            }
            for e in ents {
                walk.extend(dir.join(&e.name));
                fx.push(Effect::InvalEntry(id, e.name));
            }
        }
    }

    pub fn remove_overlay(&self, rel: &RelPath) {
        let Some((dir, name)) = rel.split_last() else {
            return;
        };
        if let Ok(d) = self.overlay_dir(dir, false) {
            remove_at(d.as_fd(), name, 0);
        }
    }

    // guest-only entries that live in the overlay counterpart of dir, loaded once per directory
    pub fn load_local(&self, dir: NodeId) {
        let (path, synced) = {
            let t = self.t();
            if t.local_loaded(dir) {
                return;
            }
            match t.get(dir) {
                Some(n) if n.is_dir() && n.attached() && n.domain != GDomain::GitRo => {
                    (t.rel_path(dir), n.domain == GDomain::Synced)
                }
                _ => return,
            }
        };
        let Some(path) = path else { return };
        let mut ents = Vec::new();
        let ok = match sys::open_beneath(
            self.overlay.as_fd(),
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY,
        ) {
            Ok(fd) => sys::read_dir_plus(fd.as_fd(), &mut ents).is_ok(),
            Err(e) => matches!(crate::sys::errno::of_io(&e), libc::ENOENT | libc::ENOTDIR),
        };
        if !ok {
            return;
        }
        // nothing guest-only here: marking it needs no write lock
        if ents.is_empty() {
            self.t().set_local_loaded(dir);
            return;
        }
        let mut rule = None;
        let mut t = self.tw();
        for e in ents {
            if t.child(dir, e.name.as_str()).is_some() {
                continue;
            }
            if let Some(meta) = meta_from_key(&e.stat, None) {
                if synced && meta.kind == Kind::File && e.name.as_str() == ".gitignore" {
                    rule = path.join(&e.name).ok();
                }
                t.insert(dir, e.name, meta, GDomain::Local, Vis::Live);
            } else if let s @ (Special::Fifo | Special::Socket) =
                fsops::special_of_mode(e.stat.mode)
            {
                let id = t.insert(
                    dir,
                    e.name,
                    special_meta(&e.stat),
                    GDomain::Local,
                    Vis::Live,
                );
                if let Some(n) = t.get_mut(id) {
                    n.special = s;
                }
            }
        }
        t.set_local_loaded(dir);
        drop(t);
        if let Some(p) = rule {
            self.local_rule(&p);
        }
    }

    // how a change to an entry of this domain is made: while the claim is writable, .git entries change like synced ones
    pub fn change_domain(&self, d: GDomain) -> GDomain {
        if d == GDomain::GitRo && self.git.writable() {
            GDomain::Synced
        } else {
            d
        }
    }

    // a .git change from a session that already knows another one holds the claim fails here, not after a rollback
    pub fn git_busy(&self, d: GDomain) -> Result<(), Errno> {
        if d == GDomain::GitRo && self.git.writable() && self.git.busy().is_some() {
            return Err(Errno::EBUSY);
        }
        Ok(())
    }

    fn classify_new(&self, parent: GDomain, path: &RelPath, dir: bool) -> Result<GDomain, Errno> {
        let rules = self.rules();
        let class = rules.classify(path, dir);
        // with the claim writable the first .git, and anything made below it, is made as a synced entry
        if class == Class::GitRo && parent != GDomain::Local && self.git.writable() {
            self.git_busy(GDomain::GitRo)?;
            return Ok(GDomain::Synced);
        }
        // a host that lets guests write .git shows it as synced, so a synced parent inside .git is writable
        if class == Class::GitRo
            && parent == GDomain::Synced
            && path
                .split_last()
                .and_then(|(up, _)| RelPath::new(up).ok())
                .is_some_and(|up| rules.classify(&up, true) == Class::GitRo)
        {
            return Ok(GDomain::Synced);
        }
        domain_for_new(parent, class).map_err(refuse_errno)
    }

    // `own` is a rename source, which may take another spelling of its own name
    fn fold_clash(&self, t: &GTree, parent: NodeId, name: &Name, own: Option<NodeId>) -> bool {
        let (case, norm) = (self.case_fold.load(Relaxed), self.norm_fold.load(Relaxed));
        if !case && !norm {
            return false;
        }
        let key = name.fold_key(case, norm);
        t.get(parent)
            .and_then(|p| p.children.as_ref())
            .is_some_and(|k| {
                k.iter().any(|(n, &c)| {
                    n != name
                        && Some(c) != own
                        && n.fold_key(case, norm) == key
                        && t.get(c).is_some_and(|x| x.domain != GDomain::Local)
                })
            })
    }

    // after an ignore-rule change: guest-only entries that are now synced are committed to the host
    pub fn promote(&self, scope: &RelPath) {
        let Some(root) = self.t().resolve(scope) else {
            return;
        };
        let _queued = self.writer.hold_queue();
        let mut stack = vec![root];
        let mut cands = Vec::new();
        while let Some(d) = stack.pop() {
            self.load_local(d);
            let t = self.t();
            let Some(kids) = t.get(d).and_then(|n| n.children.as_ref()) else {
                continue;
            };
            for &c in kids.values() {
                match t.get(c) {
                    Some(n) if n.domain == GDomain::Local && n.special == Special::None => {
                        cands.push(c)
                    }
                    Some(n) if n.domain == GDomain::Synced && n.is_dir() => stack.push(c),
                    _ => {}
                }
            }
        }
        for c in cands {
            self.promote_node(c, 0);
        }
    }

    // edits on their way to the host that no open staging copy stands for
    pub fn queued(&self) -> u64 {
        let waiting = {
            let t = self.t();
            let later = lock(&self.promote_later);
            later
                .iter()
                .filter(|&&id| {
                    t.get(id)
                        .is_some_and(|n| n.attached() && n.domain == GDomain::Local)
                })
                .count()
        };
        (self.writer.unanswered() + waiting) as u64
    }

    // taken before a close is answered, so the promotion it starts is never out of sight
    fn hold_promotion(&self, id: NodeId) -> Option<Queued<'_>> {
        let due = lock(&self.promote_later).contains(&id);
        due.then(|| self.writer.hold_queue())
    }

    // a guest-only file that should have reached the host and did not
    fn unpromoted(&self, path: &RelPath) {
        if !self.writer.read_only() {
            self.writer.lose();
            self.say(NoticeKind::Refused, path.clone());
        }
    }

    // a guest-only file created or closed around a rule change: the walk over the scope may not have seen it
    pub fn promote_closed(&self, id: NodeId) {
        if lock(&self.promote_later).remove(&id) {
            self.promote_node(id, 0);
        }
    }

    pub fn promote_new(&self, id: NodeId) {
        let path = {
            let t = self.t();
            match t.get(id) {
                Some(n) if n.domain == GDomain::Local => t.rel_path(id).map(|p| (p, n.is_dir())),
                _ => None,
            }
        };
        if let Some((p, dir)) = path
            && self.rules().classify(&p, dir) == Class::Synced
        {
            self.promote_node(id, 0);
        }
    }

    fn promote_node(&self, id: NodeId, depth: usize) {
        let _turn = self.stage_turn(id);
        let (path, kind, perm, parent, name, open) = {
            let t = self.t();
            let Some(n) = t.get(id).filter(|n| {
                n.domain == GDomain::Local && n.attached() && n.special == Special::None
            }) else {
                return;
            };
            let Some(p) = t.rel_path(id) else { return };
            (
                p,
                n.meta.kind,
                n.meta.perm,
                n.parent,
                n.name.clone(),
                n.open.load(Relaxed),
            )
        };
        if depth > DEPTH_MAX || self.rules().classify(&path, kind == Kind::Dir) != Class::Synced {
            return;
        }
        // its handles write the overlay copy, so it moves to the host once the last one closes
        if kind == Kind::File && open > 0 {
            lock(&self.promote_later).insert(id);
            let closed = self.t().get(id).is_none_or(|n| n.open.load(Relaxed) == 0);
            if !(closed && lock(&self.promote_later).remove(&id)) {
                return;
            }
        }
        let done = match kind {
            Kind::File => {
                let Ok(fd) = sys::open_beneath(self.overlay.as_fd(), &path, OFlags::RDONLY) else {
                    return;
                };
                let r = self.writer.rename(RenameReq {
                    from: &path,
                    to: &path,
                    from_expect: Expect::Absent,
                    to_expect: Expect::Absent,
                    staging: None,
                    local: Some((fd.as_fd(), perm)),
                    discard: false,
                    meta: None,
                    over: None,
                    inside: None,
                    made: &[],
                });
                match r {
                    Ok(m) => Some(m.meta),
                    Err(e) if e.refused => return self.discard(id, parent, name, &path),
                    Err(_) => return self.unpromoted(&path),
                }
            }
            Kind::Symlink => {
                let Some(target) = self.read_local_link(&path) else {
                    return;
                };
                match self.writer.symlink(&path, &target) {
                    Ok(m) => Some(m),
                    Err(libc::EEXIST) => return self.discard(id, parent, name, &path),
                    Err(_) => return self.unpromoted(&path),
                }
            }
            Kind::Dir => match self.writer.mkdir(&path, perm) {
                Ok(m) => Some(m),
                Err(libc::EEXIST) => None,
                Err(_) => return self.unpromoted(&path),
            },
        };
        {
            let mut t = self.tw();
            if let Some(n) = t.get_mut(id) {
                n.domain = GDomain::Synced;
                if let Some(m) = done {
                    n.read_ver = m.version();
                    n.answered(m);
                }
            }
        }
        if kind == Kind::Dir {
            self.load_local(id);
            let kids: Vec<NodeId> = self
                .t()
                .get(id)
                .and_then(|n| n.children.as_ref())
                .map(|k| k.values().copied().collect())
                .unwrap_or_default();
            for c in kids {
                self.promote_node(c, depth + 1);
            }
            if let Some((dir, nm)) = path.split_last()
                && let Ok(d) = self.overlay_dir(dir, false)
            {
                let _ = crate::sys::fs::unlinkat(&d, nm, AtFlags::REMOVEDIR);
            }
        } else {
            self.remove_overlay(&path);
        }
        self.kick(vec![Effect::InvalInode(id), Effect::InvalInode(parent)]);
        self.say(NoticeKind::Promoted, path);
    }

    // the host already has this path: the guest-only copy is dropped
    fn discard(&self, id: NodeId, parent: NodeId, name: Name, path: &RelPath) {
        self.writer.lose();
        self.remove_overlay(path);
        self.tw().remove(id);
        self.kick(vec![
            Effect::InvalEntry(parent, name),
            Effect::InvalInode(parent),
        ]);
        self.say(NoticeKind::Discarded, path.clone());
    }

    // tools write a `*` .gitignore into a directory they just filled: the host keeps its copies, the guest overlays
    pub fn demote(&self, scope: &RelPath) {
        let Some(root) = self.t().resolve(scope) else {
            return;
        };
        let mut items: Vec<(NodeId, RelPath, Meta, Option<u32>)> = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            self.load_local(id);
            let t = self.t();
            let Some(n) = t
                .get(id)
                .filter(|n| n.domain == GDomain::Synced && n.attached())
            else {
                continue;
            };
            if id == root && self.rules().classify(scope, n.is_dir()) != Class::Ignored {
                return;
            }
            let Some(p) = t.rel_path(id) else { continue };
            if let Some(k) = &n.children {
                stack.extend(k.iter().filter_map(|(nm, &c)| {
                    t.get(c)
                        .is_some_and(|x| x.parent == id && x.name == *nm)
                        .then_some(c)
                }));
            }
            items.push((id, p, n.meta.clone(), n.staging));
        }
        let mut fx = Vec::new();
        let mut dirs = Vec::new();
        for (id, path, meta, staging) in items {
            let ok = self.demote_one(id, &path, &meta, staging).is_ok();
            let mut t = self.tw();
            let Some(n) = t.get_mut(id) else { continue };
            if !ok {
                let (parent, name) = (n.parent, n.name.clone());
                t.remove(id);
                fx.push(Effect::InvalEntry(parent, name));
                fx.push(Effect::InvalInode(parent));
                continue;
            }
            n.domain = GDomain::Local;
            t.end_copy(id, &mut fx);
            let Some(n) = t.get_mut(id) else { continue };
            if meta.kind == Kind::File {
                n.unacked = None;
            }
            n.page = None;
            if *n.open.get_mut() == 0
                && let Some(v) = n.read_ver.take()
            {
                fx.push(Effect::Unpin(v.hash));
            }
            if meta.kind == Kind::Dir {
                t.set_local_loaded(id);
                dirs.push((path, meta.mtime_ns));
            }
            drop(t);
            let _ = self.refresh_local(id);
            fx.push(Effect::InvalInode(id));
        }
        // children made inside each directory moved its mtime, so directories get theirs back last
        for (path, mtime) in dirs.iter().rev() {
            if let Some((d, nm)) = path.split_last()
                && let Ok(dfd) = self.overlay_dir(d, false)
            {
                let _ =
                    crate::sys::fs::utimensat(&dfd, nm, &stamps(*mtime), AtFlags::SYMLINK_NOFOLLOW);
            }
        }
        for (path, _) in &dirs {
            let id = self.t().resolve(path);
            if let Some(id) = id {
                let _ = self.refresh_local(id);
            }
        }
        self.kick(fx);
    }

    fn demote_one(
        &self,
        id: NodeId,
        path: &RelPath,
        meta: &Meta,
        staging: Option<u32>,
    ) -> Result<(), i32> {
        let (dir, name) = path.split_last().ok_or(libc::EINVAL)?;
        let d = self
            .overlay_dir(dir, true)
            .map_err(|e| crate::sys::errno::of_io(&e))?;
        match meta.kind {
            Kind::Dir => match fsops::mkdir(d.as_fd(), name, u32::from(meta.perm)) {
                Ok(()) | Err(libc::EEXIST) => Ok(()),
                Err(e) => Err(e),
            },
            Kind::Symlink => {
                let l = meta.link.as_ref().ok_or(libc::EIO)?;
                crate::sys::fs::symlinkat(l.as_str(), &d, name).map_err(|e| e.raw_os_error())
            }
            Kind::File => {
                // the host no longer serves an ignored path, so only bytes already on the guest can move
                let staged = staging.and_then(|s| self.writer.staging_fd(s));
                let blob = match (&staged, meta.version()) {
                    (None, Some(v)) if v.size > 0 => Some(
                        self.cache
                            .get(&v.hash)
                            .filter(BlobRef::is_complete)
                            .ok_or(libc::ENOENT)?,
                    ),
                    _ => None,
                };
                // a host file still without a hash was never read here, so none of its bytes are cached
                let unhashed = staged.is_none()
                    && meta.size > 0
                    && meta.hash.is_none()
                    && self.t().get(id).is_some_and(|n| n.ver != 0);
                if unhashed {
                    return Err(libc::ENOENT);
                }
                let tmp = format!("{}dm{id}", crate::proto::path::TMP_PREFIX);
                let flags = OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::WRONLY
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                let out = crate::sys::fs::openat(
                    &d,
                    tmp.as_str(),
                    flags,
                    Mode::from_bits_truncate(0o600),
                )
                .map_err(|e| e.raw_os_error())?;
                let src = staged
                    .as_ref()
                    .map(|f| f.as_fd())
                    .or(blob.as_ref().map(BlobRef::fd));
                let r = fsops::fix_mode(out.as_fd(), u32::from(meta.perm))
                    .and_then(|()| match src {
                        Some(s) => sys::clone_or_copy(s, out.as_fd())
                            .map_err(|e| crate::sys::errno::of_io(&e)),
                        None => Ok(()),
                    })
                    .and_then(|()| {
                        let ts = stamps(meta.mtime_ns);
                        crate::sys::fs::futimens(&out, &ts).map_err(|e| e.raw_os_error())
                    });
                drop(out);
                let r = r.and_then(|()| {
                    crate::sys::fs::renameat(&d, tmp.as_str(), &d, name)
                        .map_err(|e| e.raw_os_error())
                });
                if r.is_err() {
                    let _ = crate::sys::fs::unlinkat(&d, tmp.as_str(), AtFlags::empty());
                }
                r
            }
        }
    }

    fn read_local_link(&self, path: &RelPath) -> Option<LinkTarget> {
        fsops::read_link_beneath(self.overlay.as_fd(), path)
    }
}

// the kernel gives everyone who has a file open the same backing file, so only guest-only files, which nothing ever
// replaces, get one
#[derive(Default)]
struct NodeIo {
    backing: Weak<BackingId>,
    cached: u32,
}

enum Io {
    None,
    Cached,
    // cached io that first drops whatever an older version left in the page cache
    Fresh,
    Direct,
    Pass(Arc<BackingId>),
    // direct io beside others that have a backing file open: the kernel then takes no open without it
    Beside(Arc<BackingId>),
}

type Listing = Arc<Vec<(NodeId, Option<Name>)>>;

// the entries one pass over a directory handle serves; a pass restarts when the kernel rewinds to offset 0
struct Snap {
    list: Mutex<Listing>,
    // set until the first read: the listing made by opendir is that read's snapshot, so open and read list once
    fresh: AtomicBool,
}

impl Snap {
    fn new(list: Listing) -> Self {
        Snap {
            list: Mutex::new(list),
            fresh: AtomicBool::new(true),
        }
    }
}

// the snapshot tag sits above the entry index in each offset, so a cached listing is one whole snapshot
const TAG_SHIFT: u32 = 32;
const TAGS: u32 = 1 << 30;
const GIT_PASSES: usize = 4;

// one read of a directory: entries from start on, each at offset base | index + 1
struct Pass {
    list: Listing,
    base: u64,
    start: usize,
    tag: u32,
}

impl Pass {
    fn plain(list: Listing, offset: u64) -> Self {
        Pass {
            list,
            base: 0,
            start: usize::try_from(offset).unwrap_or(usize::MAX),
            tag: 0,
        }
    }
}

// a .git pass's tag, the tree stamp its snapshot was taken at if it is known whole, and the snapshot
type GitPass = (u32, Option<u64>, Listing);

// .git directories whose whole listing the kernel may serve itself, with the tree stamp it was taken at
#[derive(Default)]
struct Kept(Mutex<FxHashMap<NodeId, u64>>);

impl Kept {
    // before a lookup lets a path walk on to the directory
    fn reach(&self, dir: NodeId, now: u64, inval: impl FnOnce()) {
        let mut k = lock(&self.0);
        if k.get(&dir).is_some_and(|&s| s != now) {
            inval();
            k.remove(&dir);
        }
    }

    // before the empty read on which the kernel marks the listing it holds complete
    fn complete(&self, dir: NodeId, taken: Option<u64>, now: u64, inval: impl FnOnce()) {
        let mut k = lock(&self.0);
        if taken != Some(now) || k.get(&dir).is_some_and(|&s| s != now) {
            inval();
            k.remove(&dir);
        }
        if taken == Some(now) {
            k.insert(dir, now);
        }
    }
}

type Swap = Mutex<Option<Box<(Version, RelPath)>>>;

enum Src {
    Dir(Snap),
    Empty,
    Blob {
        path: RelPath,
        ver: Version,
        blob: OnceLock<BlobRef>,
        _pin: Option<Pin>,
        // the version a direct handle moved to when the host had replaced its own before any byte was read
        swap: Swap,
    },
    Staged {
        id: u32,
        fd: Arc<OwnedFd>,
    },
    // opened to read while it was being written
    Joined {
        fd: Arc<OwnedFd>,
        seat: Arc<Seat>,
    },
    Local {
        fd: OwnedFd,
    },
}

struct Handle {
    node: NodeId,
    io: Io,
    src: Src,
    // the round of readers it was counted in: see GNode::cached
    round: Option<u32>,
    at: Instant,
}

#[cfg(target_os = "macos")]
impl Handle {
    fn writes(&self) -> bool {
        let how = |fd: &OwnedFd| rustix::fs::fcntl_getfl(fd).ok();
        match &self.src {
            Src::Staged { .. } => true,
            Src::Local { fd } => {
                how(fd).is_some_and(|f| f.intersects(OFlags::WRONLY | OFlags::RDWR))
            }
            _ => false,
        }
    }
}

// past these bounds a directory rename between tree and overlay gets EXDEV and mv copies itself
const MOVE_ENTRIES: usize = 4096;
const MOVE_BYTES: u64 = 1 << 30;

struct Move<'a> {
    sid: NodeId,
    from: &'a RelPath,
    to: &'a RelPath,
    perm: u16,
    src: (NodeId, &'a str),
    dst: (NodeId, Name),
    replaces: Option<NodeId>,
}

// one entry below a moving directory, parents before children
struct Moved {
    id: NodeId,
    up: Option<usize>,
    rel: String,
    meta: Meta,
    expect: Expect,
    staging: Option<u32>,
    special: Special,
    local: bool,
    open: bool,
}

// whether a directory still holds what was copied of it, no more and no less
fn copied_whole(t: &GTree, root: NodeId, items: &[Moved]) -> bool {
    let live = |id: &NodeId| t.get(*id).is_some_and(|n| n.vis != Vis::PendingDelete);
    let dirs = items.iter().filter(|m| m.meta.kind == Kind::Dir);
    let held: usize = std::iter::once(root)
        .chain(dirs.map(|m| m.id))
        .filter_map(|d| t.get(d)?.children.as_ref())
        .map(|kids| kids.values().filter(|id| live(id)).count())
        .sum();
    held == items.len()
        && items.iter().all(|m| {
            let up = m.up.and_then(|i| items.get(i)).map_or(root, |u| u.id);
            t.get(m.id).filter(|_| live(&m.id)).is_some_and(|n| {
                n.parent == up
                    && m.rel.rsplit('/').next() == Some(n.name.as_str())
                    && (m.local || n.is_dir() || n.staging == m.staging && n.meta == m.meta)
            })
        })
}

// what an unlink or rmdir names, once nothing this side knows stands against it
struct Doomed {
    id: NodeId,
    domain: GDomain,
    expect: Expect,
    // other content of an unanswered new file the host may hold instead
    ours: Vec<Version>,
    came: Came,
    path: RelPath,
    meta: Meta,
    // the host is to be told
    queued: bool,
}

#[cfg(test)]
thread_local! {
    // what was in view at the name as the last delete or rename on this thread began
    static IN_VIEW: std::cell::Cell<Option<Meta>> = const { std::cell::Cell::new(None) };
}

impl Doomed {
    // sent again a delete of whatever is there could take what someone else put there since
    fn waits(&self) -> bool {
        self.queued && self.expect == Expect::Any
    }
}

// which file is at a name, and how often somebody else changed it: ever, and by when it was last known here
struct Came {
    line: (NodeId, u64),
    others: u32,
    known: Option<u32>,
}

impl Came {
    fn of(t: &GTree, id: NodeId, n: &GNode) -> Self {
        let (line, others) = (n.line(id), n.others);
        let known = t.known_here(id, n);
        Self {
            line,
            others,
            known,
        }
    }

    // it is what somebody else put there since a delete of the name, or a rename onto it, began, and so not what that
    // was to be rid of
    fn since(&self, began: Option<&Began>) -> bool {
        let was = began.filter(|b| self.is_of(b));
        was.map_or(self.known, |b| Some(b.came.others)) != Some(self.others)
    }

    // the very file that was there is, whatever it holds by now
    fn is_of(&self, began: &Began) -> bool {
        began.came.line == self.line
    }
}

// what was at a name as a delete of it, or a rename onto it, began
struct Began {
    came: Came,
    expect: Expect,
}

fn under(base: &RelPath, rel: &str) -> Result<RelPath, Errno> {
    RelPath::new(&format!("{}/{rel}", base.as_str())).map_err(|_| Errno::ENAMETOOLONG)
}

// for what a host reply just described, which always carries a file's hash
fn expect_of(m: &Meta) -> Expect {
    match m.kind {
        Kind::Dir => Expect::Dir,
        Kind::File => m.version().map_or(Expect::Any, Expect::Is),
        Kind::Symlink => Expect::Any,
    }
}

// an entry whose delete did not take it off the host comes back as the host has it
fn restore_deleted(
    t: &mut GTree,
    unlink: &Unlink,
    seen: &Seen,
    current: Option<&Meta>,
    fx: &mut Vec<Effect>,
) {
    let held = t.buried_state(unlink.stand).map(|(_, m)| m);
    let stands = held.is_some();
    let is = |kind| move |m: &Meta| m.kind == kind;
    let meta = match seen {
        Seen::File(m) => Some(m.clone()),
        Seen::Dir => current
            .cloned()
            .filter(is(Kind::Dir))
            .or(held.filter(is(Kind::Dir)))
            .or_else(|| Some(dir_meta(0o755))),
        // where it points comes with the host's word of it
        Seen::Link => held
            .filter(is(Kind::Symlink))
            .or(current.cloned().filter(is(Kind::Symlink))),
        _ => current.cloned().or(held),
    };
    let Some(meta) = meta else {
        return t.discard_buried(unlink.stand);
    };
    if !stands {
        return restore_left(t, &unlink.path, meta, fx);
    }
    t.refresh_buried(unlink.stand, meta);
    if let Some((parent, name)) = t.unbury(unlink.stand) {
        fx.push(Effect::InvalEntry(parent, name));
        fx.push(Effect::InvalInode(parent));
    }
}

// what the host said it has at a path, over what is shown there
fn show_seen(t: &mut GTree, path: &RelPath, seen: Seen, fx: &mut Vec<Effect>) {
    let n = t.resolve(path).and_then(|id| t.get(id));
    let (ver, shown) = (n.map_or(0, |n| n.latest().1), n.map(|n| n.meta.kind));
    let path = path.clone();
    let up = path.parent();
    let change = match seen {
        Seen::Gone | Seen::Ignored => Change::Remove { path },
        Seen::File(meta) => Change::Upsert { path, meta, ver },
        Seen::Dir if shown != Some(Kind::Dir) => Change::Upsert {
            path,
            meta: dir_meta(0o755),
            ver,
        },
        Seen::Dir => {
            if let Some(n) = t.resolve(&path).and_then(|id| t.get_mut(id)) {
                n.word = None;
            }
            return;
        }
        Seen::Link | Seen::Unknown => return,
    };
    t.apply(&change, fx);
    if let Some(up) = up.and_then(|p| t.resolve(&p)) {
        t.prune(up, fx);
    }
}

fn show_word(t: &mut GTree, path: &RelPath, word: &Word, fx: &mut Vec<Effect>) {
    let (path, up) = (path.clone(), path.parent());
    let change = match word.holds.clone() {
        Some((meta, ver)) => Change::Upsert { path, meta, ver },
        None => Change::Remove { path },
    };
    t.apply(&change, fx);
    if let Some(up) = up.and_then(|p| t.resolve(&p)) {
        t.prune(up, fx);
    }
}

// what the host still holds after a move it partly refused reappears at its old path
fn restore_left(t: &mut GTree, p: &RelPath, meta: Meta, fx: &mut Vec<Effect>) {
    let Some((dir, name)) = p.split_last() else {
        return;
    };
    let mut cur = ROOT;
    for c in dir.split('/').filter(|c| !c.is_empty()) {
        cur = match t.child(cur, c) {
            Some(id) => id,
            None => {
                let Ok(nm) = Name::new(c) else { return };
                let id = t.insert_dir(cur, nm.clone(), dir_meta(0o755), GDomain::Synced);
                if id == DETACHED {
                    return;
                }
                fx.push(Effect::InvalEntry(cur, nm));
                fx.push(Effect::InvalInode(cur));
                id
            }
        };
    }
    let Ok(nm) = Name::new(name) else { return };
    if t.child(cur, name).is_some() {
        return;
    }
    let dom = domain_of(&meta);
    if meta.kind == Kind::Dir {
        t.insert_dir(cur, nm.clone(), meta, dom);
    } else {
        t.insert(cur, nm.clone(), meta, dom, Vis::Live);
    }
    fx.push(Effect::InvalEntry(cur, nm));
    fx.push(Effect::InvalInode(cur));
}

// threads just told ESTALE. linux walks the path again for that, once: a second one goes to the program
#[derive(Default)]
struct SentBack {
    any: AtomicBool,
    by: Mutex<FxHashMap<u32, Instant>>,
}

impl SentBack {
    const KEPT: Duration = Duration::from_secs(1);

    fn note(&self, pid: u32) {
        let mut by = lock(&self.by);
        by.retain(|_, t| t.elapsed() < Self::KEPT);
        by.insert(pid, Instant::now());
        self.any.store(true, SeqCst);
    }

    // an open's asker is known by its thread, and all those in other containers as 0
    fn asker(&self, pid: u32) -> Asker {
        // windows asks once
        let mut again = cfg!(windows);
        if self.any.load(SeqCst) {
            let mut by = lock(&self.by);
            let was = match pid {
                0 => by.get(&0).copied(),
                _ => by.remove(&pid),
            };
            again |= was.is_some_and(|t| t.elapsed() < Self::KEPT);
            self.any.store(!by.is_empty(), SeqCst);
        }
        Asker {
            pid,
            again,
            ..Asker::default()
        }
    }
}

#[derive(Clone, Default)]
struct Asker {
    pid: u32,
    again: bool,
    // where this very open last saw its file
    at: Option<RelPath>,
    // whatever has the name now will do
    last: bool,
}

// shared, so an open that has to wait leaves the thread that serves requests and is answered from its own
pub struct GuestFs(Arc<Served>);

impl GuestFs {
    pub fn new(core: Arc<Core>) -> Self {
        GuestFs(Arc::new(Served::new(core)))
    }
}

impl GuestFs {
    // the thread that serves requests must stay free: what a request waits for may be a request itself. without a
    // thread to wait on it is answered as things are, which `job` is told
    fn aside(&self, job: impl FnOnce(&Served, bool) + Send + 'static) {
        let held = Arc::new(Mutex::new(Some(job)));
        let (fs, theirs) = (self.0.clone(), held.clone());
        let begun = std::thread::Builder::new()
            .name("proj-aside".into())
            .spawn(move || {
                let job = lock(&theirs).take();
                if let Some(job) = job {
                    job(&fs, true);
                }
            });
        let left = lock(&held).take_if(|_| begun.is_err());
        if let Some(job) = left {
            job(self, false);
        }
    }
}

impl Deref for GuestFs {
    type Target = Served;

    fn deref(&self) -> &Served {
        &self.0
    }
}

pub struct Served {
    core: Arc<Core>,
    // how many deletes and renames took note of what they are for
    #[cfg(test)]
    begun: AtomicU64,
    handles: Mutex<FxHashMap<u64, Arc<Handle>>>,
    #[cfg(target_os = "macos")]
    opens: Arc<super::opens::Opens>,
    next: AtomicU64,
    io: Mutex<FxHashMap<NodeId, NodeIo>>,
    // listings of directories read without an opendir, keyed by inode until read to the end
    lists: Mutex<FxHashMap<NodeId, Listing>>,
    // the same for .git directories, one per pass
    git_passes: Mutex<FxHashMap<NodeId, Vec<GitPass>>>,
    kept: Kept,
    next_tag: AtomicU32,
    pass: bool,
    no_backing: AtomicBool,
    sent_back: SentBack,
    // the backing file the injector was given with its open, until it lets go
    inj_backing: Mutex<Option<Arc<BackingId>>>,
    no_opendir: bool,
    noflush: bool,
    hold: Mutex<Option<Hold>>,
    // git index blob to the guest view of it, or to itself when no view applies
    views: Mutex<FxHashMap<Hash32, Version>>,
    // whether a guarded .git file's version passed the guard at that path
    git_verdicts: Mutex<FxHashMap<(Hash32, RelPath), bool>>,
}

thread_local! {
    static BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn read_into(len: usize, f: impl FnOnce(&mut [u8]) -> Result<usize, Errno>, reply: ReplyData) {
    BUF.with_borrow_mut(|b| {
        if b.len() < len {
            b.resize(len, 0);
        }
        let Some(dst) = b.get_mut(..len) else {
            return reply.error(Errno::EIO);
        };
        match f(dst) {
            Ok(n) => reply.data(dst.get(..n).unwrap_or_default()),
            Err(e) => reply.error(e),
        }
    });
}

// a blob read answered from the memory tier hands its shared bytes to the reply as they are
fn serve_blob(b: &BlobRef, off: u64, len: usize, reply: ReplyData) {
    match b.ram_slice(off, len) {
        Some(s) => reply.data(s.bytes()),
        None => read_into(len, |dst| b.read_at(dst, off).map_err(en), reply),
    }
}

#[cfg(target_os = "linux")]
fn fopen(io: &Io) -> FopenFlags {
    match io {
        Io::Cached => FopenFlags::FOPEN_KEEP_CACHE,
        Io::Fresh => FopenFlags::empty(),
        Io::Direct => FopenFlags::FOPEN_DIRECT_IO,
        // the kernel fails a passthrough open with EIO for any other flag, KEEP_CACHE included
        Io::Beside(_) => FopenFlags::FOPEN_DIRECT_IO,
        Io::None | Io::Pass(_) => FopenFlags::empty(),
    }
}

// winfsp caches by volume, not by open, and drops a file's pages when the guest invalidates it
#[cfg(windows)]
fn fopen(_io: &Io) -> FopenFlags {
    FopenFlags::empty()
}

// fskit does not drop a kept page cache on invalidation, so it is never kept across opens
#[cfg(target_os = "macos")]
fn fopen(io: &Io) -> FopenFlags {
    match io {
        Io::Direct | Io::Beside(_) => FopenFlags::FOPEN_DIRECT_IO,
        Io::Cached | Io::Fresh | Io::None | Io::Pass(_) => FopenFlags::empty(),
    }
}

impl Served {
    fn new(core: Arc<Core>) -> Self {
        Self {
            core,
            #[cfg(test)]
            begun: AtomicU64::new(0),
            handles: Mutex::new(FxHashMap::default()),
            #[cfg(target_os = "macos")]
            opens: Arc::default(),
            next: AtomicU64::new(INJ_FH + 1),
            io: Mutex::new(FxHashMap::default()),
            lists: Mutex::new(FxHashMap::default()),
            git_passes: Mutex::new(FxHashMap::default()),
            kept: Kept::default(),
            next_tag: AtomicU32::new(0),
            pass: false,
            no_backing: AtomicBool::new(false),
            sent_back: SentBack::default(),
            inj_backing: Mutex::new(None),
            no_opendir: false,
            noflush: false,
            hold: Mutex::new(None),
            views: Mutex::new(FxHashMap::default()),
            git_verdicts: Mutex::new(FxHashMap::default()),
        }
    }

    fn hold_truncate(&self, node: NodeId, sid: u32) {
        let held = (node, sid, Instant::now() + TRUNC_HOLD);
        let mut g = lock(&self.hold);
        if g.is_none() {
            let (tx, rx) = crossbeam_channel::unbounded();
            let core = self.core.clone();
            let spawned = std::thread::Builder::new()
                .name("proj-trunc".into())
                .spawn(move || hold_loop(&core, &rx));
            if let Ok(join) = spawned {
                *g = Some(Hold { tx, join });
            }
        }
        let sent = g.as_ref().is_some_and(|h| h.tx.send(held).is_ok());
        drop(g);
        if !sent {
            self.core.fire_deferred(node, sid);
        }
    }

    // the act says what the request asks for: only where the process id cannot tell requests apart is it looked at
    #[cfg(target_os = "linux")]
    #[inline]
    fn is_inj(&self, req: &Request, _act: Act<'_>) -> bool {
        self.core.inj.get().is_some_and(|i| i.is_self(req.pid()))
    }

    // the startup self-test drives the mount from the injector thread and must be served as a user
    #[cfg(target_os = "macos")]
    fn is_inj(&self, req: &Request, act: Act<'_>) -> bool {
        !coherence::PROBE.active()
            && self
                .core
                .inj
                .get()
                .is_some_and(|i| i.recognises(req.pid(), &act))
    }

    #[cfg(unix)]
    fn reached(&self, node: NodeId) {
        if let Some(i) = self.core.inj.get() {
            i.reached(node);
        }
    }

    // a move of the injector's that the kernel starts over again and again, as what it has at the name is not what it
    // is told: something else that was there
    #[cfg(target_os = "macos")]
    fn over_again(&self, t: &GTree, inj: bool, parent: NodeId, name: &str) -> Option<NodeId> {
        let inj = self.core.inj.get().filter(|_| inj)?;
        let (id, born) = inj.asked(parent, name, || t.once_there(parent, name))?;
        t.get(id).filter(|n| n.r#gen == born).map(|_| id)
    }

    // a delete that only the kernel is to act on
    #[cfg(target_os = "macos")]
    fn drops(&self, parent: NodeId, name: &OsStr) -> bool {
        let act = Act::Drop(parent, name.as_encoded_bytes());
        self.core.inj.get().is_some_and(|i| i.drops(&act))
    }

    // no injector runs on windows: host changes reach it as change notifications, never as requests
    #[cfg(windows)]
    #[inline]
    fn is_inj(&self, _req: &Request, _act: Act<'_>) -> bool {
        false
    }

    fn add_handle(&self, h: Handle) -> u64 {
        let fh = self.next.fetch_add(1, Relaxed);
        lock(&self.handles).insert(fh, Arc::new(h));
        fh
    }

    fn handle(&self, fh: u64) -> Option<Arc<Handle>> {
        lock(&self.handles).get(&fh).cloned()
    }

    #[cfg(target_os = "macos")]
    fn written(h: &Handle) -> bool {
        match &h.src {
            Src::Staged { .. } => true,
            Src::Local { fd } => rustix::fs::fcntl_getfl(fd)
                .is_ok_and(|how| how.intersects(OFlags::WRONLY | OFlags::RDWR)),
            _ => false,
        }
    }

    // what the kernel has of a file that it closes for good, which it notes once this is answered
    #[cfg(target_os = "macos")]
    fn closed_with(core: &Core, h: &Handle, root: &OwnedFd) -> Option<(i64, u64)> {
        // it can be given another name just then, and one that lost its name is found there for a moment yet
        let mut asked = (0..2).map(|_| {
            let path = core.t().rel_path(h.node).or_else(|| match &h.src {
                Src::Staged { id, .. } => core.writer.path_of(*id),
                _ => None,
            })?;
            super::dates::of(root, h.node, &path)
        });
        asked.find_map(|d| d)
    }

    // the module asks for a flush as the kernel closes a file for good. a guest's own file takes the kernel's date
    #[cfg(target_os = "macos")]
    fn keep_date(&self, node: NodeId, fd: &OwnedFd, has: Option<(i64, u64)>) {
        let dated = || sys::stat_key(fd.as_fd()).map(|k| k.mtime_ns).ok();
        let Some(at) = dated() else { return };
        self.core.t().note(node);
        if let Some((d, _)) = has.filter(|&(d, _)| d != at && dated() == Some(at)) {
            let mut to = stamps(d);
            to.last_access.tv_nsec = rustix::fs::UTIME_OMIT;
            let _ = crate::sys::fs::futimens(fd, &to);
        }
    }

    // the kernel is asked before the save, which can take the file's name away and be long about it
    #[cfg(target_os = "macos")]
    fn close_written(&self, h: &Arc<Handle>) -> Result<(), Errno> {
        let dates = self.core.inj.get().and_then(|i| i.dates_soon());
        let has = dates.and_then(|dates| {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (core, h) = (self.core.clone(), h.clone());
            let waited = Arc::new(AtomicBool::new(true));
            let waits = waited.clone();
            dates.ask(Box::new(move |root| {
                let ask = || Self::closed_with(&core, &h, root?);
                let mut has = ask();
                // what somebody else asked for meanwhile can have been answered with the copy's own yet
                for _ in 0..LOOK_TRIES {
                    let Some(now) = has.filter(|_| matches!(h.src, Src::Staged { .. })) else {
                        break;
                    };
                    let mut t = core.tw();
                    if !waits.load(Relaxed) {
                        break;
                    }
                    t.tell(h.node, now);
                    drop(t);
                    has = ask().or(has);
                    if has == Some(now) {
                        break;
                    }
                }
                let _ = tx.send(has);
            }));
            let has = rx.recv_timeout(super::dates::STUCK);
            // an answer after this is of a file that can have been written to since
            waited.store(false, Relaxed);
            has.ok()?
        });
        if let Src::Local { fd } = &h.src {
            self.keep_date(h.node, fd, has);
        }
        self.flushed(h, has)
    }

    fn flushed(&self, h: &Handle, has: Option<(i64, u64)>) -> Result<(), Errno> {
        let r = match &h.src {
            Src::Staged { id, .. } => self.core.save_closed(h.node, *id, has),
            _ => Ok(()),
        };
        r.and(self.core.take_werr(h.node))
    }

    fn loosen(&self, id: NodeId) {
        if cfg!(target_os = "macos")
            && let Some(n) = self.core.t().get(id)
        {
            n.loosen();
        }
    }

    // what a program set is told from here on, whatever the host answers and whoever opens the file meanwhile. false
    // for a file that is not held and that the kernel can have closed since
    #[cfg(target_os = "macos")]
    fn tell_date(&self, id: NodeId, held: bool) -> bool {
        let sid = self.core.t().get(id).and_then(|n| n.staging);
        let copy = sid.and_then(|s| self.core.writer.staged_stat(s));
        let mut t = self.core.tw();
        let Some(n) = t.get(id) else { return true };
        if !held && n.noted.load(Relaxed) {
            return !n.attached();
        }
        let own = (n.meta.mtime_ns, n.kernel_size());
        t.tell(id, copy.map_or(own, |k| (k.mtime_ns, k.size)));
        true
    }

    // held open by its writer, as far as is known here
    #[cfg(target_os = "macos")]
    fn is_written(&self, id: NodeId) -> bool {
        let t = self.core.t();
        t.get(id)
            .is_some_and(|n| n.staging.is_some() && !n.noted.load(Relaxed))
    }

    #[cfg(target_os = "macos")]
    fn hold(&self, id: NodeId) -> Option<Receiver<Option<HeldOpen>>> {
        let t = self.core.t();
        t.get(id)
            .filter(|n| t.replaces() && n.meta.kind == Kind::File)?;
        drop(t);
        self.core.inj.get()?.hold(id, self.is_cold(id))
    }

    // whether a program has the file open to write
    #[cfg(target_os = "macos")]
    fn has_writer(&self, id: NodeId) -> bool {
        let h = lock(&self.handles);
        h.values().any(|h| h.node == id && h.writes())
    }

    // what is being written needs no thread that waits, unless its last writer closes it meanwhile. gives back what is
    // not answered yet, with the file it is set on already
    #[cfg(target_os = "macos")]
    fn set_written(
        &self,
        ino: NodeId,
        fh: Option<FileHandle>,
        set: impl Fn(&Served, NodeId) -> Result<(), Errno>,
        reply: ReplyAttr,
    ) -> Option<(Option<NodeId>, ReplyAttr)> {
        let id = self.meant(ino);
        if !self.is_written(id) {
            return Some((None, reply));
        }
        let r = set(self, id);
        if r.is_ok() && self.tell_date(id, false) {
            self.reply_attrs(ino, fh, None, reply);
            return None;
        }
        if let Err(e) = r
            && e != Errno::ENOENT
        {
            reply.error(e);
            return None;
        }
        Some((r.is_ok().then_some(id), reply))
    }

    // sets a date or length on a file that is held open until the kernel has taken it. `done`: it is set already, on a
    // file nobody held. the kernel can want this answered before it lets the file be opened, so that is not waited for
    // without end until then. nor does it let one be closed before: whatever was opened here is let go after the answer
    #[cfg(target_os = "macos")]
    fn set_held(
        &self,
        id: NodeId,
        fh: Option<FileHandle>,
        mut done: Option<NodeId>,
        set: impl Fn(&Served, NodeId) -> Result<(), Errno>,
        wait: bool,
        reply: ReplyAttr,
    ) {
        let mut opened = Vec::new();
        let mut end = Err(Errno::ENOENT);
        for _ in 0..LOOK_TRIES {
            let at = done.unwrap_or_else(|| self.meant(id));
            let held = self.hold(at).filter(|_| wait);
            let early = held.as_ref().and_then(|h| self.held(h));
            let late = held.filter(|_| early.is_none());
            opened.push((at, early.flatten(), late));
            end = match done.take() {
                Some(_) => Ok(at),
                None => set(self, at).map(|()| at),
            };
            // it lost its name in the meantime
            if end != Err(Errno::ENOENT) || self.meant(id) == at {
                break;
            }
        }
        match end {
            Ok(at) => {
                self.tell_date(at, true);
                self.reply_attrs(id, fh, None, reply);
            }
            Err(e) => reply.error(e),
        }
        for (at, early, late) in opened {
            if let Some(h) = early.or_else(|| late?.recv().ok().flatten()) {
                self.let_go(at, &h);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn held(&self, held: &Receiver<Option<HeldOpen>>) -> Option<Option<HeldOpen>> {
        self.core.inj.get()?.dates()?.wait(held)
    }

    // whether reading it would have to wait for the host
    #[cfg(target_os = "macos")]
    fn is_cold(&self, id: NodeId) -> bool {
        self.core.t().get(id).is_some_and(|n| {
            let here = |v: Version| self.core.cache.has_verified(&v.hash);
            n.domain != GDomain::Local && n.staging.is_none() && !n.meta.version().is_some_and(here)
        })
    }

    // the kernel has taken what a program set, and may close the file
    #[cfg(target_os = "macos")]
    fn let_go(&self, id: NodeId, held: &HeldOpen) {
        let until = Instant::now() + SHOW_LAG;
        while let (Some(has), Ok((a, ..))) = (held.has(), self.core.live_attr(id))
            && has != (a.size, ns_of(a.mtime))
            && Instant::now() < until
        {
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    // attributes of an overlay node with no name left, from any handle still open on it
    fn open_local_stat(
        &self,
        node: NodeId,
        fh: Option<FileHandle>,
    ) -> Option<(FileAttr, Duration)> {
        let h = fh
            .and_then(|f| self.handle(f.0))
            .filter(|h| h.node == node)
            .or_else(|| {
                lock(&self.handles)
                    .values()
                    .find(|h| h.node == node && matches!(h.src, Src::Local { .. }))
                    .cloned()
            })?;
        let Src::Local { fd } = &h.src else {
            return None;
        };
        let st = fsops::stat_fd(fd.as_fd()).ok()?;
        let t = self.core.t();
        let n = t.get(node)?;
        Some((self.core.stat_attr(node, n, &st), ttl_of(n)))
    }

    // one backing file per inode at a time; direct io is only legal once the kernel has dropped the old one
    fn choose_io(
        &self,
        node: NodeId,
        src: &Src,
        mk: &dyn Fn(BorrowedFd<'_>) -> io::Result<BackingId>,
    ) -> Io {
        let own = match src {
            Src::Local { fd } => Some(fd.as_fd()),
            _ => None,
        };
        let mut m = lock(&self.io);
        let e = m.entry(node).or_default();
        if let Some(b) = e.backing.upgrade() {
            return own.map_or_else(|| Io::Beside(b.clone()), |_| Io::Pass(b.clone()));
        }
        if self.pass
            && e.cached == 0
            && self.core.passthrough.load(Relaxed)
            && !self.no_backing.load(Relaxed)
            && let Some(fd) = own
        {
            match mk(fd) {
                Ok(b) => {
                    let b = Arc::new(b);
                    e.backing = Arc::downgrade(&b);
                    return Io::Pass(b);
                }
                // a stacked or unsupported backing filesystem refuses every file on it alike
                Err(err) => match err.raw_os_error() {
                    Some(libc::EPERM) => self.core.passthrough.store(false, Relaxed),
                    Some(libc::ELOOP | libc::EOPNOTSUPP | libc::EINVAL) => {
                        self.no_backing.store(true, Relaxed)
                    }
                    _ => {}
                },
            }
        }
        e.cached += 1;
        Io::Cached
    }

    // the backing file someone has this file open with
    fn backing(&self, node: NodeId) -> Option<Arc<BackingId>> {
        lock(&self.io).get(&node)?.backing.upgrade()
    }

    fn direct_io(&self, node: NodeId) -> Io {
        self.backing(node).map_or(Io::Direct, Io::Beside)
    }

    fn listing(&self, ino: NodeId) -> Result<Listing, Errno> {
        self.listing_at(ino).map(|(l, _, _)| l)
    }

    // the listing, the tree stamp it was taken at, and whether it is a .git directory's
    fn listing_at(&self, ino: NodeId) -> Result<(Listing, u64, bool), Errno> {
        self.core.load_local(ino);
        let mut list = Vec::new();
        let t = self.core.t();
        let git = match t.get(ino) {
            Some(n) if n.is_dir() => n.domain == GDomain::GitRo,
            Some(_) => return Err(Errno::ENOTDIR),
            None => return Err(Errno::ENOENT),
        };
        // as lookups do there: git rescans objects/pack for the pack a repack just replaced
        if git {
            t.list_now(ino, &mut list);
        } else {
            t.list(ino, &mut list);
        }
        Ok((Arc::new(list), t.stamp(), git))
    }

    // without opendir the kernel caches every listing, so a .git one is read in tagged passes: see Kept
    fn dir_pass(&self, ino: NodeId, fh: u64, offset: u64) -> Result<Pass, Errno> {
        if fh != INJ_FH || !self.no_opendir {
            return Ok(Pass::plain(self.dir_list(ino, fh, offset)?, offset));
        }
        let tag = u32::try_from(offset >> TAG_SHIFT).unwrap_or(u32::MAX);
        let start = usize::try_from(offset & u64::from(u32::MAX)).unwrap_or(usize::MAX);
        if tag != 0 {
            let held = lock(&self.git_passes)
                .get(&ino)
                .and_then(|v| v.iter().find(|p| p.0 == tag))
                .map(|p| p.2.clone());
            if let Some(list) = held {
                return Ok(Pass {
                    list,
                    base: u64::from(tag) << TAG_SHIFT,
                    start,
                    tag,
                });
            }
            // the kernel may already hold the start of the lost snapshot, so this pass never counts as current
            let (list, _, _) = self.listing_at(ino)?;
            return Ok(self.git_pass(ino, list, None, start));
        }
        if offset != 0 {
            return Ok(Pass::plain(self.dir_list(ino, fh, offset)?, offset));
        }
        let (list, stamp, git) = self.listing_at(ino)?;
        if git {
            return Ok(self.git_pass(ino, list, Some(stamp), 0));
        }
        lock(&self.lists).insert(ino, list.clone());
        Ok(Pass::plain(list, 0))
    }

    fn git_pass(&self, dir: NodeId, list: Listing, stamp: Option<u64>, start: usize) -> Pass {
        let tag = self.next_tag.fetch_add(1, Relaxed) % TAGS + 1;
        let mut m = lock(&self.git_passes);
        let v = m.entry(dir).or_default();
        if v.len() >= GIT_PASSES {
            v.remove(0);
        }
        v.push((tag, stamp, list.clone()));
        Pass {
            list,
            base: u64::from(tag) << TAG_SHIFT,
            start,
            tag,
        }
    }

    // the empty read that ends a tagged pass
    fn git_end(&self, dir: NodeId, tag: u32, now: u64) {
        let taken = {
            let mut m = lock(&self.git_passes);
            let v = m.get_mut(&dir);
            let taken = v.and_then(|v| {
                let i = v.iter().position(|p| p.0 == tag)?;
                Some(v.remove(i).1)
            });
            if m.get(&dir).is_some_and(Vec::is_empty) {
                m.remove(&dir);
            }
            taken.flatten()
        };
        self.kept
            .complete(dir, taken, now, || self.drop_listing(dir));
    }

    // inode invalidations wait on page locks, and a directory's pages are never locked across a request
    fn drop_listing(&self, dir: NodeId) {
        self.core.inval.wait().inode(dir);
    }

    // the kernel reuses a handle for a rewound read, so offset 0 relists; fh 0 means opendir was skipped
    fn dir_list(&self, ino: NodeId, fh: u64, offset: u64) -> Result<Listing, Errno> {
        if fh != INJ_FH {
            let h = self.handle(fh);
            let Some(Handle {
                src: Src::Dir(snap),
                ..
            }) = h.as_deref()
            else {
                return Err(Errno::EBADF);
            };
            let first = snap.fresh.swap(false, Relaxed);
            if offset != 0 || first {
                return Ok(lock(&snap.list).clone());
            }
            let l = self.listing(ino)?;
            *lock(&snap.list) = l.clone();
            return Ok(l);
        }
        if offset != 0
            && let Some(l) = lock(&self.lists).get(&ino)
        {
            return Ok(l.clone());
        }
        let l = self.listing(ino)?;
        lock(&self.lists).insert(ino, l.clone());
        Ok(l)
    }

    // a tagged pass ends on the empty read after its last entry, the one the kernel completes its cache on
    fn dir_read(&self, ino: NodeId, fh: u64, p: &Pass, end: bool, now: u64) {
        if p.tag == 0 {
            if end {
                self.dir_done(ino, fh, &p.list);
            }
        } else if p.start >= p.list.len() + 2 {
            self.git_end(ino, p.tag, now);
        }
    }

    fn dir_done(&self, ino: NodeId, fh: u64, l: &Listing) {
        if fh == INJ_FH {
            let mut m = lock(&self.lists);
            if m.get(&ino).is_some_and(|x| Arc::ptr_eq(x, l)) {
                m.remove(&ino);
            }
        }
    }

    fn close_handle(&self, h: Arc<Handle>) {
        let node = h.node;
        let seat = match &h.src {
            Src::Joined { seat, .. } => Some(seat.clone()),
            _ => None,
        };
        let round = h.round;
        let cached = matches!(h.io, Io::Cached | Io::Fresh);
        let dir = matches!(h.src, Src::Dir(_));
        drop(h);
        // a copy ends under the write lock and counts the readers whose seat is still taken
        let round = seat.map_or(round, |s| {
            let _t = self.core.t();
            let r = s.round();
            drop(s);
            r
        });
        self.uncache(node, round);
        if !dir {
            let mut m = lock(&self.io);
            if let Some(e) = m.get_mut(&node) {
                if cached {
                    e.cached = e.cached.saturating_sub(1);
                }
                if e.cached == 0 && e.backing.strong_count() == 0 {
                    m.remove(&node);
                }
            }
            drop(m);
            self.core.drop_open(node);
        }
    }

    // the last reader of a version another one waits behind lets the notify thread move the kernel on
    fn uncache(&self, id: NodeId, round: Option<u32>) {
        let Some(round) = round else { return };
        let moved = self.core.t().get(id).is_some_and(|n| {
            // a round only ends under the write lock, so no reader of it is counted down twice
            n.round == round
                && n.cached.fetch_sub(1, Relaxed) == 1
                && n.kernel_ver() != n.meta.version()
        });
        if moved {
            self.core.kick(vec![Effect::Reshow(id)]);
        }
    }

    // answers an open, or hands it back while the kernel cannot show the version it would read
    fn try_open(
        &self,
        id: NodeId,
        flags: OpenFlags,
        who: &Asker,
        reply: ReplyOpen,
        last: bool,
    ) -> Option<ReplyOpen> {
        let mut later = None;
        self.open_file(id, flags, who, reply, (!last).then_some(&mut later));
        later
    }

    fn open_waiting(&self, id: NodeId, flags: OpenFlags, mut who: Asker, mut reply: ReplyOpen) {
        who.at = self.core.t().rel_path(id).or(who.at);
        let until = Instant::now() + SHOW_LAG * 2;
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            self.core.await_made(id, until);
        }
        loop {
            self.core.await_shown(id, until);
            match self.try_open(id, flags, &who, reply, Instant::now() >= until) {
                Some(r) => reply = r,
                None => return,
            }
        }
    }

    // the kernel came by a name that another file has since: it has to walk the path again to find that
    fn walk_again(
        &self,
        id: NodeId,
        flags: OpenFlags,
        who: &Asker,
        reply: ReplyOpen,
        later: Option<&mut Option<ReplyOpen>>,
    ) {
        // the other one takes the name once the change made here is through
        if self.core.t().get(id).is_some_and(|n| n.held.is_some()) {
            drop(self.core.stage_turn(id));
        }
        let (synced, here, path) = {
            let t = self.core.t();
            let synced = t.get(id).is_some_and(|n| n.domain == GDomain::Synced);
            let path = t.rel_path(id);
            let now = || t.taken_by(id).and_then(|n| t.rel_path(n));
            (synced, synced && path.is_some(), path.or_else(now))
        };
        if let Some(l) = later.filter(|_| here && PARKS) {
            *l = Some(reply);
            return;
        }
        // at once: the rename that shows the kernel the new file may be waiting for this very open
        #[cfg(target_os = "macos")]
        let spent = match self.core.redrive(id, who.pid) {
            Some(true) => return reply.error(Errno::REDRIVE),
            sent_back => sent_back.is_some(),
        };
        #[cfg(not(target_os = "macos"))]
        let spent = false;
        let again = who.again || spent;
        let at = path.or_else(|| who.at.clone());
        let reads = flags.acc_mode() == OpenAccMode::O_RDONLY && flags.0 & libc::O_TRUNC == 0;
        if again && !who.last && reads && synced && at.is_some() {
            let who = Asker {
                at,
                last: true,
                ..who.clone()
            };
            return self.open_file(id, flags, &who, reply, None);
        }
        self.sent_back.note(who.pid);
        // macos goes back to the path only for a file that is not there and may be made, as one that is emptied to be
        // saved. any other writer would take it for a missing file
        reply.error(
            if cfg!(target_os = "macos") && flags.0 & libc::O_TRUNC != 0 {
                Errno::ENOENT
            } else {
                Errno::ESTALE
            },
        )
    }

    // for an open that finds its file replaced once more after the walk: the version the kernel has the length of, or
    // what has the name by now
    fn any_version(&self, id: NodeId, at: &RelPath) -> Result<Version, Errno> {
        let until = Instant::now() + WAIT;
        let (sized, own) = {
            let t = self.core.t();
            let n = t.get(id).ok_or(Errno::ESTALE)?;
            let sized = n.kernel_ver().filter(|_| !n.size_pending);
            (sized, n.meta.version())
        };
        // macos reads a file it closed before up to the length that had
        let told = self
            .core
            .last_attr(id)
            .filter(|_| cfg!(target_os = "macos"));
        let fits = |v: &Version| told.as_ref().is_none_or(|(a, _)| a.size == v.size);
        let big = |v: &Version| v.size > u64::from(IO_MAX);
        if let Some(v) = sized.filter(|v| self.core.cache.has_verified(&v.hash)) {
            return Ok(v);
        }
        let mut ver = own.filter(|v| !big(v));
        loop {
            let seen = TREE_BELL.epoch();
            if let Some(v) = ver {
                match self.core.cache.fetch_whole(&v.hash, at, v.size, until) {
                    Ok(_) => return Ok(v),
                    Err(crate::sys::errno::ESTALE) if Instant::now() < until => {}
                    Err(e) => return Err(en(e)),
                }
            }
            let now = self.core.t().resolve(at).ok_or(Errno::ESTALE)?;
            let next = self.core.version_or_new(now, until)?.ok_or(Errno::ESTALE)?;
            if !fits(&next) {
                return Err(Errno::ESTALE);
            }
            // such a file is read piece by piece, by a handle that follows it until the first
            if big(&next) {
                return Ok(next);
            }
            if ver == Some(next) {
                tree_wait(seen, until.min(Instant::now() + STALE_BEAT));
            }
            ver = Some(next);
        }
    }

    // a guest's own file by the name it has, or the one that had it a moment ago. that takes no writes while the
    // kernel can still find the other
    fn open_own(&self, id: NodeId, flags: OpenFlags, again: bool) -> Option<io::Result<OwnedFd>> {
        let how = Self::local_flags(flags.0);
        let reads = flags.acc_mode() == OpenAccMode::O_RDONLY && flags.0 & libc::O_TRUNC == 0;
        let _still = self.core.names_stand();
        let path = self.core.t().rel_path(id);
        match path {
            Some(p) => Some(sys::open_beneath(self.core.overlay.as_fd(), &p, how)),
            None if reads || again => self.core.open_last(id, how).map(Ok),
            None => None,
        }
    }

    fn serve_own(&self, id: NodeId, fd: OwnedFd, reply: ReplyOpen) {
        self.core.t().add_open(id);
        let src = Src::Local { fd };
        let io = self.choose_io(id, &src, &|fd| reply.open_backing(fd));
        let h = Handle {
            node: id,
            io,
            src,
            round: None,
            at: Instant::now(),
        };
        self.reply_new(reply, h);
    }

    fn open_file(
        &self,
        id: NodeId,
        flags: OpenFlags,
        who: &Asker,
        reply: ReplyOpen,
        later: Option<&mut Option<ReplyOpen>>,
    ) {
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        if write {
            self.core.ready_rules();
        }
        #[cfg(target_os = "linux")]
        if write && self.core.inj.get().is_some_and(|i| i.lends(id)) {
            return reply.error(Errno::EACCES);
        }
        let trunc = flags.0 & libc::O_TRUNC != 0;
        let switching = |id| self.core.inval.get().is_some_and(|k| k.switching(id));
        let (domain, meta, staging, path, parent, settled, seen, mut round) = {
            let t = self.core.t();
            // macos goes on finding a name until it is told to drop it, and git fails when stat and open disagree
            let found = |n: &GNode| {
                n.vis != Vis::PendingDelete
                    || cfg!(target_os = "macos")
                        && !write
                        && n.domain == GDomain::GitRo
                        && n.meta
                            .version()
                            .is_some_and(|v| self.core.cache.has_verified(&v.hash))
            };
            let Some(n) = t.get(id).filter(|n| found(n)) else {
                #[cfg(target_os = "macos")]
                if let Some(born) = t.went_with_its_name(id)
                    && self.core.redrive_soon((id, born), who.pid)
                {
                    return reply.error(Errno::REDRIVE);
                }
                return reply.error(Errno::ENOENT);
            };
            if n.meta.kind != Kind::File {
                return reply.error(if n.is_dir() {
                    Errno::EISDIR
                } else {
                    Errno::ELOOP
                });
            }
            // a reopen of the version the page cache already holds changes nothing but the open count
            let settled = !write
                && !trunc
                && n.domain != GDomain::Local
                && n.staging.is_none()
                && n.read_ver.is_some()
                && n.read_ver == n.meta.version()
                && n.page == n.meta.hash
                && n.kernel_ver() == n.meta.version()
                && !n.size_pending
                && !switching(id)
                && (n.meta.size > u64::from(IO_MAX)
                    || n.meta
                        .version()
                        .is_some_and(|v| self.core.cache.has_verified(&v.hash)));
            let round = settled.then(|| {
                t.add_open(id);
                n.cached.fetch_add(1, Relaxed);
                n.round
            });
            (
                n.domain,
                n.meta.clone(),
                n.staging,
                t.rel_path(id),
                n.parent,
                settled,
                n.read_ver.is_some() || n.edited,
                round,
            )
        };
        let cached = |v: Option<Version>| v.is_some_and(|v| self.core.cache.has_verified(&v.hash));
        let gone = path.is_none() && who.last;
        let path = match path.or_else(|| who.at.clone().filter(|_| gone)) {
            Some(p) => p,
            // the name was replaced while the kernel opened it: the found inode still reads its own content, as a local file would
            None if !write
                && !trunc
                && matches!(domain, GDomain::Synced | GDomain::GitRo)
                && staging.is_none()
                && cached(meta.version()) =>
            {
                RelPath::root()
            }
            None => {
                if domain == GDomain::Local
                    && let Some(Ok(fd)) = self.open_own(id, flags, who.again)
                {
                    return self.serve_own(id, fd, reply);
                }
                if settled {
                    self.uncache(id, round);
                    self.core.drop_open(id);
                }
                return self.walk_again(id, flags, who, reply, later);
            }
        };
        if domain == GDomain::GitRo && (write || trunc) {
            if let Err(e) = self.core.git_busy(domain) {
                return reply.error(e);
            }
            if self.core.change_domain(domain) == GDomain::GitRo {
                return reply.error(Errno::EROFS);
            }
        }
        // after a refused delete, truncating fails once; reading the file shows what the host kept
        if trunc && self.core.writer.take_refused_name(&path) {
            return reply.error(en(REFUSED));
        }
        if !write {
            self.core.writer.take_refused_name(&path);
        }
        // the kernel writes at the end it knows of
        #[cfg(target_os = "linux")]
        if write
            && domain == GDomain::Synced
            && staging.is_none()
            && later.is_some()
            && (self.core.appearing(id)
                || !trunc && (switching(id) || self.core.t().get(id).is_some_and(GNode::behind)))
        {
            if let Some(l) = later {
                *l = Some(reply);
            }
            return;
        }
        let (mut keep, mut direct) = (true, false);
        let mut joined = None;
        if staging.is_some() && !write && !trunc && domain != GDomain::Local {
            joined = self.join_copy(id);
            // the copy ended since it was seen
            if joined.is_none() {
                return self.open_file(id, flags, who, reply, later);
            }
        }
        if domain == GDomain::Local {
            return match self.open_own(id, flags, who.again) {
                Some(Ok(fd)) => self.serve_own(id, fd, reply),
                Some(Err(e)) => reply.error(eio(&e)),
                None => self.walk_again(id, flags, who, reply, later),
            };
        }
        let src = if let Some(joined) = joined {
            joined
        } else if write || trunc {
            // a write that keeps the file starts from the host's bytes, which the guard sees first
            if !trunc && staging.is_none() && gitguard::guard(&path) != Guard::Free {
                match self.base_of(id, &meta) {
                    Ok(Some(v)) => {
                        if let Err(e) = self.git_guard(&path, v) {
                            // a writer told there is no such file would make it anew over the host's
                            let todo = gitguard::guard(&path) == Guard::Todo;
                            return reply.error(if todo { Errno::EIO } else { e });
                        }
                    }
                    Ok(None) => {}
                    Err(e) if e == Errno::ESTALE => {
                        return self.walk_again(id, flags, who, reply, later);
                    }
                    Err(e) => return reply.error(e),
                }
            }
            match self.open_staged(
                id,
                OpenW {
                    path: &path,
                    base: meta.version(),
                    perm: meta.perm,
                    trunc,
                    staging,
                    over: None,
                },
                later.is_some(),
            ) {
                Ok((sid, fd)) => {
                    #[cfg(target_os = "macos")]
                    self.core.await_zeroed(id);
                    // writes land in the page cache under no blob, so the next read-only open drops it
                    if let Some(n) = self.core.tw().get_mut(id) {
                        n.page = None;
                    }
                    Src::Staged { id: sid, fd }
                }
                Err(e) if e == Errno::ESTALE => {
                    return self.walk_again(id, flags, who, reply, later);
                }
                Err(e) => return reply.error(e),
            }
        } else {
            let known = match meta.version() {
                _ if gone => match self.any_version(id, &path) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        if settled {
                            self.uncache(id, round);
                            self.core.drop_open(id);
                        }
                        return reply.error(e);
                    }
                },
                Some(v) => Some(v),
                // resolving inline fills the cache for a small file in the same round trip
                None => {
                    if domain == GDomain::Synced
                        && !settled
                        && !seen
                        && meta.size <= INLINE_MAX as u64
                    {
                        self.core
                            .prefetch
                            .open_batch(parent, id, Instant::now() + WAIT);
                    }
                    match self.core.version_or_new(id, Instant::now() + WAIT) {
                        Ok(v) => v,
                        Err(e) if e == Errno::ESTALE => {
                            return self.walk_again(id, flags, who, reply, later);
                        }
                        Err(e) => return reply.error(e),
                    }
                }
            };
            let Some(ver) = known else {
                if meta.size != 0 {
                    return reply.error(Errno::EIO);
                }
                {
                    let t = self.core.t();
                    if let Some(n) = t.get(id) {
                        let behind = n.behind() || n.kernel_ver().is_some() || switching(id);
                        if let Some(l) = later.filter(|_| behind && PARKS) {
                            *l = Some(reply);
                            return;
                        }
                        if !behind {
                            n.cached.fetch_add(1, Relaxed);
                            round = Some(n.round);
                        }
                    }
                    t.add_open(id);
                }
                let io = match round {
                    Some(_) => self.choose_io(id, &Src::Empty, &|fd| reply.open_backing(fd)),
                    // the page cache still holds a blob for readers of it: read around it until it moves
                    None => {
                        self.core.kick(vec![Effect::Reshow(id)]);
                        self.direct_io(id)
                    }
                };
                return self.reply_new(
                    reply,
                    Handle {
                        node: id,
                        io,
                        src: Src::Empty,
                        round,
                        at: Instant::now(),
                    },
                );
            };
            let (ver, early) = match domain {
                GDomain::GitRo if !settled && ver.size > EAGER_GIT_MAX => {
                    // a cached one is served from its blob below, by the kernel where it can
                    match cached(Some(ver)) {
                        true => (ver, None),
                        false => match self.git_held(id, ver, &path) {
                            Ok((v, _)) => (v, None),
                            Err(e) if e == Errno::ESTALE => {
                                return self.walk_again(id, flags, who, reply, later);
                            }
                            Err(e) => return reply.error(e),
                        },
                    }
                }
                GDomain::GitRo if !settled => {
                    // git reads a run of small files in one directory, such as refs, so they come in one batch
                    self.core
                        .prefetch
                        .open_batch(parent, id, Instant::now() + WAIT);
                    match self.git_held(id, ver, &path) {
                        Ok(r) => r,
                        Err(e) if e == Errno::ESTALE => {
                            return self.walk_again(id, flags, who, reply, later);
                        }
                        Err(e) => return reply.error(e),
                    }
                }
                _ => (ver, None),
            };
            // held whole before the kernel hears of it, so a replacement on the host cannot leave a reader half of each
            let first = domain == GDomain::Synced && !settled && !cached(Some(ver));
            let (ver, path) = if first {
                if !seen && ver.size <= INLINE_MAX as u64 {
                    self.core
                        .prefetch
                        .open_batch(parent, id, Instant::now() + WAIT);
                }
                let most = if seen {
                    u64::from(IO_MAX)
                } else {
                    INLINE_MAX as u64
                };
                match self.core.fetch_for_open(id, ver, &path, most) {
                    Ok(r) => r,
                    Err(e) if e == Errno::ESTALE => {
                        return self.walk_again(id, flags, who, reply, later);
                    }
                    Err(e) => return reply.error(e),
                }
            } else {
                (ver, path)
            };
            if let Err(e) = self.git_guard(&path, ver) {
                if settled {
                    self.uncache(id, round);
                    self.core.drop_open(id);
                }
                return reply.error(e);
            }
            let view = match domain {
                GDomain::GitRo => self.git_view(ver, &path),
                _ => None,
            };
            let view = view.or(early);
            let page = view.as_ref().map_or(ver.hash, |b| *b.hash());
            let pin = match view {
                Some(_) => None,
                None => self.core.cache.open_hit(&ver.hash),
            };
            let cached = match pin {
                Some(_) => None,
                None => view.or_else(|| self.core.cache.get(&ver.hash).filter(|b| b.is_complete())),
            };
            let hit = pin.is_some() || cached.is_some();
            if !hit {
                self.core.cache.note(&ver.hash, &path, ver.size);
            }
            let cold = (first || !hit) && ver.size > 0;
            let c = if cold {
                &self.core.ctr.misses
            } else {
                &self.core.ctr.hits
            };
            c.fetch_add(1, Relaxed);
            if !cold && pin.is_none() {
                self.core.cache.note_open(&ver.hash);
            }
            // a direct handle can still move to a replacement before its first byte, a page cache cannot
            direct = gone || !hit && ver.size > 0 && seen && ver.size <= u64::from(IO_MAX);
            if direct {
                self.uncache(id, round.take());
            }
            if !settled {
                keep = false;
                let (mut fresh, mut behind) = (false, false);
                let mut t = self.core.tw();
                let replaces = t.replaces() && t.by_injector(domain);
                if let Some(n) = t.get_mut(id) {
                    let early = n.behind()
                        || switching(id)
                        || n.staging.is_some()
                        || n.meta.version().is_some_and(|v| v != ver);
                    // replaced since, so the kernel is never told of this one's length
                    if PARKS && early && domain == GDomain::Synced && !n.attached() && !gone {
                        drop(t);
                        return self.walk_again(id, flags, who, reply, None);
                    }
                    if let Some(l) = later.filter(|_| early && domain == GDomain::Synced && PARKS) {
                        drop(t);
                        *l = Some(reply);
                        return;
                    }
                    n.read_ver = Some(ver);
                    match (n.page, n.shown) {
                        (Some(_), Some(k)) if direct => behind = k != ver,
                        _ if direct => {}
                        // the page cache serves open readers another version, so this handle reads its own
                        (Some(_), Some(k)) if k != ver || switching(id) || n.size_pending => {
                            (direct, behind) = (true, k != ver);
                        }
                        (Some(_), Some(_)) => keep = n.page.replace(page) == Some(page),
                        _ if n.cached.load(Relaxed) > 0 => direct = true,
                        // nothing the kernel holds is known to be a blob's: start it on this version
                        _ => {
                            n.page = Some(page);
                            n.shown = Some(ver);
                            fresh = true;
                        }
                    }
                    if !direct {
                        n.cached.fetch_add(1, Relaxed);
                        round = Some(n.round);
                    }
                }
                t.add_open(id);
                drop(t);
                // a file on proj's own macos volume never changes, and to have it looked at again could lock the kernel up
                if fresh
                    && !replaces
                    && let Some(k) = self.core.inval.get()
                {
                    k.attrs(id);
                }
                if behind {
                    self.core.kick(vec![Effect::Reshow(id)]);
                }
            }
            // a warm open has nothing to prefetch, so it must not wake the prefetch thread
            if cold {
                self.core.prefetch.hint(Hint::Open {
                    dir: parent,
                    node: id,
                    cold,
                });
            }
            let blob = OnceLock::new();
            if let Some(b) = cached {
                let _ = blob.set(b);
            }
            Src::Blob {
                path,
                ver,
                blob,
                _pin: pin,
                swap: Mutex::new(None),
            }
        };
        let io = if direct {
            self.direct_io(id)
        } else {
            match self.choose_io(id, &src, &|fd| reply.open_backing(fd)) {
                Io::Cached if !keep => Io::Fresh,
                io => io,
            }
        };
        self.reply_new(
            reply,
            Handle {
                node: id,
                io,
                src,
                round,
                at: Instant::now(),
            },
        );
    }

    // only staged handles act on flush, so the rest skip the close round trip
    fn noflush(&self, src: &Src) -> FopenFlags {
        if self.noflush && !matches!(src, Src::Staged { .. }) {
            FopenFlags::FOPEN_NOFLUSH
        } else {
            FopenFlags::empty()
        }
    }

    fn reply_new(&self, reply: ReplyOpen, h: Handle) {
        let h = Arc::new(h);
        let fh = self.next.fetch_add(1, Relaxed);
        lock(&self.handles).insert(fh, h.clone());
        self.reply_open(reply, fh, &h);
    }

    fn reply_open(&self, reply: ReplyOpen, fh: u64, h: &Handle) {
        let nf = self.noflush(&h.src);
        match &h.io {
            io @ (Io::Pass(b) | Io::Beside(b)) => {
                reply.opened_passthrough(FileHandle(fh), fopen(io) | nf, b)
            }
            io => reply.opened(FileHandle(fh), fopen(io) | nf),
        }
    }

    fn attr_reply(&self, id: NodeId, ttl: &Duration, a: &FileAttr, reply: ReplyAttr) {
        let reply = match self.core.inval.get() {
            Some(k) => k.hold(id, reply),
            None => Some(reply),
        };
        if let Some(r) = reply {
            r.attr(ttl, a);
        }
    }

    // what the injector asks for is what it sees: it may lend a file the right to be written
    fn reply_attrs(&self, id: NodeId, fh: Option<FileHandle>, lent: Option<u32>, reply: ReplyAttr) {
        match self.core.live_attr(id) {
            Ok((mut a, ttl, _)) => {
                if let Some(m) = lent {
                    a.perm = (m & 0o7777) as u16;
                }
                self.attr_reply(id, &ttl, &a, reply)
            }
            Err(e) => match self.open_local_stat(id, fh) {
                Some((a, ttl)) => reply.attr(&ttl, &a),
                None => reply.error(e),
            },
        }
    }

    // a reader does not keep the copy of a file being written: that ends with the last writer
    fn join_copy(&self, id: NodeId) -> Option<Src> {
        let sit = || {
            let mut t = self.core.tw();
            let fd = self.core.writer.staging_fd(t.get(id)?.staging?)?;
            let seat = t.sit(id);
            t.add_open(id);
            Some(Src::Joined { fd, seat })
        };
        sit().or_else(|| {
            // it is ending, and has once this turn comes
            let _turn = self.core.stage_turn(id);
            sit().or_else(|| {
                let mut fx = Vec::new();
                self.core.tw().end_copy(id, &mut fx);
                self.core.kick(fx);
                None
            })
        })
    }

    // one page cache serves the writer and everyone else, whatever they opened
    #[cfg(unix)]
    fn being_saved(&self, h: &Handle) -> Option<Arc<OwnedFd>> {
        let theirs = matches!(h.src, Src::Blob { .. } | Src::Joined { .. } | Src::Empty);
        let shared = theirs && matches!(h.io, Io::Cached | Io::Fresh);
        shared.then(|| self.node_staging_fd(h.node))?
    }

    fn node_staging_fd(&self, id: NodeId) -> Option<Arc<OwnedFd>> {
        let s = self.core.t().get(id)?.staging?;
        self.core.writer.staging_fd(s)
    }

    // the host replaced a version before it could be fetched; its change is already on the way, so wait for the tree
    fn newer_meta(&self, id: NodeId, old: Option<Version>) -> Option<Meta> {
        let until = Instant::now() + STALE_STEP * STALE_TRIES;
        loop {
            let seen = TREE_BELL.epoch();
            match self.core.t().get(id) {
                Some(n) if n.held.is_some() || !n.attached() => return None,
                Some(n) if n.meta.version() != old => return Some(n.meta.clone()),
                Some(_) => {}
                None => return None,
            }
            if Instant::now() >= until {
                return None;
            }
            tree_wait(seen, until);
        }
    }

    // another version under a size the kernel already has, or after bytes of this one, would tear the read, so it fails
    #[allow(clippy::too_many_arguments)]
    fn read_newer(
        &self,
        id: NodeId,
        old: Version,
        at: &RelPath,
        offset: u64,
        want: usize,
        err: i32,
        reply: ReplyData,
        swap: Option<&Swap>,
    ) {
        let first = old;
        let (mut old, mut at, mut err) = (old, at.clone(), err);
        let start = Instant::now();
        // a host still rewriting the file can replace each version before it is fetched, so follow it
        loop {
            let Some((cur, path)) = self.newer_place(id, old, &at) else {
                return reply.error(en(err));
            };
            if cur != Some(first) && swap.is_none() {
                return reply.error(Errno::ESTALE);
            }
            let Some(v) = cur else {
                return reply.data(&[]);
            };
            if let Err(e) = self.git_guard(&path, v) {
                return reply.error(e);
            }
            let len = v.size.saturating_sub(offset).min(want as u64) as usize;
            if len == 0 {
                return reply.data(&[]);
            }
            let deadline = start + WAIT + Duration::from_millis(v.size >> 12);
            match self
                .core
                .cache
                .fetch_at(&v.hash, &path, v.size, offset, len as u32, deadline)
            {
                Ok(b) => {
                    if let Some(s) = swap.filter(|_| v != first) {
                        *lock(s) = Some(Box::new((v, path)));
                    }
                    return serve_blob(&b, offset, len, reply);
                }
                Err(e @ (crate::sys::errno::ESTALE | libc::EIO)) if Instant::now() < deadline => {
                    (old, at, err) = (v, path, e);
                }
                Err(e) => return reply.error(en(e)),
            }
        }
    }

    // the change that made the host refuse a fetch is on its way: wait for a new version or a new path
    fn newer_place(
        &self,
        id: NodeId,
        old: Version,
        at: &RelPath,
    ) -> Option<(Option<Version>, RelPath)> {
        let deadline = Instant::now() + WAIT;
        let until = Instant::now() + STALE_STEP * STALE_TRIES;
        loop {
            let seen = TREE_BELL.epoch();
            let (node, path, moved, held) = {
                let t = self.core.t();
                let n = t.get(id)?;
                if n.meta.kind != Kind::File {
                    return None;
                }
                match t.rel_path(id) {
                    // replaced by another file: what is at the path now is all there is to read
                    None => {
                        let rid = t.resolve(at)?;
                        let r = t.get(rid).filter(|r| r.meta.kind == Kind::File)?;
                        (rid, at.clone(), false, r.meta.version())
                    }
                    Some(p) => {
                        let moved = p != *at;
                        (id, p, moved, n.latest().0.version())
                    }
                }
            };
            let cur = match held {
                Some(v) => Some(v),
                None => self.core.version_or_new(node, deadline).ok()?,
            };
            if moved || cur != Some(old) {
                return Some((cur, path));
            }
            if Instant::now() >= until {
                return None;
            }
            tree_wait(seen, until);
        }
    }

    // page cache and i_size belong to the inode, so a cached handle must serve the version they describe
    fn moved_on(&self, h: &Handle) -> Option<(Option<Version>, RelPath)> {
        let opened = match (&h.io, &h.src) {
            (Io::Cached | Io::Fresh, Src::Blob { ver, .. }) => Some(Some(*ver)),
            (Io::Cached | Io::Fresh, Src::Empty) => Some(None),
            // whatever the file is now, once nobody writes the copy it was opened with
            (_, Src::Joined { seat, .. }) if seat.left() => None,
            _ => return None,
        };
        let t = self.core.t();
        let n = t.get(h.node)?;
        let shown = n.kernel_ver();
        if n.meta.kind != Kind::File || Some(shown) == opened {
            return None;
        }
        // git replaces its files whole and reads what it opened, so a .git handle that has its bytes keeps them
        let whole = match &h.src {
            Src::Blob { blob, .. } => blob.get().is_some(),
            src => matches!(src, Src::Joined { .. }),
        };
        if n.domain == GDomain::GitRo && whole {
            return None;
        }
        Some((shown, t.rel_path(h.node)?))
    }

    // what a file that is open there holds and where. another version can have the name by now, and whoever has this one
    // open reads on in it
    fn shared(&self, id: NodeId) -> Option<(Option<Version>, RelPath)> {
        let t = self.core.t();
        let n = t.get(id).filter(|n| n.meta.kind == Kind::File)?;
        let here = |v: Version| self.core.cache.has_verified(&v.hash);
        let own = || n.kernel_ver().is_some_and(here).then(RelPath::root);
        Some((n.kernel_ver(), t.rel_path(id).or_else(own)?))
    }

    // fskit has one handle for everyone who has a file open, and the injector's takes the place of theirs
    fn read_shared(&self, id: NodeId, offset: u64, want: usize, reply: ReplyData) {
        if let Some(fd) = self.node_staging_fd(id) {
            return read_into(
                want,
                |dst| pread_full(fd.as_fd(), dst, offset).map_err(|e| eio(&e)),
                reply,
            );
        }
        let Some((shown, path)) = self.shared(id) else {
            return reply.error(Errno::ESTALE);
        };
        let ver = match shown {
            Some(v) => Some(v),
            None => match self.core.version_or_new(id, Instant::now() + WAIT) {
                Ok(v) => v,
                Err(e) => return reply.error(e),
            },
        };
        match ver {
            Some(v) => self.read_version(id, v, &path, offset, want, reply, None),
            None => reply.data(&[]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn read_version(
        &self,
        node: NodeId,
        v: Version,
        path: &RelPath,
        offset: u64,
        want: usize,
        reply: ReplyData,
        swap: Option<&Swap>,
    ) {
        if let Err(e) = self.git_guard(path, v) {
            return reply.error(e);
        }
        if offset >= v.size {
            return reply.data(&[]);
        }
        let len = (v.size - offset).min(want as u64) as usize;
        let res = match self.core.cache.get(&v.hash).filter(|b| b.is_complete()) {
            Some(b) => Ok(b),
            None => {
                let deadline = Instant::now() + WAIT + Duration::from_millis(v.size >> 12);
                let c = &self.core.ctr.inflight;
                c.fetch_add(1, Relaxed);
                let r = self
                    .core
                    .cache
                    .fetch_at(&v.hash, path, v.size, offset, len as u32, deadline);
                c.fetch_sub(1, Relaxed);
                r
            }
        };
        match res {
            Ok(b) => serve_blob(&b, offset, len, reply),
            Err(e @ (crate::sys::errno::ESTALE | libc::EIO)) => {
                self.read_newer(node, v, path, offset, want, e, reply, swap)
            }
            Err(e) => reply.error(en(e)),
        }
    }

    // the host version a write starts from; a file the host has not hashed is resolved first
    fn base_of(&self, id: NodeId, meta: &Meta) -> Result<Option<Version>, Errno> {
        match meta.version() {
            Some(v) => Ok(Some(v)),
            None => self.core.version_or_new(id, Instant::now() + WAIT),
        }
    }

    // strict: the caller can wait for the kernel to be told of a newer version and open that
    fn open_staged(
        &self,
        id: NodeId,
        o: OpenW<'_>,
        strict: bool,
    ) -> Result<(u32, Arc<OwnedFd>), Errno> {
        let _turn = self.core.stage_turn(id);
        // a last close may have committed and dropped the copy since the caller looked: join or start from what is there now
        let seen = {
            let t = self.core.t();
            t.get(id)
                .map(|n| (n.meta.version(), n.meta.perm, n.staging, n.over))
        };
        let o = match seen {
            Some((held, perm, staging, over)) => {
                // the base of a write is a version the host has confirmed, so an unhashed file is resolved first
                let base = match held {
                    Some(v) => Some(v),
                    None => match self.core.version_or_new(id, Instant::now() + WAIT) {
                        Ok(v) => v,
                        // a copy already staged is joined, and needs no base
                        Err(_) if staging.is_some() => None,
                        Err(e) => return Err(e),
                    },
                };
                OpenW {
                    base,
                    perm,
                    staging,
                    over,
                    ..o
                }
            }
            None => o,
        };
        let (path, trunc, staging, old) = (o.path, o.trunc, o.staging, o.base);
        let mut from = old;
        let (sid, fd) = match self.core.writer.open_for_write(o) {
            Err(crate::sys::errno::ESTALE) if staging.is_none() => {
                let m = self.newer_meta(id, old).ok_or(Errno::ESTALE)?;
                let base = match m.version() {
                    Some(v) => Some(v),
                    None => self.core.version_or_new(id, Instant::now() + WAIT)?,
                };
                from = base;
                self.core
                    .writer
                    .open_for_write(OpenW {
                        path,
                        base,
                        perm: m.perm,
                        trunc,
                        staging,
                        over: None,
                    })
                    .map_err(en)?
            }
            r => r.map_err(en)?,
        };
        self.core.writer.bind(sid, id);
        let mut t = self.core.tw();
        if staging != Some(sid)
            && let Some(n) = t.get(id)
            && self.outrun(id, n, from, trunc, strict)
        {
            drop(t);
            self.core.writer.take_back(sid);
            return Err(Errno::ESTALE);
        }
        if let Some(n) = t.get_mut(id) {
            n.staging = Some(sid);
        }
        t.add_open(id);
        Ok((sid, fd))
    }

    // while a copy was fetched to write in, the host changed the file: the kernel would write at the old one's end
    fn outrun(
        &self,
        id: NodeId,
        n: &GNode,
        from: Option<Version>,
        trunc: bool,
        strict: bool,
    ) -> bool {
        if n.unacked.is_some() || cfg!(windows) {
            return false;
        }
        if !n.attached() || n.held.is_some() {
            return true;
        }
        if trunc {
            return false;
        }
        let other = n.meta.version() != from;
        // the host refuses what no longer fits when this is saved, but the kernel has to write at the end of this copy
        let end = || n.size_pending || from.is_some_and(|v| v.size != n.kernel_size());
        if cfg!(target_os = "macos") {
            return other && end();
        }
        if n.domain != GDomain::Synced {
            return other;
        }
        if strict {
            return other || n.behind() || self.core.inval.get().is_some_and(|k| k.switching(id));
        }
        end()
    }

    fn local_flags(flags: i32) -> OFlags {
        let mut of = match OpenFlags(flags).acc_mode() {
            OpenAccMode::O_RDONLY => OFlags::RDONLY,
            OpenAccMode::O_WRONLY => OFlags::WRONLY,
            OpenAccMode::O_RDWR => OFlags::RDWR,
        };
        // no O_APPEND: pwrite on an O_APPEND fd ignores its offset and the kernel picks append offsets itself
        if flags & libc::O_TRUNC != 0 {
            of |= OFlags::TRUNC;
        }
        of
    }

    // validates a new entry and decides which domain it belongs to
    fn prep_new(
        &self,
        parent: NodeId,
        name: &Name,
        dir: bool,
    ) -> Result<(GDomain, RelPath), Errno> {
        self.core.load_local(parent);
        self.await_unlinked(parent, name.as_str())?;
        if let Some(p) = self.child_path(parent, name.as_str()) {
            self.core.settle_doubts(self.core.writer.doubts(&p))?;
        }
        let t = self.core.t();
        let p = t.get(parent).ok_or(Errno::ENOENT)?;
        if !p.is_dir() {
            return Err(Errno::ENOTDIR);
        }
        // or the host has deleted it, and that is just being shown
        if !p.attached() || p.vis == Vis::PendingDelete {
            return Err(Errno::ENOENT);
        }
        if t.lookup(parent, name.as_str()).is_some() || t.child(parent, name.as_str()).is_some() {
            return Err(Errno::EEXIST);
        }
        let path = t
            .rel_path(parent)
            .ok_or(Errno::ENOENT)?
            .join(name)
            .map_err(|_| Errno::ENAMETOOLONG)?;
        let dom = self.core.classify_new(p.domain, &path, dir)?;
        if dom == GDomain::Synced && self.core.fold_clash(&t, parent, name, None) {
            return Err(Errno::EEXIST);
        }
        Ok((dom, path))
    }

    fn insert_new(
        &self,
        parent: NodeId,
        name: &Name,
        meta: Meta,
        dom: GDomain,
    ) -> Result<NodeId, Errno> {
        self.insert_as(parent, name, meta, dom, None)
    }

    // one the host has yet to answer for is marked as it appears, or what a new link tells of the name
    // before would take it away
    fn insert_as(
        &self,
        parent: NodeId,
        name: &Name,
        meta: Meta,
        dom: GDomain,
        unacked: Option<u64>,
    ) -> Result<NodeId, Errno> {
        let dir = meta.kind == Kind::Dir;
        let mut t = self.core.tw();
        let id = if dir {
            t.insert_dir(parent, name.clone(), meta, dom)
        } else {
            t.insert(parent, name.clone(), meta, dom, Vis::Live)
        };
        if id == DETACHED {
            return Err(Errno::ENOENT);
        }
        if dir && dom == GDomain::Local {
            t.set_local_loaded(id);
        }
        if let Some(n) = t.get_mut(id) {
            n.unacked = unacked;
        }
        t.add_lookup(id);
        Ok(id)
    }

    // the mk is queued ahead of anything made inside it, so the reply needs no wait; a refusal rolls back in `Core::mk_refused`
    fn insert_pending(
        &self,
        parent: NodeId,
        name: &Name,
        meta: Meta,
        path: &RelPath,
        what: Mk,
    ) -> Result<NodeId, Errno> {
        let id = self.insert_as(parent, name, meta, GDomain::Synced, Some(0))?;
        let born = self.core.t().get(id).ok_or(Errno::ENOENT)?.r#gen;
        match self.core.writer.mk_async(path, what, (id, born)) {
            Ok(ticket) => {
                if let Some(n) = self.core.tw().get_mut(id).filter(|n| n.unacked == Some(0)) {
                    n.unacked = Some(ticket);
                }
                Ok(id)
            }
            Err(e) => {
                let mut t = self.core.tw();
                t.remove(id);
                t.forget(id, 1);
                Err(en(e))
            }
        }
    }

    fn make_dir(&self, parent: NodeId, name: &Name, perm: u16) -> Result<NodeId, Errno> {
        self.core.ready_rules();
        let (dom, path) = self.prep_new(parent, name, true)?;
        let meta = match dom {
            GDomain::Local => {
                let (dir, nm) = path.split_last().ok_or(Errno::EINVAL)?;
                let d = self.core.overlay_dir(dir, true).map_err(|e| eio(&e))?;
                fsops::mkdir(d.as_fd(), nm, u32::from(perm)).map_err(en)?;
                let k = sys::stat_key_at(d.as_fd(), nm).map_err(|e| eio(&e))?;
                meta_from_key(&k, None).ok_or(Errno::EIO)?
            }
            GDomain::Synced => {
                let now = now_ns();
                let meta = Meta {
                    kind: Kind::Dir,
                    perm,
                    size: 0,
                    mtime_ns: now,
                    ctime_ns: now,
                    hash: None,
                    link: None,
                    git_ro: false,
                };
                return self.insert_pending(parent, name, meta, &path, Mk::Dir { perm });
            }
            GDomain::GitRo => return Err(Errno::EROFS),
        };
        self.insert_new(parent, name, meta, dom)
    }

    fn make_link(&self, parent: NodeId, name: &Name, target: &str) -> Result<NodeId, Errno> {
        self.core.ready_rules();
        let target = LinkTarget::new(target).map_err(|e| {
            if e == PathError::TooLong {
                Errno::ENAMETOOLONG
            } else {
                Errno::EINVAL
            }
        })?;
        let (dom, path) = self.prep_new(parent, name, false)?;
        let meta = match dom {
            GDomain::Synced => {
                if !target.stays_within(&path) {
                    return Err(Errno::EPERM);
                }
                let now = now_ns();
                let meta = Meta {
                    kind: Kind::Symlink,
                    perm: 0o777,
                    size: target.as_str().len() as u64,
                    mtime_ns: now,
                    ctime_ns: now,
                    hash: None,
                    link: Some(target.clone()),
                    git_ro: false,
                };
                return self.insert_pending(parent, name, meta, &path, Mk::Symlink { target });
            }
            GDomain::Local => {
                let (dir, nm) = path.split_last().ok_or(Errno::EINVAL)?;
                let d = self.core.overlay_dir(dir, true).map_err(|e| eio(&e))?;
                crate::sys::fs::symlinkat(target.as_str(), &d, nm).map_err(erx)?;
                let k = sys::stat_key_at(d.as_fd(), nm).map_err(|e| eio(&e))?;
                meta_from_key(&k, Some(target)).ok_or(Errno::EIO)?
            }
            GDomain::GitRo => return Err(Errno::EROFS),
        };
        self.insert_new(parent, name, meta, dom)
    }

    fn entry_reply(&self, id: NodeId, reply: ReplyEntry) {
        let t = self.core.t();
        match t.get(id) {
            Some(n) => reply.entry(
                &ttl_of(n),
                &self.core.entry_attr(&t, id, n),
                Generation(n.r#gen),
            ),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn new_file(&self, parent: NodeId, name: &Name, perm: u16) -> Result<(NodeId, Src), Errno> {
        let (dom, path) = self.prep_new(parent, name, false)?;
        match dom {
            GDomain::Local => {
                let (dir, _) = path.split_last().ok_or(Errno::EINVAL)?;
                let d = self.core.overlay_dir(dir, true).map_err(|e| eio(&e))?;
                let flags = OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::RDWR
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                let fd = crate::sys::fs::openat(
                    &d,
                    name.as_str(),
                    flags,
                    Mode::from_bits_truncate(u32::from(perm) as _),
                )
                .map_err(erx)?;
                if let Err(e) = fsops::fix_mode(fd.as_fd(), u32::from(perm)) {
                    let _ = crate::sys::fs::unlinkat(&d, name.as_str(), AtFlags::empty());
                    return Err(en(e));
                }
                let k = sys::stat_key(fd.as_fd()).map_err(|e| eio(&e))?;
                let meta = meta_from_key(&k, None).ok_or(Errno::EIO)?;
                let id = self.insert_new(parent, name, meta, GDomain::Local)?;
                self.core.t().add_open(id);
                // classified under the rules before a change whose promotion walk may have missed it
                self.core.promote_new(id);
                Ok((id, Src::Local { fd }))
            }
            GDomain::Synced => {
                let now = now_ns();
                let meta = Meta {
                    kind: Kind::File,
                    perm,
                    size: 0,
                    mtime_ns: now,
                    ctime_ns: now,
                    hash: None,
                    link: None,
                    git_ro: false,
                };
                let id = self.insert_as(parent, name, meta, GDomain::Synced, Some(0))?;
                match self.open_staged(
                    id,
                    OpenW {
                        path: &path,
                        base: None,
                        perm,
                        trunc: true,
                        staging: None,
                        over: None,
                    },
                    false,
                ) {
                    Ok((sid, fd)) => Ok((id, Src::Staged { id: sid, fd })),
                    Err(e) => {
                        self.core.tw().remove(id);
                        Err(e)
                    }
                }
            }
            GDomain::GitRo => Err(Errno::EROFS),
        }
    }

    // an empty file made and closed in one step
    fn make_node(&self, parent: NodeId, name: &Name, perm: u16) -> Result<NodeId, Errno> {
        let (id, src) = self.new_file(parent, name, perm)?;
        let r = match src {
            Src::Staged { id: sid, .. } => {
                let _turn = self.core.stage_turn(id);
                self.close_staged(id, sid)
            }
            _ => Ok(()),
        };
        self.core.drop_open(id);
        r.map(|()| id)
    }

    fn let_go_staged(&self, node: NodeId, sid: u32) {
        let _turn = self.core.stage_turn(node);
        if self.close_staged(node, sid).is_err() {
            let mut fx = Vec::new();
            self.core.tw().save_failed(node, &mut fx);
            self.core.kick(fx);
        }
    }

    // the last step of a close, with the node's turn held; a new file's commit is left to the settler
    fn close_staged(&self, node: NodeId, sid: u32) -> Result<(), Errno> {
        self.core.place(node, sid);
        let r = match self.core.writer.release_async(sid, node) {
            Some(r) => self.core.finish(node, r),
            None => Ok(()),
        };
        self.core.drop_staging(node, sid);
        r
    }

    fn insert_local(
        &self,
        parent: NodeId,
        name: &Name,
        meta: Meta,
        special: Special,
    ) -> Result<NodeId, Errno> {
        let mut t = self.core.tw();
        let id = t.insert(parent, name.clone(), meta, GDomain::Local, Vis::Live);
        let n = t.get_mut(id).ok_or(Errno::ENOENT)?;
        n.special = special;
        t.add_lookup(id);
        Ok(id)
    }

    // fifos and sockets live only in the overlay: the host cannot hold them
    fn new_special(
        &self,
        parent: NodeId,
        name: &Name,
        kind: Special,
        perm: u16,
    ) -> Result<NodeId, Errno> {
        let (dom, path) = self.prep_new(parent, name, false)?;
        if dom != GDomain::Local {
            return Err(Errno::EPERM);
        }
        let (dir, _) = path.split_last().ok_or(Errno::EINVAL)?;
        let d = self.core.overlay_dir(dir, true).map_err(|e| eio(&e))?;
        fsops::mknod(d.as_fd(), name.as_str(), kind, u32::from(perm)).map_err(en)?;
        let k = sys::stat_key_at(d.as_fd(), name.as_str()).map_err(|e| eio(&e))?;
        self.insert_local(parent, name, special_meta(&k), kind)
    }

    // a .git directory's worktree is its parent; one elsewhere (submodules) names it with core.worktree
    fn git_worktree(&self, gitdir: &str) -> Option<NodeId> {
        let base = match gitdir.rsplit_once('/') {
            Some((up, ".git")) => return self.core.t().resolve(&RelPath::new(up).ok()?),
            None if gitdir == ".git" => return Some(ROOT),
            _ => gitdir,
        };
        let cfg = RelPath::new(&format!("{base}/config")).ok()?;
        let cfg_node = self.core.t().resolve(&cfg)?;
        let text = match self.node_staging_fd(cfg_node) {
            // what is being saved here the host cannot serve yet
            Some(fd) => {
                let size = sys::stat_key(fd.as_fd()).ok()?.size.min(1 << 20);
                let mut b = vec![0; size as usize];
                let n = pread_full(fd.as_fd(), &mut b, 0).ok()?;
                b.truncate(n);
                b
            }
            None => {
                let ver = self.core.version_of(cfg_node, Instant::now() + WAIT).ok()?;
                let deadline = Instant::now() + WAIT;
                let b = self
                    .core
                    .cache
                    .fetch_whole(&ver.hash, &cfg, ver.size, deadline)
                    .ok()?;
                b.read_all(1 << 20).ok()?
            }
        };
        let rel = gitindex::core_worktree(&text)?;
        if rel.starts_with('/') {
            return None;
        }
        let mut parts: Vec<&str> = base.split('/').collect();
        for c in rel.split('/') {
            match c {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                c => parts.push(c),
            }
        }
        if parts.is_empty() {
            return Some(ROOT);
        }
        self.core.t().resolve(&RelPath::new(&parts.join("/")).ok()?)
    }

    // the kernel retries an ESTALE open once, so the small .git file a lookup returns is already held here
    fn git_prime(&self, parent: NodeId, name: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let (id, old, path) = {
                let t = self.core.t();
                let Some(id) = t
                    .lookup_as(parent, name, false)
                    .map(|(id, _)| id)
                    .or_else(|| t.pending_create(parent, name))
                else {
                    return;
                };
                let Some(n) = t.get(id) else { return };
                // a file being saved here is read from its copy, and its blob is cached before that goes
                let small = n.domain == GDomain::GitRo
                    && n.staging.is_none()
                    && n.meta.kind == Kind::File
                    && n.special == Special::None
                    && n.vis != Vis::PendingDelete
                    && (1..=EAGER_GIT_MAX).contains(&n.meta.size);
                if !small {
                    return;
                }
                let held = n
                    .meta
                    .version()
                    .is_some_and(|v| self.core.cache.has_verified(&v.hash));
                if held {
                    return;
                }
                let Some(path) = t.rel_path(id) else { return };
                (id, n.meta.version(), path)
            };
            if Instant::now() >= deadline || self.core.cache.remote().current().is_none() {
                return;
            }
            self.core.prefetch.open_batch(parent, id, deadline);
            let got = match old {
                Some(v) => Ok(v),
                None => self.core.version_of(id, deadline).map_err(Errno::code),
            }
            .and_then(|v| {
                self.core
                    .cache
                    .fetch_whole(&v.hash, &path, v.size, deadline)
                    .map(|_| ())
            });
            match got {
                Ok(()) => {}
                Err(libc::ENOENT | crate::sys::errno::ESTALE) => {
                    if !self.await_replaced(id, old, &path, deadline) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }

    // false if the node still names this version at this path by the deadline
    fn await_replaced(
        &self,
        id: NodeId,
        old: Option<Version>,
        at: &RelPath,
        deadline: Instant,
    ) -> bool {
        loop {
            let seen = TREE_BELL.epoch();
            {
                let t = self.core.t();
                match t.get(id) {
                    Some(n)
                        if n.vis != Vis::PendingDelete
                            && n.meta.version() == old
                            && t.rel_path(id).as_ref() == Some(at) => {}
                    _ => return true,
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            tree_wait(seen, deadline);
        }
    }

    // fetched at open, a large one's first block, so a file the host deleted meanwhile (a pruned loose ref, a repacked
    // pack) fails the open, as natively; the host keeps a pack it has served from open for the reads that follow
    fn git_held(
        &self,
        id: NodeId,
        ver: Version,
        path: &RelPath,
    ) -> Result<(Version, Option<BlobRef>), Errno> {
        if let Some(b) = self.core.cache.get(&ver.hash).filter(BlobRef::is_complete) {
            return Ok((ver, Some(b)));
        }
        let mut ver = ver;
        for _ in 0..EAGER_TRIES {
            let deadline = Instant::now() + WAIT;
            let cache = &self.core.cache;
            let got = if ver.size <= EAGER_GIT_MAX {
                cache.fetch_whole(&ver.hash, path, ver.size, deadline)
            } else {
                cache.fetch_at(&ver.hash, path, ver.size, 0, GIT_HEAD, deadline)
            };
            match got {
                Ok(b) => return Ok((ver, Some(b).filter(BlobRef::is_complete))),
                Err(libc::ENOENT | crate::sys::errno::ESTALE) => {}
                Err(_) => return Ok((ver, None)),
            }
            let mut next = None;
            let until = Instant::now() + STALE_STEP * STALE_TRIES;
            loop {
                let seen = TREE_BELL.epoch();
                let held = match self.core.t().get(id) {
                    Some(n) if n.attached() && n.vis != Vis::PendingDelete => n.meta.version(),
                    // replaced by a newer inode: ESTALE makes the kernel walk the path to it
                    Some(n) if !n.attached() => return Err(Errno::ESTALE),
                    _ => return Err(Errno::ENOENT),
                };
                let cur = match held {
                    Some(v) => Some(v),
                    None => match self.core.version_or_new(id, Instant::now() + WAIT) {
                        Ok(v) => v,
                        Err(_) => break,
                    },
                };
                if cur != Some(ver) {
                    next = cur;
                    break;
                }
                if Instant::now() >= until {
                    break;
                }
                tree_wait(seen, until);
            }
            match next {
                Some(v) => ver = v,
                None => break,
            }
        }
        Ok((ver, None))
    }

    // git runs what a host's gitlink, commondir, config or hook names, so each passes the host's .git write guard before serving
    fn git_guard(&self, path: &RelPath, ver: Version) -> Result<(), Errno> {
        let guard = gitguard::guard(path);
        if guard == Guard::Free {
            return Ok(());
        }
        // git status gives up on any error but a missing file when it reads a rebase todo
        let denied = if guard == Guard::Todo {
            Errno::ENOENT
        } else {
            Errno::EIO
        };
        let key = (ver.hash, path.clone());
        if let Some(&ok) = lock(&self.git_verdicts).get(&key) {
            return if ok { Ok(()) } else { Err(denied) };
        }
        let ok = match guard {
            Guard::Free => true,
            Guard::Hooks => false,
            _ if ver.size > gitguard::CONTENT_MAX as u64 => false,
            _ => {
                let text = if ver.size == 0 {
                    Vec::new()
                } else {
                    let b = match self.core.cache.get(&ver.hash).filter(BlobRef::is_complete) {
                        Some(b) => b,
                        None => self
                            .core
                            .cache
                            .fetch_whole(&ver.hash, path, ver.size, Instant::now() + WAIT)
                            .map_err(en)?,
                    };
                    b.read_all(gitguard::CONTENT_MAX as u64).map_err(en)?
                };
                gitguard::content_safe(guard, path, &text)
            }
        };
        {
            let mut v = lock(&self.git_verdicts);
            if v.len() >= VERDICTS_MAX {
                v.clear();
            }
            v.insert(key, ok);
        }
        if ok {
            return Ok(());
        }
        self.core.say(NoticeKind::Refused, path.clone());
        Err(denied)
    }

    // the index as git on the guest should see it; None serves the host's bytes unchanged
    fn git_view(&self, raw: Version, path: &RelPath) -> Option<BlobRef> {
        let (gitdir, name) = path.as_str().rsplit_once('/')?;
        if name != "index" || raw.size > VIEW_MAX {
            return None;
        }
        if let Some(v) = lock(&self.views).get(&raw.hash).copied() {
            if v.hash == raw.hash {
                return None;
            }
            if let Some(b) = self.core.cache.get(&v.hash).filter(BlobRef::is_complete) {
                return Some(b);
            }
        }
        let work = self.git_worktree(gitdir)?;
        let deadline = Instant::now() + WAIT;
        let b = self
            .core
            .cache
            .fetch_whole(&raw.hash, path, raw.size, deadline)
            .ok()?;
        let bytes = b.read_all(VIEW_MAX).ok()?;
        drop(b);
        let (uid, gid) = (self.core.uid, self.core.gid);
        let looked = std::cell::Cell::new(None);
        let mut stale = Vec::new();
        let out = {
            let t = self.core.t();
            let mut last: (Vec<u8>, Option<NodeId>) = (Vec::new(), Some(work));
            gitindex::rewrite_noting(
                &bytes,
                |p| {
                    looked.set(None);
                    let (dir, file) = match p.iter().rposition(|&c| c == b'/') {
                        Some(i) => (&p[..i], &p[i + 1..]),
                        None => (&p[..0], p),
                    };
                    // index entries are sorted, so a run of files shares one directory lookup
                    if dir != last.0.as_slice() {
                        let mut cur = Some(work);
                        if !dir.is_empty() {
                            for c in dir.split(|&c| c == b'/') {
                                cur = cur.and_then(|d| t.child(d, std::str::from_utf8(c).ok()?));
                            }
                        }
                        last = (dir.to_vec(), cur);
                    }
                    let id = t.child(last.1?, std::str::from_utf8(file).ok()?)?;
                    let n = t.get(id)?;
                    if n.domain != GDomain::Synced || n.vis != Vis::Live || n.staging.is_some() {
                        return None;
                    }
                    looked.set(Some(id));
                    let size = match (&n.meta.kind, &n.meta.link) {
                        (Kind::File, _) => n.meta.size,
                        (Kind::Symlink, Some(l)) => l.as_str().len() as u64,
                        _ => return None,
                    };
                    Some(Shown {
                        ino: id,
                        uid,
                        gid,
                        mtime_ns: n.meta.mtime_ns,
                        ctime_ns: n.meta.ctime_ns,
                        size,
                    })
                },
                |_| stale.extend(looked.get()),
            )
        };
        // git hashes untrusted-stat entries in index order, so the prefetcher may batch them
        if !stale.is_empty() {
            self.core.prefetch.hint(Hint::Scan(stale));
        }
        let (view, shown) = match out {
            Some(out) => {
                let h = *blake3::hash(&out).as_bytes();
                self.core.cache.insert_bytes(&h, &out, None).ok()?;
                let v = self.core.cache.get(&h).filter(BlobRef::is_complete)?;
                (Some(v), h)
            }
            None => (None, raw.hash),
        };
        let mut m = lock(&self.views);
        if m.len() >= VIEWS_MAX {
            m.clear();
        }
        m.insert(
            raw.hash,
            Version {
                hash: shown,
                size: raw.size,
            },
        );
        view
    }

    fn child_path(&self, parent: NodeId, name: &str) -> Option<RelPath> {
        let name = Name::new(name).ok()?;
        self.core.t().rel_path(parent)?.join(&name).ok()
    }

    // a name being deleted is not reused until the host answered, so a refusal has somewhere to come back to
    fn await_unlinked(&self, parent: NodeId, name: &str) -> Result<(), Errno> {
        if !self.core.writer.deleting() {
            return Ok(());
        }
        match self.child_path(parent, name) {
            Some(p) => self.core.writer.await_deletes(&p).map_err(en),
            None => Ok(()),
        }
    }

    // with no link, an entry the host cannot have heard of takes a free name on this side alone
    fn rename_unsent(&self, id: NodeId, to: &RelPath) -> Option<Meta> {
        let (kind, made, staging, meta) = {
            let t = self.core.t();
            let n = t.get(id)?;
            (n.meta.kind, n.unacked?, n.staging, n.meta.clone())
        };
        let ticket = match kind {
            Kind::File => self
                .core
                .writer
                .rename_unsent(staging?, to)
                .then_some(made)?,
            Kind::Symlink => self.core.writer.rename_unsent_mk(made, to)?,
            Kind::Dir => return None,
        };
        if let Some(n) = self.core.tw().get_mut(id) {
            n.unacked = Some(ticket);
        }
        Some(meta)
    }

    // a program that deleted a name and renames onto it must not replace what a refusal kept there
    fn await_rename_ends(
        &self,
        parent: NodeId,
        name: &str,
        newparent: NodeId,
        newname: &str,
    ) -> Result<(), Errno> {
        if self.core.t().named(parent, name).is_none() {
            return Ok(());
        }
        let to = self.child_path(newparent, newname);
        let deleted = to
            .as_ref()
            .is_some_and(|p| self.core.writer.delete_pending(p));
        self.await_unlinked(parent, name)?;
        self.await_unlinked(newparent, newname)?;
        let onto_self = parent == newparent && name == newname;
        if let Some(p) = to
            && !onto_self
            && self.core.t().named(newparent, newname).is_some()
            && (self.core.writer.take_refused_name(&p) || deleted)
        {
            return Err(en(REFUSED));
        }
        Ok(())
    }

    // what was deleted from the directory has reached the host, and a refusal among it is reported once
    fn sync_dir(&self, ino: NodeId) -> Result<(), Errno> {
        let path = self.core.t().rel_path(ino);
        let Some(path) = path else {
            return Ok(());
        };
        self.core.writer.await_deletes(&path).map_err(en)?;
        if self.core.writer.take_refused_dir(&path) {
            return Err(Errno::EIO);
        }
        Ok(())
    }

    // the errors an unlink or rmdir can tell without asking anyone
    fn doomed(&self, parent: NodeId, name: &str, dir: bool) -> Result<Doomed, Errno> {
        let (id, domain, meta, mut expect, path, vis, empty, staging, known, over, came) = {
            let t = self.core.t();
            let (id, n) = t.named(parent, name).ok_or(Errno::ENOENT)?;
            let empty = !n.is_dir() || t.holds_any(id) == Some(false);
            (
                id,
                n.domain,
                n.meta.clone(),
                node_expect(n, t.index_id()),
                name_path(&t, id, n, parent, name).ok_or(Errno::ENOENT)?,
                n.vis,
                empty,
                n.staging,
                n.read_ver,
                n.over,
                Came::of(&t, id, n),
            )
        };
        match (dir, meta.kind == Kind::Dir) {
            (true, false) => return Err(Errno::ENOTDIR),
            (false, true) => return Err(Errno::EISDIR),
            _ => {}
        }
        if !empty {
            return Err(Errno::ENOTEMPTY);
        }
        path.split_last().ok_or(Errno::EBUSY)?;
        self.core.git_busy(domain)?;
        let change = self.core.change_domain(domain);
        let queued = change == GDomain::Synced && vis != Vis::PendingDelete;
        if change == GDomain::GitRo || (queued && self.core.writer.read_only()) {
            return Err(Errno::EROFS);
        }
        // a new file still waiting is known by what was queued, not by what its node last showed
        let mut ours = staging.map_or_else(Vec::new, |s| self.core.writer.unanswered_versions(s));
        if !ours.is_empty() {
            expect = Expect::Is(ours.remove(0));
        } else if let Some((over, v)) = over.zip(meta.version()) {
            // the host has what the last save was to go over, or that or one before it which got no answer
            expect = Expect::Is(over.version().unwrap_or(v));
            ours = self.core.writer.saves_there(&path);
        } else if let (Expect::Ver(at), Some(v)) = (expect, known)
            && at.size == v.size
        {
            // the host numbers a file anew once it has hashed it, and it may be what was last read or written here
            ours.push(v);
        }
        Ok(Doomed {
            id,
            domain: change,
            expect,
            ours,
            came,
            path,
            meta,
            queued,
        })
    }

    // a link is moved, replaced and deleted as whatever is there, so a refusal of it that is not in view
    // yet would hand over what someone else has at the name
    fn await_link(&self, parent: NodeId, name: &str) -> Result<(), Errno> {
        let made = || {
            let id = self.core.t().named(parent, name)?.0;
            self.link_made(id)
        };
        self.core.writer.await_settled(made).map_err(en)
    }

    fn link_made(&self, id: NodeId) -> Option<u64> {
        let t = self.core.t();
        let n = t.get(id).filter(|n| n.meta.kind == Kind::Symlink)?;
        n.unacked.filter(|&t| t != 0)
    }

    fn began(&self, t: &GTree, id: NodeId, n: &GNode) -> Began {
        Began {
            came: Came::of(t, id, n),
            expect: self.replaced(t, Some(n)),
        }
    }

    fn do_unlink(&self, parent: NodeId, name: &OsStr, dir: bool) -> Result<(), Errno> {
        self.core.ready_rules();
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        let began = {
            let t = self.core.t();
            let at = t.named(parent, name);
            #[cfg(test)]
            IN_VIEW.set(at.map(|(_, n)| n.meta.clone()));
            at.map(|(id, n)| self.began(&t, id, n))
        };
        #[cfg(test)]
        self.begun.fetch_add(1, Relaxed);
        self.unlink_since(began.as_ref(), parent, name, dir)
    }

    fn unlink_since(
        &self,
        began: Option<&Began>,
        parent: NodeId,
        name: &str,
        dir: bool,
    ) -> Result<(), Errno> {
        if dir {
            let found = self.core.t().named(parent, name).map(|(id, _)| id);
            if let Some(id) = found {
                self.core.load_local(id);
                // what a rename may have left in it on the host makes it a full one
                let path = self.core.t().rel_path(id);
                if let Some(p) = path {
                    self.core.settle_doubts(self.core.writer.doubts_in(&p))?;
                }
            }
        }
        self.await_link(parent, name)?;
        let mut slot = None;
        let (target, _turn) = loop {
            let first = self.doomed(parent, name, dir)?;
            if first.queued && self.unlink_unsent(&first, parent, name)? {
                return Ok(());
            }
            // a full queue is waited out before the node's turn is taken, which the settler may need
            if first.queued && !first.waits() && slot.is_none() {
                slot = Some(self.core.writer.reserve_delete(&first.path).map_err(en)?);
            }
            // a commit of this file still in flight decides which version the host is told to remove
            let turn = self.core.stage_turn(first.id);
            let now = self.doomed(parent, name, dir)?;
            if now.queued && now.came.since(began) && !self.saved_there(&now.path, &now.meta) {
                return Err(en(REFUSED));
            }
            if now.id == first.id && (!now.queued || now.waits() || slot.is_some()) {
                break (now, turn);
            }
        };
        if target.waits() {
            let made = self.link_made(target.id);
            let (at, shown) = (&target.path, Some(&target.meta));
            let writer = &self.core.writer;
            let out = writer.remove_made(at, target.expect, shown, made.as_slice());
            match out {
                Ok(_) => {}
                Err(e) if !e.refused && e.errno == libc::ENOENT => {}
                // the host answered for the link meanwhile, and what is there now decides
                Err(e) if !e.refused && e.errno == libc::EAGAIN => {
                    drop(_turn);
                    return self.unlink_since(began, parent, name, dir);
                }
                Err(e) => return self.core.finish(target.id, Err(e)),
            }
            self.core.drop_deferred(target.id);
            let staging = self.core.t().get(target.id).and_then(|n| n.staging);
            if let Some(sid) = staging {
                self.core.writer.unlinked(sid);
            }
            self.core.tw().remove_at(target.id, parent, name);
            return Ok(());
        }
        if target.queued {
            let slot = slot.ok_or(Errno::EIO)?;
            return self.queue_unlink(slot, &target, parent, name, dir);
        }
        if target.domain == GDomain::Local {
            let (pdir, nm) = target.path.split_last().ok_or(Errno::EBUSY)?;
            let d = self.core.overlay_dir(pdir, false).map_err(|e| eio(&e))?;
            let flags = if dir {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            };
            match crate::sys::fs::unlinkat(&d, nm, flags) {
                Ok(()) | Err(crate::sys::fs::Errno::NOENT) => {}
                Err(e) => return Err(erx(e)),
            }
        }
        self.core.tw().remove_at(target.id, parent, name);
        Ok(())
    }

    // an entry the host cannot have heard of goes with its creation, and there is nothing to delete there
    fn unlink_unsent(&self, target: &Doomed, parent: NodeId, name: &str) -> Result<bool, Errno> {
        let _turn = self.core.stage_turn(target.id);
        let held = {
            let t = self.core.t();
            t.named(parent, name)
                .filter(|(id, _)| *id == target.id)
                .and_then(|(_, n)| Some((n.meta.kind, n.unacked?, n.staging)))
        };
        let Some((kind, made, staging)) = held else {
            return Ok(false);
        };
        let gone = match (kind, staging) {
            (Kind::File, Some(sid)) => self.core.writer.forget_unsent(sid),
            (Kind::File, None) => false,
            _ => self.core.writer.forget_unsent_mk(made),
        };
        if !gone {
            return Ok(false);
        }
        if let Some(sid) = staging {
            self.core.writer.cancel_deferred(sid);
        }
        let mut fx = Vec::new();
        {
            let mut t = self.core.tw();
            let word = t.get_mut(target.id).and_then(|n| n.word.take());
            t.remove_at(target.id, parent, name);
            match word.and_then(|w| w.holds) {
                Some((meta, _)) => restore_left(&mut t, &target.path, meta, &mut fx),
                None => t.prune(parent, &mut fx),
            }
        }
        self.core.kick(fx);
        if kind == Kind::Dir {
            self.core.remove_overlay(&target.path);
        }
        Ok(true)
    }

    // the entry is gone at once and the delete joins the ordered pipe; `Core::removed` deals with the answer
    fn queue_unlink(
        &self,
        slot: DeleteSlot<'_>,
        target: &Doomed,
        parent: NodeId,
        name: &str,
        dir: bool,
    ) -> Result<(), Errno> {
        let staging = self.core.t().get(target.id).and_then(|n| n.staging);
        let stand = self
            .core
            .tw()
            .bury(target.id, parent, name)
            .ok_or(Errno::ENOENT)?;
        // deleting it again is a new decision about what the host kept
        self.core.writer.take_refused_name(&target.path);
        let sent = self.core.writer.remove_async(Unlink {
            key: slot.key(),
            path: target.path.clone(),
            expect: target.expect,
            ours: target.ours.clone(),
            shown: Some(Box::new(target.meta.clone())),
            stand,
            retried: false,
            quiet: false,
        });
        if let Err(e) = sent {
            let back = self.core.tw().unbury(stand);
            if let Some((p, n)) = back {
                self.core
                    .kick(vec![Effect::InvalEntry(p, n), Effect::InvalInode(p)]);
            }
            return Err(en(e));
        }
        slot.sent();
        if let Some(sid) = staging {
            self.core.writer.cancel_deferred(sid);
            self.core.writer.unlinked(sid);
        }
        if dir {
            self.core.remove_overlay(&target.path);
        }
        Ok(())
    }

    fn do_rename(
        &self,
        parent: NodeId,
        name: &OsStr,
        newparent: NodeId,
        newname: &OsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        let over = newname.to_str().and_then(|name| {
            let t = self.core.t();
            let (id, n) = t.named(newparent, name)?;
            Some(self.began(&t, id, n))
        });
        #[cfg(test)]
        self.begun.fetch_add(1, Relaxed);
        for _ in 0..LOOK_TRIES {
            for (up, n) in [(parent, name), (newparent, newname)] {
                if let Some(n) = n.to_str() {
                    self.await_link(up, n)?;
                }
            }
            let dst = newname
                .to_str()
                .and_then(|n| self.core.t().named(newparent, n).map(|(id, _)| id));
            if let Some(d) = dst {
                drop(self.core.stage_turn(d));
            }
            match self.rename_once(parent, name, newparent, newname, flags, over.as_ref()) {
                // the host answered for what it names while it was made ready
                Err(e) if e == Errno::EAGAIN => {}
                r => {
                    // a mode or time can have looked for it by its old name just then
                    if r.is_ok() && self.core.strays_moved() {
                        self.core.writer.recheck();
                    }
                    return r;
                }
            }
        }
        Err(Errno::EIO)
    }

    fn rename_once(
        &self,
        parent: NodeId,
        name: &OsStr,
        newparent: NodeId,
        newname: &OsStr,
        flags: RenameFlags,
        over: Option<&Began>,
    ) -> Result<(), Errno> {
        self.core.ready_rules();
        if flags.contains(RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        let newname = name_of(newname)?;
        // a rename from or onto a name with deletes unanswered at or below it goes after their answers
        self.await_rename_ends(parent, name, newparent, newname.as_str())?;
        #[cfg(unix)]
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            return self.do_exchange(parent, name, newparent, &newname);
        }
        // ntfs cannot swap two names in one step, and linux answers an unsupported flag the same way
        #[cfg(windows)]
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            return Err(Errno::EINVAL);
        }
        self.core.load_local(newparent);
        let existing = self
            .core
            .t()
            .named(newparent, newname.as_str())
            .map(|(id, _)| id);
        if let Some(d) = existing {
            self.core.load_local(d);
        }
        // a commit of the file still being settled decides which version the rename names
        let _turn = loop {
            let source = || {
                let t = self.core.t();
                let (id, n) = t.named(parent, name)?;
                (n.meta.kind == Kind::File && n.domain != GDomain::Local).then_some(id)
            };
            let Some(id) = source() else { break None };
            let turn = self.core.stage_turn(id);
            if source() == Some(id) {
                break Some(turn);
            }
        };
        struct Plan {
            sid: NodeId,
            skind: Kind,
            sdom: GDomain,
            sexpect: Expect,
            sperm: u16,
            staging: Option<u32>,
            link: Option<LinkTarget>,
            smeta: Meta,
            dmeta: Option<Meta>,
            from: RelPath,
            to: RelPath,
            ddom: GDomain,
            dst: Option<NodeId>,
            // the number the host last gave what is there
            dst_ver: Seq,
            over_link: bool,
            to_expect: Expect,
        }
        let plan = {
            let t = self.core.t();
            let (sid, s) = t.named(parent, name).ok_or(Errno::ENOENT)?;
            let np = t.get(newparent).ok_or(Errno::ENOENT)?;
            if !np.is_dir() {
                return Err(Errno::ENOTDIR);
            }
            if s.is_dir() && t.is_within(newparent, sid) {
                return Err(Errno::EINVAL);
            }
            let dst = t.named(newparent, newname.as_str());
            if let Some((did, d)) = dst {
                if did == sid {
                    return Ok(());
                }
                if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                    return Err(Errno::EEXIST);
                }
                match (s.is_dir(), d.is_dir()) {
                    (true, false) => return Err(Errno::ENOTDIR),
                    (false, true) => return Err(Errno::EISDIR),
                    (true, true) if t.holds_any(did) == Some(true) => {
                        return Err(Errno::ENOTEMPTY);
                    }
                    _ => {}
                }
            }
            let ends = [Some(s.domain), Some(np.domain), dst.map(|(_, d)| d.domain)];
            for d in ends.into_iter().flatten() {
                self.core.git_busy(d)?;
            }
            if ends
                .into_iter()
                .flatten()
                .any(|d| self.core.change_domain(d) == GDomain::GitRo)
            {
                return Err(Errno::EROFS);
            }
            let from = name_path(&t, sid, s, parent, name).ok_or(Errno::ENOENT)?;
            let to = t
                .rel_path(newparent)
                .ok_or(Errno::ENOENT)?
                .join(&newname)
                .map_err(|_| Errno::ENAMETOOLONG)?;
            let ddom = match dst {
                Some((_, d)) => self.core.change_domain(d.domain),
                None => self.core.classify_new(np.domain, &to, s.is_dir())?,
            };
            // the host has no fifos or sockets
            if s.special != Special::None && ddom != GDomain::Local {
                return Err(Errno::EXDEV);
            }
            if ddom == GDomain::Synced
                && dst.is_none()
                && self.core.fold_clash(&t, newparent, &newname, Some(sid))
            {
                return Err(Errno::EEXIST);
            }
            let expect = self.taken(&t, over, &to, dst).ok_or(en(REFUSED))?;
            Plan {
                sid,
                skind: s.meta.kind,
                sdom: self.core.change_domain(s.domain),
                sexpect: node_expect(s, t.index_id()),
                sperm: s.meta.perm,
                staging: s.staging,
                link: s.meta.link.clone(),
                smeta: s.meta.clone(),
                dmeta: dst.map(|(_, d)| d.meta.clone()),
                from,
                to,
                ddom,
                dst: dst.map(|(i, _)| i),
                dst_ver: dst.map_or(0, |(_, d)| d.latest().1),
                over_link: dst.is_some_and(|(_, d)| d.meta.kind == Kind::Symlink),
                to_expect: expect,
            }
        };
        let p = plan;
        #[cfg(test)]
        IN_VIEW.set(p.dmeta.clone());
        let dir = p.skind == Kind::Dir;
        let (fdir, fname) = p.from.split_last().ok_or(Errno::EBUSY)?;
        let (tdir, tname) = p.to.split_last().ok_or(Errno::EINVAL)?;
        let (mut unsent_here, mut theirs_left, mut replaced) = (false, false, false);
        let (mut moving, mut merged, mut own_ver) = (None, false, None);
        // a later save of what it replaces must not reach the host before it
        let mut replaced_turn = None;
        // the copy of what it replaces is busy for as long as a save of it waits for the host
        let copy = p.dst.and_then(|d| {
            let sid = self.core.t().get(d).and_then(|n| n.staging);
            Some((d, sid?))
        });
        let mut nameless = None;
        let settle_replaced = |nameless: Option<u32>| {
            if let Some(sid) = nameless {
                self.core.writer.unlinked(sid);
            }
            if let Some((d, sid)) = copy {
                self.core.drop_copy(d, sid);
            }
        };
        // whoever finds it just then is told what it was
        let own = p.dst.filter(|_| p.ddom == GDomain::Local && !dir);
        if let Some(d) = own {
            let _ = self.core.refresh_local(d);
        }
        #[cfg(target_os = "linux")]
        let last = own.and_then(|d| Some((d, self.open_plain(d, &p.to)?)));
        let mut names = None;
        let new_meta = match (p.sdom, p.ddom) {
            (GDomain::Local, GDomain::Local) => {
                let sd = self.core.overlay_dir(fdir, false).map_err(|e| eio(&e))?;
                let dd = self.core.overlay_dir(tdir, true).map_err(|e| eio(&e))?;
                names = Some(self.core.names_move());
                crate::sys::fs::renameat(&sd, fname, &dd, tname).map_err(erx)?;
                None
            }
            (GDomain::Synced, GDomain::Synced) => {
                if let Some(l) = &p.link
                    && !l.stays_within(&p.to)
                {
                    return Err(Errno::EPERM);
                }
                let from_expect = p.sexpect;
                let own = p.skind == Kind::File && self.core.t().was_acked(p.sid);
                let unsent = match p.dst {
                    None if self.core.writer.doubts(&p.to).is_empty() => {
                        self.rename_unsent(p.sid, &p.to)
                    }
                    _ => None,
                };
                unsent_here = unsent.is_some();
                let r = match unsent {
                    Some(meta) => Ok(Renamed {
                        meta,
                        merged: false,
                        own: None,
                    }),
                    None => {
                        // the host puts no content in the place of a link, so none can go inside the rename
                        if p.over_link
                            && let Some(sid) = p.staging
                        {
                            let r = self.core.writer.flush_ordered(sid);
                            self.core.finish(p.sid, r)?;
                        }
                        for end in [Some(p.sid), p.dst].into_iter().flatten() {
                            if self.settle_doubt(end)? {
                                return Err(Errno::EAGAIN);
                            }
                        }
                        // nor is an answer for what it replaces half dealt with
                        let settled = p.dst.map(|d| self.core.try_stage_turn(d));
                        if matches!(settled, Some(None)) {
                            return Err(Errno::EAGAIN);
                        }
                        let ours = p.dst.and_then(|d| self.unheard_content(d));
                        let _aim = self.core.writer.aim(&p.to);
                        // an answer that came meanwhile may have changed what is at either name
                        let stands = {
                            let t = self.core.t();
                            let dst = t.named(newparent, newname.as_str());
                            t.named(parent, name).is_some_and(|(id, _)| id == p.sid)
                                && dst.map(|(id, _)| id) == p.dst
                                && self.taken(&t, over, &p.to, dst) == Some(p.to_expect)
                        };
                        if !stands {
                            return Err(Errno::EAGAIN);
                        }
                        replaced_turn = settled.flatten().filter(|_| copy.is_some());
                        let ends = [Some(p.sid), p.dst].into_iter().flatten();
                        let made: Vec<u64> = ends.filter_map(|end| self.link_made(end)).collect();
                        let inside = p.dst.and_then(|_| self.core.t().known_inside(p.sid));
                        // a copy sent along may owe the host its mode and times after it
                        let alone = p.staging.is_none();
                        moving = Some(self.core.begin_move(Some(p.sid), &p.from, &p.to, alone));
                        // the host has another version by now, which such a rename leaves where it is
                        let edited = p.staging.and_then(|s| self.core.writer.edited(s));
                        replaced =
                            edited.is_some_and(|v| p.smeta.version().is_some_and(|m| m != v));
                        self.core.writer.rename(RenameReq {
                            from: &p.from,
                            to: &p.to,
                            from_expect,
                            to_expect: ours.map_or(p.to_expect, Expect::Is),
                            staging: p.staging,
                            local: None,
                            discard: own,
                            meta: Some(&p.smeta),
                            over: p.dmeta.as_ref(),
                            inside: inside.as_ref(),
                            made: &made,
                        })
                    }
                };
                match r {
                    Ok(Renamed {
                        meta,
                        merged: m,
                        own,
                    }) => {
                        (merged, own_ver) = (m, own);
                        if dir {
                            names = Some(self.core.names_move());
                            self.move_overlay(fdir, fname, tdir, tname);
                            let inside = |id| self.core.t().is_within(id, p.sid);
                            self.core.writer.moved(&p.from, &p.to, &inside);
                        }
                        if !unsent_here {
                            (theirs_left, nameless) = self.renamed_on_host(p.sid, p.dst);
                        }
                        Some(meta)
                    }
                    Err(e) => {
                        let mut taken_off = false;
                        if e.refused {
                            let mut fx = vec![Effect::InvalEntry(newparent, newname.clone())];
                            if let Some(d) = p.dst {
                                fx.push(Effect::InvalInode(d));
                            }
                            if p.staging.is_some() || own {
                                taken_off = true;
                                self.core.drop_deferred(p.sid);
                                self.core.tw().remove(p.sid);
                                if let Ok(n) = Name::new(name) {
                                    fx.push(Effect::InvalEntry(parent, n));
                                }
                            }
                            self.core.kick(fx);
                            self.core.clear_left();
                        }
                        // a new link may have told how it ended before it was given up here
                        let doubts = self.core.writer.doubts(&p.to).into_iter();
                        for d in doubts.filter(|d| (&d.from, &d.to) == (&p.from, &p.to)) {
                            if self.core.follow_landed(&d.from, &d.to) {
                                self.core.writer.settled_doubt(&d, true);
                            }
                        }
                        // that the old name is gone was not of this rename then
                        let mut fx = Vec::new();
                        let gone = {
                            let mut t = self.core.tw();
                            let told = moving.as_mut().map(|m| m.settle(&mut t));
                            let gone = told == Some(Renaming::Gone);
                            if gone {
                                t.remove_told(p.sid, &mut fx);
                            }
                            gone
                        };
                        self.core.kick(fx);
                        drop(moving);
                        // somebody else's file can have been out of view behind it
                        if gone || taken_off {
                            self.core.look_again(p.from);
                        }
                        return Err(en(e.errno));
                    }
                }
            }
            (GDomain::Local, GDomain::Synced) => {
                if dir {
                    let mv = Move {
                        sid: p.sid,
                        from: &p.from,
                        to: &p.to,
                        perm: p.sperm,
                        src: (parent, name),
                        dst: (newparent, newname),
                        replaces: p.dst,
                    };
                    return self.move_in(mv);
                }
                // the host cannot hold a second name for the same file
                if self.core.t().has_links(p.sid) {
                    return Err(Errno::EXDEV);
                }
                let m = match p.skind {
                    Kind::Symlink => {
                        let target = self.core.read_local_link(&p.from).ok_or(Errno::EIO)?;
                        if !target.stays_within(&p.to) {
                            return Err(Errno::EPERM);
                        }
                        self.core.writer.symlink(&p.to, &target).map_err(en)?
                    }
                    _ => {
                        let fd =
                            sys::open_beneath(self.core.overlay.as_fd(), &p.from, OFlags::RDONLY)
                                .map_err(|e| eio(&e))?;
                        let rq = RenameReq {
                            from: &p.from,
                            to: &p.to,
                            from_expect: Expect::Absent,
                            to_expect: p.to_expect,
                            staging: None,
                            local: Some((fd.as_fd(), p.sperm)),
                            discard: false,
                            meta: None,
                            over: p.dmeta.as_ref(),
                            inside: None,
                            made: &[],
                        };
                        self.core.writer.rename(rq).map_err(|e| en(e.errno))?.meta
                    }
                };
                self.core.remove_overlay(&p.from);
                Some(m)
            }
            (GDomain::Synced, GDomain::Local) => {
                if dir {
                    let mv = Move {
                        sid: p.sid,
                        from: &p.from,
                        to: &p.to,
                        perm: p.sperm,
                        src: (parent, name),
                        dst: (newparent, newname),
                        replaces: p.dst,
                    };
                    return self.move_out(mv);
                }
                let dd = self.core.overlay_dir(tdir, true).map_err(|e| eio(&e))?;
                self.copy_out(
                    &p.from,
                    p.skind,
                    p.sid,
                    p.staging,
                    p.link.as_ref(),
                    p.sperm,
                    &dd,
                    tname,
                )?;
                let expect = match p.skind {
                    Kind::File => p.sexpect,
                    _ => Expect::Any,
                };
                match self.core.writer.remove(&p.from, expect, Some(&p.smeta)) {
                    Ok(_) => {}
                    Err(e) if !e.refused && e.errno == libc::ENOENT => {}
                    Err(e) => {
                        let _ = crate::sys::fs::unlinkat(&dd, tname, AtFlags::empty());
                        return self.core.finish(p.sid, Err(e));
                    }
                }
                self.core.drop_deferred(p.sid);
                None
            }
            _ => return Err(Errno::EROFS),
        };
        let landed = p.sdom == GDomain::Synced && p.ddom == GDomain::Synced && !unsent_here;
        // the folder they are in can have another name by now
        let mut moves = self.core.writer.moves.list();
        let mut t = self.core.tw();
        let at = moving.as_ref().and_then(|m| moves.paths(m.no));
        let (from, to) = at.unwrap_or_else(|| (p.from.clone(), p.to.clone()));
        // a rename that landed on a lost link may already show as the host has it
        let shown = p.sdom == GDomain::Synced && t.get(p.sid).is_none_or(|n| !n.attached());
        // what the host told of before it answered came before the rename: what has the old name now is what it moved
        let now = if shown && landed && p.staging.is_none() {
            t.child(parent, name).unwrap_or(p.sid)
        } else {
            p.sid
        };
        // the host may have told of a file at the new name after its answer, or an older one just before it
        let there = t.child(newparent, newname.as_str());
        let told = landed
            && !dir
            && (there != p.dst
                || there
                    .and_then(|d| t.get(d))
                    .is_some_and(|d| d.latest().1 != p.dst_ver));
        // and lists a directory there with the mode it has
        let listed = there
            .filter(|&id| dir && id != p.sid && Some(id) != p.dst && t.left(p.sid))
            .and_then(|id| t.get(id))
            .filter(|n| n.is_dir())
            .map(|n| n.meta.clone());
        let to_name = newname.clone();
        let mut fx = Vec::new();
        if now != p.sid {
            // the kernel has the entry it knew at the new name
            fx.push(Effect::InvalEntry(newparent, to_name.clone()));
            fx.push(Effect::InvalInode(newparent));
        }
        if !t.relink(now, (parent, name), newparent, newname) {
            drop(moves);
            if !landed && !(shown && t.resolve(&to).is_some()) {
                drop(t);
                settle_replaced(nameless);
                return Err(Errno::ENOENT);
            }
            if landed && t.get(now).is_some_and(GNode::attached) {
                t.remove(now);
                fx.extend(Name::new(name).map(|n| Effect::InvalEntry(parent, n)));
            }
            if landed && let Some(meta) = new_meta {
                let path = to.clone();
                // the folder was found under that name meanwhile, listed anew
                if from != p.from || to != p.to {
                    t.apply(&Change::Rename { from, to }, &mut fx);
                    if let Some(sid) = p.staging {
                        self.core.writer.place(sid, path.clone());
                    }
                }
                t.apply(&Change::Upsert { path, meta, ver: 0 }, &mut fx);
            }
            drop(t);
            drop(moving);
            // the kernel now has the old inode at the new name
            fx.push(Effect::InvalEntry(newparent, to_name));
            self.core.kick(fx);
            settle_replaced(nameless);
            drop(replaced_turn);
            self.core.clear_left();
            return Ok(());
        }
        if dir && let Some(m) = &moving {
            moves.rebase(&from, &to, Some(m.no));
        }
        drop(moves);
        #[cfg(target_os = "linux")]
        if let Some((d, file)) = last {
            t.keep_last(d, file);
        }
        drop(names);
        self.core.kick(fx);
        let state = moving.as_mut().map(|m| m.settle(&mut t));
        // such a rename can be overtaken by what the host tells after its answer
        theirs_left |=
            p.staging.is_some() && matches!(state, Some(Renaming::Told | Renaming::Remade));
        let unsure = t.take_unsure();
        if unsent_here {
            let mut fx = Vec::new();
            let word = t.get_mut(p.sid).and_then(|n| n.word.take());
            // the host's own entry at the old name was out of view behind it
            match word.and_then(|w| w.holds) {
                Some((theirs, _)) => restore_left(&mut t, &from, theirs, &mut fx),
                None => t.prune(parent, &mut fx),
            }
            self.core.kick(fx);
        } else {
            // what the host told of the old name was out of view behind the file being saved there
            if let Some(n) = t.get_mut(p.sid).filter(|_| p.staging.is_some()) {
                let word = n.word.take();
                replaced |= n.held.is_some() || word.is_some_and(|w| w.holds.is_some());
            }
            theirs_left |= replaced;
            // it may have been all that kept a directory the host no longer has
            let mut fx = Vec::new();
            t.prune(parent, &mut fx);
            self.core.kick(fx);
        }
        if let Some(n) = t.get_mut(now) {
            n.domain = p.ddom;
            if let Some(m) = listed.or(new_meta) {
                n.read_ver = m.version();
                // what the host moved is an earlier save of it that nobody heard of, and not what is shown
                let anew = p.staging.is_none()
                    && !merged
                    && n.meta.version().is_some()
                    && m.version().is_some_and(|v| n.meta.version() != Some(v));
                if anew {
                    let mut fx = Vec::new();
                    n.saved(m.version());
                    let (path, ver) = (to.clone(), n.ver);
                    t.apply(&Change::Upsert { path, meta: m, ver }, &mut fx);
                    self.core.kick(fx);
                } else {
                    t.answered(now, m);
                }
            }
        }
        if merged {
            let mut fx = Vec::new();
            let theirs = t.get(now).map(|n| n.meta.clone());
            let ceded =
                own_ver.is_some() && theirs.is_some_and(|m| t.cede(now, own_ver, m, &mut fx));
            if !ceded {
                t.host_won(now, &mut fx);
            }
            self.core.kick(fx);
        }
        drop(t);
        // whoever takes in the host's messages waits for this, so nothing below may need another answer first
        drop(moving);
        settle_replaced(nameless);
        drop(replaced_turn);
        if p.ddom == GDomain::Local {
            let _ = self.core.refresh_local(p.sid);
        }
        if !unsure.is_empty() {
            self.confirm(unsure);
        }
        if p.sdom == GDomain::Synced && p.ddom == GDomain::Synced {
            self.core.clear_left();
        }
        // the host may have got to it only after it moved the directory that is in
        if landed {
            let at = self.core.t().rel_path(now);
            self.core.astray(&p.to, at);
        }
        if told {
            self.core.look_again(to);
        }
        if theirs_left {
            self.core.look_again(from);
        }
        Ok(())
    }

    // a program that found the file before it was replaced can still open it, as on a disk
    #[cfg(target_os = "linux")]
    fn open_plain(&self, id: NodeId, path: &RelPath) -> Option<OwnedFd> {
        let plain = |n: &GNode| n.meta.kind == Kind::File && n.special == Special::None;
        self.core.t().get(id).filter(|n| plain(n))?;
        let how = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        sys::open_beneath(self.core.overlay.as_fd(), path, how).ok()
    }

    // the host tells of all it has in a directory it moved right after its answer: what it left out is asked about
    fn confirm(&self, kids: Vec<Stood>) {
        let core = Arc::downgrade(&self.core);
        let ask = move || {
            std::thread::sleep(TOLD_BY);
            let Some(core) = core.upgrade() else { return };
            for k in kids {
                let path = core.t().still_stands(&k);
                if let Some(p) = path {
                    core.look_again(p);
                }
            }
        };
        let name = "proj-aside".to_owned();
        let _ = std::thread::Builder::new().name(name).spawn(ask);
    }

    // what the host holds of a file is known before a rename names it by its version
    // true when there was a doubt
    fn settle_doubt(&self, id: NodeId) -> Result<bool, Errno> {
        let Some(sid) = self.core.t().get(id).and_then(|n| n.staging) else {
            return Ok(false);
        };
        match self.core.writer.settle_doubt(sid) {
            Some(r) => self.core.finish(id, r).map(|()| true),
            None => Ok(false),
        }
    }

    // what a new file the host has not answered for will hold there once it does
    fn unheard_content(&self, id: NodeId) -> Option<Version> {
        let sid = self.core.t().get(id).and_then(|n| n.staging)?;
        self.core.writer.unanswered_versions(sid).first().copied()
    }

    // what a rename expects at the name it takes. somebody else's change of the file there since it began is the host's to
    // merge with it. None for a link, another file altogether, or one that a rename from here brought whose program heard
    // that it failed: there is nothing to merge that with, and neither is to be lost
    fn taken(
        &self,
        t: &GTree,
        over: Option<&Began>,
        to: &RelPath,
        dst: Option<(NodeId, &GNode)>,
    ) -> Option<Expect> {
        let theirs = dst.filter(|(_, d)| {
            d.meta.kind != Kind::Dir
                && self.core.change_domain(d.domain) == GDomain::Synced
                && d.vis != Vis::PendingDelete
        });
        let theirs = theirs.map(|(id, d)| (Came::of(t, id, d), &d.meta));
        match theirs.filter(|(came, m)| came.since(over) && !self.saved_there(to, m)) {
            Some((came, m)) => {
                let moved = m.version().is_some_and(|v| self.core.writer.may_be_ours(v));
                let file = m.kind == Kind::File && !moved;
                let over = over.filter(|b| came.is_of(b) && file);
                over.map(|b| b.expect).filter(|e| *e != Expect::Any)
            }
            None => Some(self.replaced(t, dst.map(|(_, d)| d))),
        }
    }

    // whether the host can have a file's content from a save here that heard no answer
    fn saved_there(&self, path: &RelPath, m: &Meta) -> bool {
        m.version()
            .is_some_and(|v| self.core.writer.saved_there(path, v))
    }

    // what is expected of the file at a name that is replaced
    fn replaced(&self, t: &GTree, dst: Option<&GNode>) -> Expect {
        // nothing of it was ever sent, so what the host has there was never seen here
        if dst.is_some_and(|d| d.unacked.is_some() && d.is_pending() && d.read_ver.is_none()) {
            return Expect::Absent;
        }
        let told = dst.and_then(|d| d.meta.version());
        match dest_expect(dst, t.index_id()) {
            Expect::Is(v) => {
                let ours = told.filter(|v| self.core.writer.may_be_ours(*v));
                Expect::Is(ours.unwrap_or(v))
            }
            e => e,
        }
    }

    // the host answered a rename: it has the file under its new name, and what that replaced is no more.
    // true when it told of something of its own at the old one
    // also the copy of the replaced file, if it is busy now and has yet to hear that it lost its name
    fn renamed_on_host(&self, id: NodeId, replaced: Option<NodeId>) -> (bool, Option<u32>) {
        let mut theirs = false;
        let replaced = {
            let mut t = self.core.tw();
            if let Some(n) = t.get_mut(id) {
                // that the old name is empty is told apart from the rename when the entry takes its new one
                theirs = n.word.as_ref().is_some_and(|w| w.holds.is_some());
                if theirs {
                    n.word = None;
                }
                if n.meta.kind == Kind::File {
                    n.unacked = None;
                }
            }
            // nobody is left to write what it replaced, and a file never sent has nothing to go to
            let d = replaced.and_then(|d| t.get(d));
            d.filter(|n| n.unacked.is_some() || n.open.load(Relaxed) == 0)
                .and_then(|n| n.staging)
        };
        self.core.writer.take_heard(id);
        let busy = replaced.filter(|&sid| !self.core.writer.try_unlinked(sid));
        (theirs, busy)
    }

    // a synced directory's overlay counterpart (its guest-only children) moves with it
    fn move_overlay(&self, fdir: &str, fname: &str, tdir: &str, tname: &str) {
        let Ok(sd) = self.core.overlay_dir(fdir, false) else {
            return;
        };
        if sys::stat_key_at(sd.as_fd(), fname).is_err() {
            return;
        }
        if let Ok(dd) = self.core.overlay_dir(tdir, true) {
            move_entry(sd.as_fd(), fname, dd.as_fd(), tname, 0);
        }
    }

    // writes the content of a synced entry into the overlay at dd/tname
    #[allow(clippy::too_many_arguments)]
    fn copy_out(
        &self,
        from: &RelPath,
        kind: Kind,
        id: NodeId,
        staging: Option<u32>,
        link: Option<&LinkTarget>,
        perm: u16,
        dd: &OwnedFd,
        tname: &str,
    ) -> Result<(), Errno> {
        if kind == Kind::Symlink {
            let l = link.ok_or(Errno::EIO)?;
            return crate::sys::fs::symlinkat(l.as_str(), dd, tname).map_err(erx);
        }
        let tmp = format!(
            "{}mv{}",
            crate::proto::path::TMP_PREFIX,
            self.next.fetch_add(1, Relaxed)
        );
        let flags =
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let out = crate::sys::fs::openat(
            dd,
            tmp.as_str(),
            flags,
            Mode::from_bits_truncate(u32::from(perm) as _),
        )
        .map_err(erx)?;
        let staged = staging.and_then(|s| self.core.writer.staging_fd(s));
        let r = fsops::fix_mode(out.as_fd(), u32::from(perm)).map_err(en);
        let r = r.and_then(|()| match staged {
            Some(fd) => sys::clone_or_copy(fd.as_fd(), out.as_fd()).map_err(|e| eio(&e)),
            None => match self.core.version_or_new(id, Instant::now() + WAIT)? {
                Some(v) if v.size > 0 => {
                    let deadline = Instant::now() + WAIT + Duration::from_millis(v.size >> 12);
                    self.core
                        .cache
                        .fetch_whole(&v.hash, from, v.size, deadline)
                        .map_err(en)
                        .and_then(|b| sys::clone_or_copy(b.fd(), out.as_fd()).map_err(|e| eio(&e)))
                }
                _ => Ok(()),
            },
        });
        drop(out);
        let r = r.and_then(|()| crate::sys::fs::renameat(dd, tmp.as_str(), dd, tname).map_err(erx));
        if r.is_err() {
            let _ = crate::sys::fs::unlinkat(dd, tmp.as_str(), AtFlags::empty());
        }
        r
    }

    // every entry below root, with the overlay loaded; anything a copy cannot carry is EXDEV
    fn scan_moved(&self, root: NodeId) -> Result<Vec<Moved>, Errno> {
        let mut out: Vec<Moved> = Vec::new();
        let mut stack: Vec<(NodeId, Option<usize>)> = vec![(root, None)];
        let mut bytes = 0u64;
        while let Some((dir, at)) = stack.pop() {
            self.core.load_local(dir);
            let t = self.core.t();
            let Some(kids) = t.get(dir).and_then(|n| n.children.as_ref()) else {
                continue;
            };
            let base = at.and_then(|i| out.get(i)).map(|m| m.rel.clone());
            for (name, &id) in kids {
                let Some(n) = t.get(id) else { continue };
                if n.vis == Vis::PendingDelete {
                    continue;
                }
                // read-only entries cannot leave the host, and a second name cannot follow its file
                if n.domain == GDomain::GitRo
                    || n.parent != dir
                    || n.name != *name
                    || t.has_links(id)
                {
                    return Err(Errno::EXDEV);
                }
                bytes = bytes.saturating_add(n.meta.size);
                if out.len() >= MOVE_ENTRIES || bytes > MOVE_BYTES {
                    return Err(Errno::EXDEV);
                }
                let rel = match &base {
                    Some(b) => format!("{b}/{}", name.as_str()),
                    None => name.as_str().to_owned(),
                };
                if n.is_dir() {
                    stack.push((id, Some(out.len())));
                }
                out.push(Moved {
                    id,
                    up: at,
                    rel,
                    meta: n.meta.clone(),
                    expect: node_expect(n, t.index_id()),
                    staging: n.staging,
                    special: n.special,
                    local: n.domain == GDomain::Local,
                    open: n.open.load(Relaxed) > 0,
                });
            }
        }
        Ok(out)
    }

    // close(2) returns before the kernel sends release, so a just-written file may still count as open
    fn scan_settled(&self, root: NodeId, busy: fn(&Moved) -> bool) -> Result<Vec<Moved>, Errno> {
        for _ in 0..STALE_TRIES {
            let items = self.scan_moved(root)?;
            if !items.iter().any(busy) {
                return Ok(items);
            }
            std::thread::sleep(STALE_STEP);
        }
        Err(Errno::EXDEV)
    }

    fn copy_moved(
        &self,
        from: &RelPath,
        to: &RelPath,
        m: &Moved,
    ) -> Result<Option<RelPath>, Errno> {
        let src = under(from, &m.rel)?;
        let dst = under(to, &m.rel)?;
        let (pd, nm) = dst.split_last().ok_or(Errno::EINVAL)?;
        let d = self.core.overlay_dir(pd, false).map_err(|e| eio(&e))?;
        let perm = u32::from(m.meta.perm);
        match m.meta.kind {
            Kind::Dir => match fsops::mkdir(d.as_fd(), nm, perm) {
                Ok(()) => Ok(Some(dst)),
                // the directory's guest-only part, already moved with its parent
                Err(libc::EEXIST) => fsops::chmod_at(d.as_fd(), nm, perm)
                    .map(|()| None)
                    .map_err(en),
                Err(e) => Err(en(e)),
            },
            kind => {
                let link = m.meta.link.as_ref();
                self.copy_out(&src, kind, m.id, m.staging, link, m.meta.perm, &d, nm)?;
                Ok(Some(dst))
            }
        }
    }

    fn unhost(&self, p: &RelPath, expect: Expect, meta: &Meta, left: &mut Vec<(RelPath, Meta)>) {
        match self.core.writer.remove(p, expect, Some(meta)) {
            Ok(_) => {}
            Err(e) if !e.refused && e.errno == libc::ENOENT => {}
            Err(e) if e.refused => {
                if let Some(cur) = e.current {
                    left.push((p.clone(), cur));
                }
            }
            Err(_) => left.push((p.clone(), meta.clone())),
        }
    }

    // a synced directory renamed onto an ignored name: copied into the overlay, then removed from the host
    fn move_out(&self, mv: Move<'_>) -> Result<(), Errno> {
        // a file being written keeps its staged copy tied to the old path
        let items = self.scan_settled(mv.sid, |m| !m.local && m.staging.is_some() && m.open)?;
        let (fdir, fname) = mv.from.split_last().ok_or(Errno::EBUSY)?;
        let (tdir, tname) = mv.to.split_last().ok_or(Errno::EINVAL)?;
        let dd = self.core.overlay_dir(tdir, true).map_err(|e| eio(&e))?;
        let sd = self
            .core
            .overlay_dir(fdir, false)
            .ok()
            .filter(|sd| sys::stat_key_at(sd.as_fd(), fname).is_ok());
        // the guest-only part moves as a whole and the synced entries are copied in beside it
        let made_root = match &sd {
            Some(sd) => {
                crate::sys::fs::renameat(sd, fname, &dd, tname).map_err(erx)?;
                false
            }
            None => match fsops::mkdir(dd.as_fd(), tname, u32::from(mv.perm)) {
                Ok(()) => true,
                Err(libc::EEXIST) if mv.replaces.is_some() => {
                    fsops::chmod_at(dd.as_fd(), tname, u32::from(mv.perm)).map_err(en)?;
                    false
                }
                Err(e) => return Err(en(e)),
            },
        };
        let mut made: Vec<(RelPath, bool)> = Vec::new();
        let mut res = Ok(());
        for m in items.iter().filter(|m| !m.local) {
            match self.copy_moved(mv.from, mv.to, m) {
                Ok(Some(p)) => made.push((p, m.meta.kind == Kind::Dir)),
                Ok(None) => {}
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        let undo = || {
            for (p, dir) in made.iter().rev() {
                if let Some((d, n)) = p.split_last()
                    && let Ok(fd) = self.core.overlay_dir(d, false)
                {
                    let fl = if *dir {
                        AtFlags::REMOVEDIR
                    } else {
                        AtFlags::empty()
                    };
                    let _ = crate::sys::fs::unlinkat(&fd, n, fl);
                }
            }
            match &sd {
                Some(sd) => {
                    let _ = crate::sys::fs::renameat(&dd, tname, sd, fname);
                }
                None if made_root => {
                    let _ = crate::sys::fs::unlinkat(&dd, tname, AtFlags::REMOVEDIR);
                }
                None => {}
            }
        };
        if let Err(e) = res {
            undo();
            return Err(e);
        }
        let ours =
            || std::iter::once(mv.sid).chain(items.iter().filter(|m| !m.local).map(|m| m.id));
        let root = {
            let mut t = self.core.tw();
            // something came, went or was written there while it was copied
            if !copied_whole(&t, mv.sid, &items) {
                drop(t);
                undo();
                return Err(Errno::EAGAIN);
            }
            let root = t
                .get(mv.sid)
                .map(|n| (n.meta.clone(), node_expect(n, t.index_id())));
            // the host's word that it is gone comes before the move here is done, and must not take the entries along
            for id in ours() {
                if let Some(n) = t.get_mut(id) {
                    n.unacked.get_or_insert(0);
                }
            }
            root
        };
        // a held truncate must not recreate a file at the old path
        for m in items.iter().filter(|m| m.staging.is_some()) {
            self.core.drop_deferred(m.id);
        }
        let mut left = Vec::new();
        for m in items.iter().rev().filter(|m| !m.local) {
            if let Ok(p) = under(mv.from, &m.rel) {
                self.unhost(&p, m.expect, &m.meta, &mut left);
            }
        }
        if let Some((m, expect)) = root {
            self.unhost(mv.from, expect, &m, &mut left);
        }
        // the rename succeeds for the program though the host kept part of what it moved
        if !left.is_empty() {
            self.core.writer.lose();
        }
        let mut fx = vec![Effect::InvalInode(mv.src.0), Effect::InvalInode(mv.dst.0)];
        {
            let mut t = self.core.tw();
            for id in ours() {
                let Some(n) = t.get_mut(id) else { continue };
                n.domain = GDomain::Local;
                t.end_copy(id, &mut fx);
                let Some(n) = t.get_mut(id) else { continue };
                (n.unacked, n.word, n.page) = (None, None, None);
                if *n.open.get_mut() == 0
                    && let Some(v) = n.read_ver.take()
                {
                    fx.push(Effect::Unpin(v.hash));
                }
                if n.vis == Vis::PendingDelete {
                    n.vis = Vis::Live;
                    fx.push(Effect::InvalEntry(n.parent, n.name.clone()));
                }
                // what it holds is what was copied, whatever became of the entries here
                t.unload_local(id);
                fx.push(Effect::InvalInode(id));
            }
            if !t.relink(mv.sid, mv.src, mv.dst.0, mv.dst.1.clone()) {
                t.unload_local(mv.dst.0);
                fx.push(Effect::InvalEntry(mv.dst.0, mv.dst.1));
            }
            for (p, m) in left.into_iter().rev() {
                restore_left(&mut t, &p, m, &mut fx);
            }
        }
        self.core.kick(fx);
        Ok(())
    }

    fn commit_moved(
        &self,
        from: &RelPath,
        to: &RelPath,
        m: &Moved,
        bytes: &mut u64,
    ) -> Result<(RelPath, Meta), Errno> {
        let src = under(from, &m.rel)?;
        let dst = under(to, &m.rel)?;
        let meta = match m.meta.kind {
            Kind::Dir => self.core.writer.mkdir(&dst, m.meta.perm).map_err(en)?,
            Kind::Symlink => {
                let target = self.core.read_local_link(&src).ok_or(Errno::EIO)?;
                if !target.stays_within(&dst) {
                    return Err(Errno::EXDEV);
                }
                let mut meta = self.core.writer.symlink(&dst, &target).map_err(en)?;
                meta.link.get_or_insert(target);
                meta
            }
            Kind::File => {
                let fd = sys::open_beneath(self.core.overlay.as_fd(), &src, OFlags::RDONLY)
                    .map_err(|e| eio(&e))?;
                let st = fsops::stat_fd(fd.as_fd()).map_err(Errno::from_i32)?;
                *bytes = bytes.saturating_add(st.size);
                if *bytes > MOVE_BYTES {
                    return Err(Errno::EXDEV);
                }
                let perm = (st.mode & 0o7777) as u16;
                self.core
                    .writer
                    .rename(RenameReq {
                        from: &dst,
                        to: &dst,
                        from_expect: Expect::Absent,
                        to_expect: Expect::Absent,
                        staging: None,
                        local: Some((fd.as_fd(), perm)),
                        discard: false,
                        meta: None,
                        over: None,
                        inside: None,
                        made: &[],
                    })
                    .map_err(|e| en(e.errno))?
                    .meta
            }
        };
        Ok((dst, meta))
    }

    // an overlay directory renamed onto a synced name: its entries reach the host as new files
    fn move_in(&self, mv: Move<'_>) -> Result<(), Errno> {
        // an open overlay file would keep writing the inode left behind
        let items = self.scan_settled(mv.sid, |m| m.open && m.meta.kind == Kind::File)?;
        let mut doms: Vec<GDomain> = Vec::with_capacity(items.len());
        {
            let rules = self.core.rules();
            for m in &items {
                let up =
                    m.up.and_then(|i| doms.get(i).copied())
                        .unwrap_or(GDomain::Synced);
                let dest = under(mv.to, &m.rel)?;
                let class = rules.classify(&dest, m.meta.kind == Kind::Dir);
                let d = domain_for_new(up, class).map_err(|_| Errno::EXDEV)?;
                // the host has no fifos or sockets
                if d == GDomain::Synced && m.special != Special::None {
                    return Err(Errno::EXDEV);
                }
                doms.push(d);
            }
        }
        if mv.replaces.is_some() {
            match self.core.writer.remove(mv.to, Expect::Dir, None) {
                Ok(_) => {}
                Err(e) if !e.refused && e.errno == libc::ENOENT => {}
                Err(e) => return Err(en(e.errno)),
            }
        }
        let root = self.core.writer.mkdir(mv.to, mv.perm).map_err(en)?;
        let mut metas: Vec<Option<Meta>> = Vec::with_capacity(items.len());
        let mut done: Vec<(RelPath, Meta)> = Vec::new();
        let mut bytes = 0u64;
        let mut res = Ok(());
        for (m, d) in items.iter().zip(&doms) {
            if *d != GDomain::Synced {
                metas.push(None);
                continue;
            }
            match self.commit_moved(mv.from, mv.to, m, &mut bytes) {
                Ok((p, meta)) => {
                    done.push((p, meta.clone()));
                    metas.push(Some(meta));
                }
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        let (fdir, fname) = mv.from.split_last().ok_or(Errno::EBUSY)?;
        let (tdir, tname) = mv.to.split_last().ok_or(Errno::EINVAL)?;
        // the overlay entries move to the new path, where the ignored ones stay as its guest-only part
        let dd = res.and_then(|()| {
            let sd = self.core.overlay_dir(fdir, false).map_err(|e| eio(&e))?;
            let dd = self.core.overlay_dir(tdir, true).map_err(|e| eio(&e))?;
            crate::sys::fs::renameat(&sd, fname, &dd, tname).map_err(erx)?;
            Ok(dd)
        });
        let dd = match dd {
            Ok(dd) => dd,
            Err(e) => {
                for (p, m) in done.iter().rev() {
                    let _ = self.core.writer.remove(p, expect_of(m), Some(m));
                }
                let _ = self.core.writer.remove(mv.to, Expect::Dir, None);
                return Err(e);
            }
        };
        for (m, d) in items.iter().zip(&doms).rev() {
            if *d != GDomain::Synced {
                continue;
            }
            if let Ok(p) = under(mv.to, &m.rel)
                && let Some((pd, nm)) = p.split_last()
                && let Ok(fd) = self.core.overlay_dir(pd, false)
            {
                let fl = if m.meta.kind == Kind::Dir {
                    AtFlags::REMOVEDIR
                } else {
                    AtFlags::empty()
                };
                let _ = crate::sys::fs::unlinkat(&fd, nm, fl);
            }
        }
        let _ = crate::sys::fs::unlinkat(&dd, tname, AtFlags::REMOVEDIR);
        let mut fx = vec![Effect::InvalInode(mv.src.0), Effect::InvalInode(mv.dst.0)];
        {
            let mut t = self.core.tw();
            if !t.relink(mv.sid, mv.src, mv.dst.0, mv.dst.1) {
                drop(t);
                self.core.kick(fx);
                return Err(Errno::ENOENT);
            }
            let moved = items.iter().zip(metas).map(|(m, meta)| (m.id, meta));
            for (id, meta) in std::iter::once((mv.sid, Some(root))).chain(moved) {
                let Some(meta) = meta else { continue };
                if let Some(n) = t.get_mut(id) {
                    n.domain = domain_of(&meta);
                    n.read_ver = meta.version();
                    n.answered(meta);
                }
                fx.push(Effect::InvalInode(id));
            }
        }
        self.core.kick(fx);
        Ok(())
    }

    // renameat2(RENAME_EXCHANGE) swaps two overlay names in place; the host has no such operation
    #[cfg(unix)]
    fn do_exchange(
        &self,
        parent: NodeId,
        name: &str,
        newparent: NodeId,
        newname: &Name,
    ) -> Result<(), Errno> {
        let nm = Name::new(name).map_err(|_| Errno::ENOENT)?;
        self.core.load_local(parent);
        self.core.load_local(newparent);
        let (a, b, from, to) = {
            let t = self.core.t();
            let (a, na) = t.named(parent, name).ok_or(Errno::ENOENT)?;
            let (b, nb) = t.named(newparent, newname.as_str()).ok_or(Errno::ENOENT)?;
            if na.domain != GDomain::Local || nb.domain != GDomain::Local {
                return Err(Errno::EINVAL);
            }
            if a == b {
                return Ok(());
            }
            (
                a,
                b,
                name_path(&t, a, na, parent, name).ok_or(Errno::ENOENT)?,
                name_path(&t, b, nb, newparent, newname.as_str()).ok_or(Errno::ENOENT)?,
            )
        };
        let (fdir, fname) = from.split_last().ok_or(Errno::EBUSY)?;
        let (tdir, tname) = to.split_last().ok_or(Errno::EBUSY)?;
        let sd = self.core.overlay_dir(fdir, false).map_err(|e| eio(&e))?;
        let dd = self.core.overlay_dir(tdir, false).map_err(|e| eio(&e))?;
        let xchg = crate::sys::fs::RenameFlags::EXCHANGE;
        let _moving = self.core.names_move();
        crate::sys::fs::renameat_with(&sd, fname, &dd, tname, xchg).map_err(erx)?;
        if !self
            .core
            .tw()
            .exchange((a, parent, &nm), (b, newparent, newname))
        {
            let _ = crate::sys::fs::renameat_with(&sd, fname, &dd, tname, xchg);
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    // the host index has no hard links, so a synced link is an independent copy
    fn do_link(&self, id: NodeId, newparent: NodeId, newname: &OsStr) -> Result<NodeId, Errno> {
        self.core.ready_rules();
        let name = name_of(newname)?;
        let (sdom, kind, src) = {
            let t = self.core.t();
            let n = t.get(id).ok_or(Errno::ENOENT)?;
            if n.is_dir() {
                return Err(Errno::EPERM);
            }
            (n.domain, n.meta.kind, t.rel_path(id).ok_or(Errno::ENOENT)?)
        };
        let (dom, path) = self.prep_new(newparent, &name, false)?;
        match (sdom, dom) {
            (GDomain::Local, GDomain::Local) => {
                let (sdir, sname) = src.split_last().ok_or(Errno::EINVAL)?;
                let (ddir, dname) = path.split_last().ok_or(Errno::EINVAL)?;
                let sd = self.core.overlay_dir(sdir, false).map_err(|e| eio(&e))?;
                let dd = self.core.overlay_dir(ddir, true).map_err(|e| eio(&e))?;
                sys::link_at(sd.as_fd(), sname, dd.as_fd(), dname).map_err(|e| eio(&e))?;
                let mut t = self.core.tw();
                if !t.add_link(id, newparent, name) {
                    drop(t);
                    let _ = crate::sys::fs::unlinkat(&dd, dname, AtFlags::empty());
                    return Err(Errno::ENOENT);
                }
                t.add_lookup(id);
                Ok(id)
            }
            (GDomain::Synced | GDomain::GitRo, GDomain::Synced) if kind == Kind::Symlink => {
                let link = self.core.t().get(id).and_then(|n| n.meta.link.clone());
                let target = link.ok_or(Errno::EIO)?;
                if !target.stays_within(&path) {
                    return Err(Errno::EPERM);
                }
                let mut m = self.core.writer.symlink(&path, &target).map_err(en)?;
                m.link.get_or_insert(target);
                self.insert_new(newparent, &name, m, GDomain::Synced)
            }
            (GDomain::Synced | GDomain::GitRo, GDomain::Synced) => {
                self.link_copy(id, newparent, &name)
            }
            _ => Err(Errno::EXDEV),
        }
    }

    fn link_copy(&self, id: NodeId, newparent: NodeId, name: &Name) -> Result<NodeId, Errno> {
        let (path, meta, staging) = {
            let t = self.core.t();
            let n = t.get(id).ok_or(Errno::ENOENT)?;
            (
                t.rel_path(id).ok_or(Errno::ENOENT)?,
                n.meta.clone(),
                n.staging,
            )
        };
        let staged = staging.and_then(|s| self.core.writer.staging_fd(s));
        let held = match (&staged, meta.version()) {
            (None, None) => self.core.version_or_new(id, Instant::now() + WAIT)?,
            (_, v) => v,
        };
        let blob = match (&staged, held) {
            (None, Some(v)) if v.size > 0 => {
                let deadline = Instant::now() + WAIT + Duration::from_millis(v.size >> 12);
                let b = self
                    .core
                    .cache
                    .fetch_whole(&v.hash, &path, v.size, deadline);
                Some(b.map_err(en)?)
            }
            _ => None,
        };
        let (nid, src) = self.new_file(newparent, name, meta.perm)?;
        let from = staged
            .as_deref()
            .map(|f| f.as_fd())
            .or_else(|| blob.as_ref().map(|b| b.fd()));
        let (sid, copied) = match &src {
            Src::Staged { id: sid, fd } => {
                (Some(*sid), from.map(|f| sys::clone_or_copy(f, fd.as_fd())))
            }
            Src::Local { fd } => (None, from.map(|f| sys::clone_or_copy(f, fd.as_fd()))),
            _ => (None, None),
        };
        let mut r = copied.unwrap_or(Ok(())).map_err(|e| eio(&e));
        if let Some(sid) = sid {
            let f = r.and_then(|()| self.core.finish(nid, self.core.writer.flush(sid, false)));
            let rel = self
                .core
                .writer
                .release(sid)
                .map_or(Ok(()), |x| self.core.finish(nid, x));
            self.core.drop_staging(nid, sid);
            r = f.and(rel);
        }
        drop(src);
        self.core.drop_open(nid);
        if r.is_err() {
            let _ = self.do_unlink(newparent, OsStr::new(name.as_str()), false);
        }
        r.map(|()| nid)
    }

    // an unlinked file lives on in its open handles, so the kernel's size and time updates land on that copy
    #[allow(clippy::too_many_arguments)]
    fn setattr_unlinked(
        &self,
        id: NodeId,
        staging: Option<u32>,
        handle: Option<Arc<Handle>>,
        mode: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
    ) -> Result<(), Errno> {
        if size.is_some_and(|sz| sz > FILE_MAX) {
            return Err(Errno::EFBIG);
        }
        let open = handle.filter(|h| h.node == id).or_else(|| {
            lock(&self.handles)
                .values()
                .find(|h| h.node == id && matches!(h.src, Src::Local { .. }))
                .cloned()
        });
        let staged = match open.as_deref().map(|h| &h.src) {
            Some(Src::Staged { fd, .. }) => Some(fd.clone()),
            _ => staging.and_then(|s| self.core.writer.staging_fd(s)),
        };
        let how = size.map_or(OFlags::RDONLY, |_| OFlags::WRONLY);
        let last = self.core.open_last(id, how);
        let fd = match (&staged, open.as_deref().map(|h| &h.src)) {
            (Some(fd), _) => fd.as_fd(),
            (None, Some(Src::Local { fd })) => fd.as_fd(),
            _ if let Some(fd) = &last => fd.as_fd(),
            // the kernel flushes its times to an inode it unlinks and keeps a refusal as a writeback error
            _ if size.is_none() && mode.is_none() => {
                // a program's date is meant for what has the name by now
                let by_name = !cfg!(target_os = "linux") || atime.is_some();
                if by_name && self.core.t().was_replaced(id) {
                    return Err(Errno::ENOENT);
                }
                let mut t = self.core.tw();
                let n = t
                    .get_mut(id)
                    .filter(|n| !n.attached())
                    .ok_or(Errno::ENOENT)?;
                if let Some(m) = mtime {
                    n.meta.mtime_ns = match m {
                        TimeOrNow::SpecificTime(s) => ns_of(s),
                        TimeOrNow::Now => now_ns(),
                    };
                }
                return Ok(());
            }
            _ => return Err(Errno::ENOENT),
        };
        if let Some(sz) = size {
            crate::sys::fs::ftruncate(fd, sz).map_err(erx)?;
        }
        if let Some(m) = mode {
            crate::sys::fs::fchmod(fd, Mode::from_bits_truncate((m & 0o7777) as _)).map_err(erx)?;
        }
        if atime.is_some() || mtime.is_some() {
            let ts = Timestamps {
                last_access: timespec(atime),
                last_modification: timespec(mtime),
            };
            crate::sys::fs::futimens(fd, &ts).map_err(erx)?;
        }
        Ok(())
    }

    // counted before it is queued, as its answer may come at once
    fn queue_attr(&self, id: NodeId, queue: impl FnOnce(Was) -> Attr) -> Attr {
        let Some((born, was)) = self.core.tw().get_mut(id).map(|n| {
            n.attrs += 1;
            (n.r#gen, n.was())
        }) else {
            return Attr::Sync;
        };
        let how = queue(was);
        if how != Attr::Queued {
            self.core.not_sent((id, born));
        }
        how
    }

    // the file a change made by name is for: another can have taken the name since that was looked up. linux walks the
    // path again by itself
    fn meant(&self, id: NodeId) -> NodeId {
        let now = {
            let t = self.core.t();
            let keeps = |n: &GNode| n.attached() || n.staging.is_some();
            if cfg!(target_os = "linux") || t.get(id).is_none_or(keeps) {
                return id;
            }
            t.taken_by(id).filter(|&n| t.rel_path(n).is_some())
        };
        let Some(now) = now else { return id };
        // whoever has the old one open to write to it means that
        let own = |h: &Arc<Handle>| {
            h.node == id && matches!(h.src, Src::Local { .. } | Src::Staged { .. })
        };
        if lock(&self.handles).values().any(own) {
            return id;
        }
        #[cfg(target_os = "macos")]
        self.core.kept_name(id);
        now
    }

    fn set_meant(
        &self,
        id: NodeId,
        set: impl Fn(&Served, NodeId) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let mut at = self.meant(id);
        for _ in 0..LOOK_TRIES {
            match set(self, at) {
                Err(Errno::ENOENT) if self.meant(id) != at => at = self.meant(id),
                r => return r,
            }
        }
        Err(Errno::ENOENT)
    }

    #[allow(clippy::too_many_arguments)]
    fn do_setattr(
        &self,
        id: NodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        fh: Option<FileHandle>,
    ) -> Result<(), Errno> {
        self.core.ready_rules();
        // a truncate by path lands on the staged copy or after its commit, never in between
        let _turn = self.core.stage_turn(id);
        let (domain, kind, meta, mut staging, path, born, made) = {
            let t = self.core.t();
            let n = t.get(id).ok_or(Errno::ENOENT)?;
            (
                n.domain,
                n.meta.kind,
                n.meta.clone(),
                n.staging,
                t.rel_path(id),
                n.r#gen,
                n.unacked,
            )
        };
        let unacked = made.is_some();
        // the ticket of its creation, once the push has said which
        let made = made.filter(|&t| t != 0);
        let changes = mode.is_some() || size.is_some() || mtime.is_some();
        // the kernel's own time of a file that is written to or cut is nobody's to keep
        let own = mode.is_none() && atime.is_none();
        let timed = mtime.is_some() && !(own && (staging.is_some() || size.is_some()));
        if (mode.is_some() || timed)
            && let Some(n) = self.core.tw().get_mut(id)
        {
            n.sets.0 = n.sets.0.wrapping_add(u32::from(mode.is_some()));
            n.sets.1 = n.sets.1.wrapping_add(u32::from(timed));
        }
        let path = match path {
            Some(p) => p,
            None if !changes => return Ok(()),
            None => {
                let h = fh.and_then(|f| self.handle(f.0));
                let r = self.setattr_unlinked(id, staging, h, mode, size, atime, mtime);
                // linux walks the path again for that, and finds what has the name by now
                let again = cfg!(target_os = "linux") && self.core.t().was_replaced(id);
                return r.map_err(|e| match e {
                    Errno::ENOENT if again => Errno::ESTALE,
                    e => e,
                });
            }
        };
        if size.is_some() && self.core.writer.take_refused_name(&path) {
            return Err(en(REFUSED));
        }
        let handle = fh.and_then(|f| self.handle(f.0));
        let how = if changes {
            self.core.git_busy(domain)?;
            self.core.change_domain(domain)
        } else {
            domain
        };
        match how {
            GDomain::GitRo if changes => Err(Errno::EROFS),
            GDomain::GitRo => Ok(()),
            GDomain::Local => {
                let _still = self.core.names_stand();
                let Some(path) = self.core.t().rel_path(id) else {
                    return self.setattr_unlinked(id, staging, handle, mode, size, atime, mtime);
                };
                let (dir, name) = path.split_last().ok_or(Errno::EINVAL)?;
                let d = self.core.overlay_dir(dir, false).map_err(|e| eio(&e))?;
                if uid.is_some() || gid.is_some() {
                    fsops::chown_at(d.as_fd(), name, uid, gid).map_err(en)?;
                }
                if let Some(m) = mode {
                    if kind == Kind::Symlink {
                        return Err(Errno::EOPNOTSUPP);
                    }
                    fsops::chmod_at(d.as_fd(), name, m).map_err(en)?;
                }
                if let Some(sz) = size {
                    match handle.as_deref().map(|h| &h.src) {
                        Some(Src::Local { fd }) => {
                            crate::sys::fs::ftruncate(fd, sz).map_err(erx)?
                        }
                        _ => {
                            let fd =
                                sys::open_beneath(self.core.overlay.as_fd(), &path, OFlags::WRONLY)
                                    .map_err(|e| eio(&e))?;
                            crate::sys::fs::ftruncate(&fd, sz).map_err(erx)?;
                        }
                    }
                }
                if atime.is_some() || mtime.is_some() {
                    let ts = Timestamps {
                        last_access: timespec(atime),
                        last_modification: timespec(mtime),
                    };
                    crate::sys::fs::utimensat(&d, name, &ts, AtFlags::SYMLINK_NOFOLLOW)
                        .map_err(erx)?;
                }
                self.core.refresh_local(id)
            }
            GDomain::Synced => {
                if let Some(sz) = size {
                    if sz > FILE_MAX {
                        return Err(Errno::EFBIG);
                    }
                    if kind != Kind::File {
                        return Err(Errno::EISDIR);
                    }
                    let fd = match handle.as_deref().map(|h| &h.src) {
                        Some(Src::Staged { fd, .. }) => Some(fd.clone()),
                        _ => staging.and_then(|s| self.core.writer.staging_fd(s)),
                    };
                    match fd {
                        Some(fd) => crate::sys::fs::ftruncate(&*fd, sz).map_err(erx)?,
                        // held locally and folded into the commit of the write that follows
                        None if sz == 0 => {
                            let o = OpenW {
                                path: &path,
                                base: self.base_of(id, &meta)?,
                                perm: meta.perm,
                                trunc: true,
                                staging: None,
                                over: self.core.t().get(id).and_then(|n| n.over),
                            };
                            let (sid, _) = self.core.writer.open_for_write(o).map_err(en)?;
                            self.core.writer.bind(sid, id);
                            self.core.writer.defer(sid);
                            if let Some(n) = self.core.tw().get_mut(id) {
                                n.staging = Some(sid);
                                n.page = None;
                            }
                            self.hold_truncate(id, sid);
                            staging = Some(sid);
                        }
                        None => {
                            let o = OpenW {
                                path: &path,
                                base: self.base_of(id, &meta)?,
                                perm: meta.perm,
                                trunc: false,
                                staging: None,
                                over: self.core.t().get(id).and_then(|n| n.over),
                            };
                            let (sid, fd) = self.core.writer.open_for_write(o).map_err(en)?;
                            // what the kernel has of it is no version of the host's
                            if let Some(n) = self.core.tw().get_mut(id) {
                                n.page = None;
                            }
                            let t = crate::sys::fs::ftruncate(&*fd, sz).map_err(erx);
                            // the kernel never took what was refused
                            let done = |r: Result<Flushed, Refusal>| {
                                let r = r.map_err(|e| Refusal { own: None, ..e });
                                self.core.finish(id, r)
                            };
                            let f = t.and_then(|()| done(self.core.writer.flush(sid, false)));
                            let r = self.core.writer.release(sid).map_or(Ok(()), done);
                            f.and(r)?;
                        }
                    }
                }
                // writeback flushes carry the kernel's own mtime alone; utimensat sets atime with it
                let mtime = mtime.filter(|_| !(own && staging.is_some()));
                // symlinks have no mode of their own; lutimes reaches the host like any other mtime
                if kind == Kind::Symlink {
                    if mode.is_some() {
                        return Err(Errno::EOPNOTSUPP);
                    }
                    let Some(t) = mtime else { return Ok(()) };
                    let mt = match t {
                        TimeOrNow::SpecificTime(s) => ns_of(s),
                        TimeOrNow::Now => now_ns(),
                    };
                    // a link the host has not answered for is queued behind its mk, and nobody waits
                    let queue = |was| {
                        let set = AttrSet {
                            expect: Expect::Any,
                            perm: None,
                            mtime_ns: Some(mt),
                            was,
                        };
                        self.core
                            .writer
                            .attr_async(&path, set, (id, born), made, meta.link.as_ref())
                            .map_or(Attr::Sync, |_| Attr::Queued)
                    };
                    if unacked && self.queue_attr(id, queue) == Attr::Queued {
                        return self.core.note_attr(id, None, None, Some(mt));
                    }
                    let known = {
                        let t = self.core.t();
                        t.get(id).map(|n| (n.latest().1, n.meta.clone()))
                    };
                    let (ver, shown) = known.ok_or(Errno::ENOENT)?;
                    let writer = &self.core.writer;
                    let m = match writer.setattr(&path, Expect::Any, Some(&shown), None, Some(mt)) {
                        Ok(m) => m,
                        Err(e) if e.refused => return self.core.finish(id, Err(e)),
                        Err(e) => return Err(en(e.errno)),
                    };
                    self.core.attrs_set(id, ver, &m, false);
                    return Ok(());
                }
                if mode.is_some() || mtime.is_some() {
                    let perm = mode.map(|m| (m & 0o7777) as u16);
                    let mt = mtime.map(|t| match t {
                        TimeOrNow::SpecificTime(s) => ns_of(s),
                        TimeOrNow::Now => now_ns(),
                    });
                    // queued behind its own creation or folded into its commit, so nobody waits
                    let early = |was| {
                        let set = AttrSet {
                            expect: Expect::Dir,
                            perm,
                            mtime_ns: mt,
                            was,
                        };
                        match kind {
                            Kind::Dir if unacked => self
                                .core
                                .writer
                                .attr_async(&path, set, (id, born), made, None)
                                .map_or(Attr::Sync, |_| Attr::Queued),
                            // a size change in the same call has moved the staging copy past what any commit carries
                            Kind::File if size.is_none() => staging.map_or(Attr::Sync, |sid| {
                                self.core.writer.attr_new(sid, (id, born), set)
                            }),
                            _ => Attr::Sync,
                        }
                    };
                    let mut how = self.queue_attr(id, early);
                    // the host must hold the content first, or a new file is not there to change
                    if how == Attr::Sync
                        && let Some(sid) = staging
                    {
                        self.core.place(id, sid);
                        self.core.finish(id, self.core.writer.flush_ordered(sid))?;
                        // content that joined the queue takes the change with it
                        how = self.queue_attr(id, early);
                    }
                    if how != Attr::Sync {
                        return self.core.note_attr(id, staging, perm, mt);
                    }
                    // a size change above has committed a newer version than the one read on entry
                    let (expect, ver, shown) = {
                        let t = self.core.t();
                        let n = t.get(id).ok_or(Errno::ENOENT)?;
                        let expect = attr_expect(n, t.index_id());
                        (expect, n.latest().1, n.there().0.clone())
                    };
                    match self
                        .core
                        .writer
                        .setattr(&path, expect, Some(&shown), perm, mt)
                    {
                        Ok(m) => {
                            self.core.attrs_set(id, ver, &m, true);
                            // an open file reports its staging copy's mtime, so that copy takes the new one
                            if mtime.is_some()
                                && let Some(fd) =
                                    staging.and_then(|s| self.core.writer.staging_fd(s))
                            {
                                let ts = Timestamps {
                                    last_access: timespec(None),
                                    last_modification: timespec(Some(TimeOrNow::SpecificTime(
                                        systime(m.mtime_ns),
                                    ))),
                                };
                                crate::sys::fs::futimens(&*fd, &ts).map_err(erx)?;
                            }
                        }
                        // a newer host save supersedes a time-only change; a refusal would stick to the inode as a writeback error
                        Err(e) if e.refused && size.is_none() && mode.is_none() => {
                            let _ = self.core.finish(id, Err(e));
                        }
                        Err(e) => return self.core.finish(id, Err(e)),
                    }
                }
                Ok(())
            }
        }
    }
}

impl Filesystem for GuestFs {
    fn init(&mut self, _req: &Request, cfg: &mut KernelConfig) -> io::Result<()> {
        let fs = Arc::get_mut(&mut self.0).ok_or(io::ErrorKind::ResourceBusy)?;
        let caps = cfg.capabilities();
        #[cfg(target_os = "linux")]
        let base = InitFlags::FUSE_ASYNC_READ
            | InitFlags::FUSE_PARALLEL_DIROPS
            | InitFlags::FUSE_DO_READDIRPLUS
            | InitFlags::FUSE_CACHE_SYMLINKS
            | InitFlags::FUSE_ATOMIC_O_TRUNC
            | InitFlags::FUSE_MAX_PAGES
            | InitFlags::FUSE_EXPLICIT_INVAL_DATA;
        // winfsp negotiates no fuse capabilities
        #[cfg(windows)]
        let base = InitFlags::empty();
        // flags that change how the kernel invalidates data or symlinks stay off where no notification is guaranteed
        #[cfg(target_os = "macos")]
        let base = InitFlags::FUSE_ASYNC_READ
            | InitFlags::FUSE_PARALLEL_DIROPS
            | InitFlags::FUSE_DO_READDIRPLUS
            | InitFlags::FUSE_ATOMIC_O_TRUNC;
        let _ = cfg.add_capabilities(base & caps);
        // passthrough and writeback cache are mutually exclusive in the kernel
        #[cfg(target_os = "linux")]
        {
            fs.pass = caps.contains(InitFlags::FUSE_PASSTHROUGH)
                && has_cap_sys_admin()
                && cfg.set_max_stack_depth(1).is_ok()
                && cfg.add_capabilities(InitFlags::FUSE_PASSTHROUGH).is_ok();
        }
        #[cfg(target_os = "linux")]
        let wb = !fs.pass
            && caps.contains(InitFlags::FUSE_WRITEBACK_CACHE)
            && cfg
                .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
                .is_ok();
        #[cfg(any(target_os = "macos", windows))]
        let wb = false;
        // without writeback cache a read-only handle never holds dirty pages
        fs.noflush = !wb;
        #[cfg(target_os = "linux")]
        {
            super::inject::SIZES_FROM_ATTRS.store(!wb, Relaxed);
            fs.no_opendir = caps.contains(InitFlags::FUSE_NO_OPENDIR_SUPPORT);
        }
        // sizes follow attribute replies only once the startup self-test has shown they do
        #[cfg(target_os = "macos")]
        super::inject::SIZES_FROM_ATTRS.store(false, Relaxed);
        // winfsp takes a file's size from every reply's file info
        #[cfg(windows)]
        super::inject::SIZES_FROM_ATTRS.store(true, Relaxed);
        fs.core.passthrough.store(fs.pass, Relaxed);
        let _ = cfg.set_max_write(IO_MAX).or_else(|n| cfg.set_max_write(n));
        let _ = cfg
            .set_max_readahead(IO_MAX)
            .or_else(|n| cfg.set_max_readahead(n));
        let _ = cfg.set_max_background(BACKGROUND_MAX);
        *lock(&self.core.served) = Arc::downgrade(&self.0);
        Ok(())
    }

    // held truncates reach the host before the link closes
    fn destroy(&mut self) {
        let held = lock(&self.hold).take();
        if let Some(Hold { tx, join }) = held {
            drop(tx);
            let _ = join.join();
        }
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.core.ctr.op(Op::Lookup);
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENOENT);
        };
        let inj = self.is_inj(req, Act::Lookup(parent.0, name.as_bytes()));
        if !inj {
            self.git_prime(parent.0, name);
        }
        let mut gone = false;
        for pass in 0..2 {
            {
                let still = self.core.names_stand();
                let t = self.core.t();
                #[cfg(target_os = "macos")]
                if !inj {
                    LOOKED.note(parent.0, name);
                }
                // announcements lag the tree, so no host change is seen before one applied with it (a git ref before its object)
                let found = t
                    .lookup_as(parent.0, name, inj)
                    .map(|(id, _)| id)
                    .or_else(|| t.pending_create(parent.0, name).filter(|_| !inj));
                #[cfg(target_os = "macos")]
                let found = self.over_again(&t, inj, parent.0, name).or(found);
                let found = found.filter(|&id| {
                    gone = !inj && t.get(id).is_some_and(|n| n.vis == Vis::PendingDelete);
                    !gone
                });
                if let Some(id) = found {
                    t.add_lookup(id);
                    if !inj {
                        t.found(parent.0, name);
                    }
                    #[cfg(target_os = "macos")]
                    coherence::PROBE.lookup(id);
                    if let Some(n) = t.get(id) {
                        let (ttl, attr, g) = (
                            ttl_of(n),
                            self.core.entry_attr(&t, id, n),
                            Generation(n.r#gen),
                        );
                        let git_dir = self.no_opendir && n.is_dir() && n.domain == GDomain::GitRo;
                        let now = t.stamp();
                        drop(t);
                        drop(still);
                        if git_dir {
                            self.kept.reach(id, now, || self.drop_listing(id));
                        }
                        return reply.entry(&ttl, &attr, g);
                    }
                }
                match t.get(parent.0) {
                    Some(p) if p.is_dir() => {}
                    Some(_) => return reply.error(Errno::ENOTDIR),
                    None => return reply.error(Errno::ENOENT),
                }
                if pass == 1 || t.local_loaded(parent.0) {
                    break;
                }
            }
            self.core.load_local(parent.0);
        }
        let neg = FileAttr {
            ino: INodeNo(0),
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0,
            nlink: 0,
            uid: self.core.uid,
            gid: self.core.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        };
        // an uncached miss: the injector's precedes its create, and a pending delete is still the injector's to find
        let in_git = self
            .core
            .t()
            .get(parent.0)
            .is_some_and(|p| p.domain == GDomain::GitRo);
        let ttl = if inj || gone || in_git {
            Duration::ZERO
        } else {
            synced_ttl()
        };
        reply.entry(&ttl, &neg, Generation(0));
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.core.ctr.op(Op::Forget);
        self.core.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        self.core.ctr.op(Op::Getattr);
        #[cfg(target_os = "macos")]
        coherence::PROBE.getattr(ino.0);
        match self.core.live_attr(ino.0) {
            Ok((a, ttl, _)) => self.attr_reply(ino.0, &ttl, &a, reply),
            // an unlinked overlay file is still reachable through a descriptor that stays open
            Err(e) => {
                let open = self.open_local_stat(ino.0, fh);
                match open.or_else(|| self.core.last_attr(ino.0)) {
                    Some((a, ttl)) => reply.attr(&ttl, &a),
                    None => reply.error(e),
                }
            }
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        self.core.ctr.op(Op::Setattr);
        let ours = fh.is_none_or(|f| f.0 == INJ_FH);
        let act = match (size, mode) {
            (Some(s), None) => Act::Truncate(ino.0, ours, s),
            (None, Some(m)) => Act::Chmod(ino.0, ours, m & 0o7777),
            _ => Act::Truncate(ino.0, false, 0),
        };
        #[cfg(any(target_os = "linux", windows))]
        let inj = self.is_inj(req, act);
        // the self-test's truncate is answered as an injected one: the reply, not a truncate, sets the size
        #[cfg(target_os = "macos")]
        let inj = self.is_inj(req, act) || coherence::PROBE.setattr(ino.0);
        if inj {
            // the size in the answer would take with it what a writer has only given the kernel yet
            if cfg!(target_os = "linux") && size.is_some() && self.core.owe(ino.0) {
                return reply.error(Errno::EBUSY);
            }
            if !self.core.is_dated(ino.0, atime, mtime) {
                return reply.error(Errno::EBUSY);
            }
            // another file took the name on the way here, and this one keeps its length
            #[cfg(target_os = "macos")]
            {
                let t = self.core.t();
                let gone = |t: &GTree| t.get(ino.0).is_some_and(|n| !n.attached());
                if size.is_some() && t.replaces() && gone(&t) {
                    return reply.error(Errno::ESTALE);
                }
            }
            #[cfg(unix)]
            self.reached(ino.0);
            return self.reply_attrs(ino.0, fh, mode, reply);
        }
        #[cfg(target_os = "macos")]
        {
            let at = self.core.t().get(ino.0).map(|n| (n.parent, n.name.clone()));
            let inj = self.core.inj.get();
            if inj
                .zip(at)
                .is_some_and(|(i, (p, n))| i.strayed(ino.0, (p, &n), size, mode))
            {
                return reply.error(Errno::ESTALE);
            }
        }
        let set = move |fs: &Served, id: NodeId| {
            let fh = fh.filter(|_| id == ino.0);
            fs.do_setattr(id, mode, uid, gid, size, atime, mtime, fh)
        };
        #[cfg(target_os = "macos")]
        if size.is_some() || mtime.is_some() {
            let writer = self.has_writer(ino.0);
            let mut left = Some((None, reply));
            if self.opens.may_change(ino.0, writer) {
                left = left.and_then(|(_, reply)| self.set_written(ino.0, fh, set, reply));
            }
            if let Some((done, reply)) = left {
                self.aside(move |fs, wait| {
                    let mut left = Some((done, reply));
                    if wait && done.is_none() {
                        fs.opens.await_change(ino.0, writer);
                        left = left.and_then(|(_, reply)| fs.set_written(ino.0, fh, set, reply));
                    }
                    if let Some((done, reply)) = left {
                        fs.set_held(ino.0, fh, done, set, wait, reply);
                    }
                });
            }
            return;
        }
        let set = move |fs: &Served| match fs.set_meant(ino.0, set) {
            Ok(_) => fs.reply_attrs(ino.0, fh, None, reply),
            Err(e) => reply.error(e),
        };
        if size.is_some() && self.core.appearing(ino.0) {
            return self.aside(move |fs, wait| {
                if wait {
                    fs.core.await_made(ino.0, Instant::now() + SHOW_LAG * 2);
                }
                set(fs);
            });
        }
        set(self);
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        self.core.ctr.op(Op::Other);
        let (domain, link, path) = {
            let t = self.core.t();
            let Some(n) = t.get(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            if n.meta.kind != Kind::Symlink {
                return reply.error(Errno::EINVAL);
            }
            (n.domain, n.meta.link.clone(), t.rel_path(ino.0))
        };
        let link = match (domain, link) {
            (GDomain::Local, _) => path.and_then(|p| self.core.read_local_link(&p)),
            (_, l) => l,
        };
        match link {
            Some(l) => reply.data(l.as_str().as_bytes()),
            None => reply.error(Errno::EIO),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        self.core.ctr.op(Op::Mutate);
        let special = fsops::special_of_mode(mode);
        if mode & S_IFMT != S_IFREG && special == Special::None {
            return reply.error(Errno::EPERM);
        }
        if self.is_inj(req, Act::Mknod(parent.0, name.as_encoded_bytes())) {
            return reply.error(Errno::EEXIST);
        }
        let name = match name_of(name) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let perm = (mode & !umask & 0o7777) as u16;
        if special != Special::None {
            return match self.new_special(parent.0, &name, special, perm) {
                Ok(id) => self.entry_reply(id, reply),
                Err(e) => reply.error(e),
            };
        }
        match self.make_node(parent.0, &name, perm) {
            Ok(id) => self.entry_reply(id, reply),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        self.core.ctr.op(Op::Mutate);
        let name = match name_of(name) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        if self.is_inj(req, Act::Mkdir(parent.0, name.as_str().as_bytes())) {
            let done = self.core.complete_create(parent.0, &name, Kind::Dir);
            return match done {
                Some(id) => self.entry_reply(id, reply),
                None => reply.error(Errno::EEXIST),
            };
        }
        let perm = (mode & !umask & 0o7777) as u16;
        match self.make_dir(parent.0, &name, perm) {
            Ok(id) => self.entry_reply(id, reply),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.core.ctr.op(Op::Mutate);
        #[cfg(target_os = "macos")]
        if self.drops(parent.0, name) {
            return reply.ok();
        }
        if self.is_inj(req, Act::Unlink(parent.0, name.as_encoded_bytes())) {
            let ok = name
                .to_str()
                .is_some_and(|n| self.core.tw().complete_delete(parent.0, n));
            #[cfg(target_os = "macos")]
            LOOKED.settle(parent.0, &name.to_string_lossy());
            return if ok {
                reply.ok()
            } else {
                reply.error(Errno::ENOENT)
            };
        }
        match self.do_unlink(parent.0, name, false) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.core.ctr.op(Op::Mutate);
        #[cfg(target_os = "macos")]
        if self.drops(parent.0, name) {
            return reply.ok();
        }
        if self.is_inj(req, Act::Rmdir(parent.0, name.as_encoded_bytes())) {
            let ok = name
                .to_str()
                .is_some_and(|n| self.core.tw().complete_delete(parent.0, n));
            #[cfg(target_os = "macos")]
            LOOKED.settle(parent.0, &name.to_string_lossy());
            return if ok {
                reply.ok()
            } else {
                reply.error(Errno::ENOENT)
            };
        }
        match self.do_unlink(parent.0, name, true) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        self.core.ctr.op(Op::Mutate);
        let name = match name_of(link_name) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        if self.is_inj(req, Act::Symlink(parent.0, name.as_str().as_bytes())) {
            let done = self.core.complete_create(parent.0, &name, Kind::Symlink);
            return match done {
                Some(id) => self.entry_reply(id, reply),
                None => reply.error(Errno::EEXIST),
            };
        }
        let r = target
            .to_str()
            .ok_or(Errno::EINVAL)
            .and_then(|t| self.make_link(parent.0, &name, t));
        match r {
            Ok(id) => self.entry_reply(id, reply),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Mutate);
        let act = Act::Rename(
            parent.0,
            name.as_encoded_bytes(),
            newparent.0,
            newname.as_encoded_bytes(),
        );
        if self.is_inj(req, act) {
            let ok = match (name.to_str(), newname.to_str()) {
                (Some(a), Some(b)) => self.core.tw().complete_move(parent.0, a, newparent.0, b),
                _ => false,
            };
            #[cfg(target_os = "macos")]
            for (p, n) in [(parent, name), (newparent, newname)] {
                LOOKED.settle(p.0, &n.to_string_lossy());
            }
            return if ok {
                reply.ok()
            } else {
                reply.error(Errno::EINVAL)
            };
        }
        match self.do_rename(parent.0, name, newparent.0, newname, flags) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        self.core.ctr.op(Op::Open);
        let reading = flags.acc_mode() == OpenAccMode::O_RDONLY;
        if self.is_inj(req, Act::Open(ino.0, !reading)) {
            #[cfg(unix)]
            self.reached(ino.0);
            self.core.t().note(ino.0);
            let nf = self.noflush(&Src::Empty);
            let live = self.backing(ino.0);
            lock(&self.inj_backing).clone_from(&live);
            return match live {
                // the kernel takes nothing else while the inode has a backing file
                Some(b) => reply.opened_passthrough(FileHandle(INJ_FH), nf, &b),
                None => reply.opened(FileHandle(INJ_FH), FopenFlags::FOPEN_DIRECT_IO | nf),
            };
        }
        let who = self.sent_back.asker(req.pid());
        // held until it is answered
        #[cfg(target_os = "macos")]
        let turn = {
            let ours = self.core.t().replaces();
            ours.then(|| self.opens.begin(ino.0, !reading))
        };
        #[cfg(target_os = "macos")]
        if turn.as_ref().is_some_and(|t| !t.may_go()) {
            return self.aside(move |fs, wait| {
                if let Some(t) = turn.filter(|_| wait) {
                    t.wait();
                    fs.open_waiting(ino.0, flags, who, reply);
                } else {
                    fs.try_open(ino.0, flags, &who, reply, true);
                }
            });
        }
        if let Some(reply) = self.try_open(ino.0, flags, &who, reply, !PARKS) {
            self.aside(move |fs, wait| {
                #[cfg(target_os = "macos")]
                let _turn = turn;
                if wait {
                    fs.open_waiting(ino.0, flags, who, reply);
                } else {
                    fs.try_open(ino.0, flags, &who, reply, true);
                }
            });
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.core.ctr.op(Op::Read);
        let want = size.min(IO_MAX) as usize;
        let Some(h) = self.handle(fh.0) else {
            if cfg!(target_os = "macos") && fh.0 == INJ_FH {
                return self.read_shared(ino.0, offset, want, reply);
            }
            return reply.error(Errno::EBADF);
        };
        #[cfg(unix)]
        if let Some(fd) = self.being_saved(&h) {
            return read_into(
                want,
                |b| crate::sys::fs::pread(&*fd, b, offset).map_err(erx),
                reply,
            );
        }
        if let Some((cur, path)) = self.moved_on(&h) {
            let cur = match cur {
                Some(v) => Some(v),
                None => match self.core.version_or_new(h.node, Instant::now() + WAIT) {
                    Ok(v) => v,
                    Err(e) => return reply.error(e),
                },
            };
            return match cur {
                Some(v) => self.read_version(h.node, v, &path, offset, want, reply, None),
                None => reply.data(&[]),
            };
        }
        match &h.src {
            Src::Blob {
                path,
                ver,
                blob,
                swap,
                ..
            } => {
                // only a direct read from the start has no size or earlier bytes to disagree with
                let sw =
                    (matches!(h.io, Io::Direct | Io::Beside(_)) && offset == 0).then_some(swap);
                let swapped = lock(swap).as_deref().cloned();
                if let Some((v, p)) = swapped {
                    return self.read_version(h.node, v, &p, offset, want, reply, sw);
                }
                if offset >= ver.size {
                    return reply.data(&[]);
                }
                let len = (ver.size - offset).min(want as u64) as usize;
                let fetched;
                let r: &BlobRef = match blob.get() {
                    Some(b) => b,
                    None => {
                        let deadline =
                            Instant::now() + WAIT + Duration::from_millis(ver.size >> 12);
                        let c = &self.core.ctr.inflight;
                        c.fetch_add(1, Relaxed);
                        let res = self
                            .core
                            .cache
                            .fetch_at(&ver.hash, path, ver.size, offset, len as u32, deadline);
                        c.fetch_sub(1, Relaxed);
                        match res {
                            Ok(b) => {
                                if b.is_complete() {
                                    self.core.cache.note_open(&ver.hash);
                                    let _ = blob.set(b.clone());
                                }
                                fetched = b;
                                &fetched
                            }
                            Err(e @ (crate::sys::errno::ESTALE | libc::EIO)) => {
                                return self
                                    .read_newer(h.node, *ver, path, offset, want, e, reply, sw);
                            }
                            Err(e) => return reply.error(en(e)),
                        }
                    }
                };
                serve_blob(r, offset, len, reply);
            }
            Src::Staged { fd, .. } | Src::Joined { fd, .. } => read_into(
                want,
                |dst| pread_full(fd.as_fd(), dst, offset).map_err(|e| eio(&e)),
                reply,
            ),
            Src::Local { fd } => read_into(
                want,
                |dst| pread_full(fd.as_fd(), dst, offset).map_err(|e| eio(&e)),
                reply,
            ),
            Src::Empty => reply.data(&[]),
            Src::Dir(_) => reply.error(Errno::EISDIR),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        self.core.ctr.op(Op::Write);
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|e| e > FILE_MAX)
        {
            return reply.error(Errno::EFBIG);
        }
        let h = self.handle(fh.0);
        if h.is_none() && !(cfg!(target_os = "linux") && fh.0 == INJ_FH) {
            return reply.error(Errno::EBADF);
        }
        // a commit that failed after the last close leaves its error for the next write on the node
        if let Some(h) = &h
            && let Err(e) = self.core.take_werr(h.node)
        {
            return reply.error(e);
        }
        self.loosen(ino.0);
        let own = h
            .as_ref()
            .is_some_and(|h| matches!(h.src, Src::Local { .. }));
        let _writing = (!own).then(|| self.core.writer.writing());
        let r = match h.as_ref().map(|h| &h.src) {
            Some(Src::Staged { fd, .. }) => pwrite_all(fd.as_fd(), data, offset),
            Some(Src::Local { fd }) => pwrite_all(fd.as_fd(), data, offset),
            // writeback cache may flush pages through any handle of the inode, the injector's too
            _ => match self.node_staging_fd(ino.0) {
                Some(fd) => pwrite_all(fd.as_fd(), data, offset),
                None => return reply.error(Errno::EBADF),
            },
        };
        match r {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(eio(&e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Flush);
        let Some(h) = self.handle(fh.0) else {
            return reply.ok();
        };
        let done = move |r| match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        };
        #[cfg(target_os = "macos")]
        if Served::written(&h) && self.core.t().replaces() {
            let dates = self.core.inj.get().and_then(|i| i.dates());
            if let (Src::Local { .. }, Some(dates)) = (&h.src, dates) {
                let fs = self.0.clone();
                return dates.ask(Box::new(move |root| {
                    let has = root.and_then(|root| Served::closed_with(&fs.core, &h, root));
                    if let Src::Local { fd } = &h.src {
                        fs.keep_date(h.node, fd, has);
                    }
                    done(fs.flushed(&h, None));
                }));
            }
            return self.aside(move |fs, wait| {
                done(match wait {
                    true => fs.close_written(&h),
                    false => fs.flushed(&h, None),
                });
            });
        }
        done(self.flushed(&h, None))
    }

    fn release(
        &self,
        _req: &Request,
        #[cfg_attr(not(target_os = "macos"), expect(unused_variables))] ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Release);
        let Some(h) = lock(&self.handles).remove(&fh.0) else {
            if fh.0 == INJ_FH {
                *lock(&self.inj_backing) = None;
            }
            return reply.ok();
        };
        #[cfg(target_os = "macos")]
        self.opens.closed(ino.0, h.writes());
        if let Src::Staged { id, .. } = &h.src {
            self.let_go_staged(h.node, *id);
        }
        let local = matches!(h.src, Src::Local { .. }).then_some(h.node);
        let _promoting = local.and_then(|id| self.core.hold_promotion(id));
        self.close_handle(h);
        // reply first: the host round trip of a promotion must not hold up the close
        reply.ok();
        if let Some(id) = local {
            self.core.promote_closed(id);
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Other);
        let Some(h) = self.handle(fh.0) else {
            return reply.ok();
        };
        let r = match &h.src {
            Src::Staged { id, .. } => {
                let _turn = self.core.stage_turn(h.node);
                self.core.place(h.node, *id);
                self.core.finish(h.node, self.core.writer.flush(*id, true))
            }
            Src::Local { fd } => sys::fsync(fd.as_fd()).map_err(|e| eio(&e)),
            _ => Ok(()),
        };
        match r.and(self.core.take_werr(h.node)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.core.ctr.op(Op::Opendir);
        // the kernel then stops sending opendir and releasedir and caches listings by default
        if self.no_opendir {
            return reply.error(Errno::ENOSYS);
        }
        let list = match self.listing(ino.0) {
            Ok(l) => l,
            Err(e) => return reply.error(e),
        };
        let git = self
            .core
            .t()
            .get(ino.0)
            .is_some_and(|n| n.domain == GDomain::GitRo);
        let fh = self.add_handle(Handle {
            node: ino.0,
            io: Io::None,
            round: None,
            at: Instant::now(),
            src: Src::Dir(Snap::new(list)),
        });
        // a kernel-cached .git listing lags the lookups, hiding a new pack after its loose objects are gone
        let flags = if git {
            FopenFlags::empty()
        } else {
            FopenFlags::FOPEN_KEEP_CACHE | FopenFlags::FOPEN_CACHE_DIR
        };
        reply.opened(FileHandle(fh), flags);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        self.core.ctr.op(Op::Readdir);
        let pass = match self.dir_pass(ino.0, fh.0, offset) {
            Ok(p) => p,
            Err(e) => return reply.error(e),
        };
        let list = &pass.list;
        let (end, now);
        {
            let t = self.core.t();
            now = t.stamp();
            let Some(d) = t.get(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            let up = if ino.0 == ROOT || !d.attached() {
                ino.0
            } else {
                d.parent
            };
            let total = list.len() + 2;
            let mut i = pass.start;
            while i < total {
                let next = pass.base | (i as u64 + 1);
                let full = match i {
                    0 => reply.add(ino, next, FileType::Directory, "."),
                    1 => reply.add(INodeNo(up), next, FileType::Directory, ".."),
                    k => match list.get(k - 2) {
                        Some((id, ghost)) => match t.get(*id) {
                            Some(n) if n.attached() => reply.add(
                                INodeNo(*id),
                                next,
                                node_type(n),
                                ghost.as_ref().unwrap_or(&n.name).as_str(),
                            ),
                            _ => false,
                        },
                        None => true,
                    },
                };
                if full {
                    break;
                }
                i += 1;
            }
            end = i >= total;
        }
        self.dir_read(ino.0, fh.0, &pass, end, now);
        reply.ok();
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        self.core.ctr.op(Op::Readdir);
        let pass = match self.dir_pass(ino.0, fh.0, offset) {
            Ok(p) => p,
            Err(e) => return reply.error(e),
        };
        let list = &pass.list;
        let (end, now);
        {
            let t = self.core.t();
            now = t.stamp();
            let Some(d) = t.get(ino.0) else {
                return reply.error(Errno::ENOENT);
            };
            let up = if ino.0 == ROOT || !d.attached() {
                ino.0
            } else {
                d.parent
            };
            let total = list.len() + 2;
            let mut i = pass.start;
            while i < total {
                let next = pass.base | (i as u64 + 1);
                let (full, added) = match i {
                    0 | 1 => {
                        let id = if i == 0 { ino.0 } else { up };
                        match t.get(id) {
                            Some(n) => (
                                reply.add(
                                    INodeNo(id),
                                    next,
                                    if i == 0 { "." } else { ".." },
                                    &ttl_of(n),
                                    &self.core.attr(id, n),
                                    Generation(n.r#gen),
                                ),
                                None,
                            ),
                            None => (false, None),
                        }
                    }
                    k => match list.get(k - 2) {
                        Some((id, ghost)) => match t.get(*id) {
                            Some(n) if n.attached() => {
                                let name = ghost.as_ref().unwrap_or(&n.name);
                                let full = reply.add(
                                    INodeNo(*id),
                                    next,
                                    name.as_str(),
                                    &ttl_of(n),
                                    &self.core.entry_attr(&t, *id, n),
                                    Generation(n.r#gen),
                                );
                                (full, (!full).then_some(*id))
                            }
                            _ => (false, None),
                        },
                        None => (true, None),
                    },
                };
                if let Some(id) = added {
                    t.add_lookup(id);
                }
                if full {
                    break;
                }
                i += 1;
            }
            end = i >= total;
        }
        self.dir_read(ino.0, fh.0, &pass, end, now);
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Releasedir);
        if let Some(h) = lock(&self.handles).remove(&fh.0) {
            self.close_handle(h);
        }
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Other);
        match self.sync_dir(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        self.core.ctr.op(Op::Other);
        let files = self.core.t().files();
        #[cfg(unix)]
        match rustix::fs::fstatvfs(&self.core.overlay) {
            Ok(s) => reply.statfs(
                s.f_blocks,
                s.f_bfree,
                s.f_bavail,
                files.saturating_add(s.f_ffree),
                s.f_ffree,
                s.f_bsize as u32,
                255,
                s.f_frsize as u32,
            ),
            Err(e) => reply.error(erx(e)),
        }
        #[cfg(windows)]
        match crate::sys::capacity::space_fd(self.core.overlay.as_fd()) {
            Ok((total, free, avail)) => {
                const UNIT: u64 = 4096;
                reply.statfs(
                    total / UNIT,
                    free / UNIT,
                    avail / UNIT,
                    files,
                    0,
                    UNIT as u32,
                    255,
                    UNIT as u32,
                )
            }
            Err(e) => reply.error(eio(&e)),
        }
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        self.core.ctr.op(Op::Create);
        let name = match name_of(name) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        if self.is_inj(req, Act::Create(parent.0, name.as_str().as_bytes())) {
            let done = self.core.complete_create(parent.0, &name, Kind::File);
            let mut t = self.core.tw();
            return match done.and_then(|id| {
                t.get(id)
                    .filter(|n| n.meta.kind == Kind::File)
                    .map(|n| (id, ttl_of(n), self.core.attr(id, n), n.r#gen))
            }) {
                Some((_, ttl, a, g)) => {
                    // a day for a name in .git would outlive its removal: stat finds the file, open does not
                    reply.created(
                        &ttl,
                        &a,
                        Generation(g),
                        FileHandle(INJ_FH),
                        FopenFlags::FOPEN_DIRECT_IO,
                    )
                }
                None => {
                    if let Some(id) = done {
                        t.forget(id, 1);
                    }
                    reply.error(Errno::EEXIST)
                }
            };
        }
        let perm = (mode & !umask & 0o7777) as u16;
        self.core.ready_rules();
        let (id, src) = match self.new_file(parent.0, &name, perm) {
            Ok(x) => x,
            // one that appeared since the kernel looked is the one to open: linux looks again when its answer is stale
            Err(e)
                if e == Errno::EEXIST
                    && flags & libc::O_EXCL == 0
                    && cfg!(target_os = "linux")
                    && self.core.t().child(parent.0, name.as_str()).is_some() =>
            {
                return reply.error(Errno::ESTALE);
            }
            Err(e) => return reply.error(e),
        };
        #[cfg(target_os = "macos")]
        coherence::PROBE.created(name.as_str(), parent.0, id, req.pid(), req.uid(), req.gid());
        let io = self.choose_io(id, &src, &|fd| reply.open_backing(fd));
        let fh = self.add_handle(Handle {
            node: id,
            io,
            src,
            round: None,
            at: Instant::now(),
        });
        let (a, ttl, g) = match self.core.live_attr(id) {
            Ok(x) => x,
            Err(e) => return reply.error(e),
        };
        let Some(h) = self.handle(fh) else {
            return reply.error(Errno::EIO);
        };
        let nf = self.noflush(&h.src);
        match &h.io {
            Io::Pass(b) => {
                reply.created_passthrough(&ttl, &a, Generation(g), FileHandle(fh), nf, b)
            }
            io => reply.created(&ttl, &a, Generation(g), FileHandle(fh), fopen(io) | nf),
        }
    }

    // the reply names the same inode, so the kernel keeps one page cache and size for every name
    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        self.core.ctr.op(Op::Mutate);
        if self.is_inj(req, Act::Link(newparent.0, newname.as_encoded_bytes())) {
            return reply.error(Errno::EPERM);
        }
        match self.do_link(ino.0, newparent.0, newname) {
            Ok(id) => self.entry_reply(id, reply),
            Err(e) => reply.error(e),
        }
    }

    // the kernel writes back dirty pages in the range first and fixes its own i_size after
    fn fallocate(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        self.core.ctr.op(Op::Other);
        // the injector's modify event: nothing to allocate
        let ours = fh.0 == INJ_FH;
        if ours && mode == KEEP_SIZE && self.is_inj(req, Act::Fallocate(ino.0, ours)) {
            return reply.ok();
        }
        let Some(h) = self.handle(fh.0) else {
            return reply.error(Errno::EBADF);
        };
        let grows = mode & KEEP_SIZE == 0;
        let r = match &h.src {
            Src::Local { fd } => fsops::fallocate(fd.as_fd(), mode, offset, length),
            Src::Staged { .. }
                if grows && offset.checked_add(length).is_none_or(|e| e > FILE_MAX) =>
            {
                Err(libc::EFBIG)
            }
            Src::Staged { fd, .. } => {
                let _writing = self.core.writer.writing();
                fsops::fallocate(fd.as_fd(), mode, offset, length)
            }
            _ => Err(libc::EBADF),
        };
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(en(e)),
        }
    }

    // EOPNOTSUPP and EXDEV make the kernel copy through its own page cache instead
    fn copy_file_range(
        &self,
        _req: &Request,
        _ino_in: INodeNo,
        fh_in: FileHandle,
        offset_in: u64,
        _ino_out: INodeNo,
        fh_out: FileHandle,
        offset_out: u64,
        len: u64,
        _flags: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        self.core.ctr.op(Op::Other);
        let (Some(hi), Some(ho)) = (self.handle(fh_in.0), self.handle(fh_out.0)) else {
            return reply.error(Errno::EBADF);
        };
        let (dst, capped) = match &ho.src {
            Src::Local { fd } => (fd.as_fd(), false),
            Src::Staged { fd, .. } => (fd.as_fd(), true),
            _ => return reply.error(Errno::EBADF),
        };
        if self.moved_on(&hi).is_some() {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let held;
        let (src, end) = match &hi.src {
            Src::Local { fd } => (fd.as_fd(), None),
            Src::Staged { fd, .. } | Src::Joined { fd, .. } => (fd.as_fd(), None),
            Src::Blob { ver, blob, .. } => {
                held = blob
                    .get()
                    .cloned()
                    .or_else(|| self.core.cache.get(&ver.hash).filter(|b| b.is_complete()));
                match &held {
                    Some(b) => (b.fd(), Some(ver.size)),
                    None => return reply.error(Errno::EOPNOTSUPP),
                }
            }
            Src::Empty => return reply.written(0),
            Src::Dir(_) => return reply.error(Errno::EISDIR),
        };
        // the reply carries a u32, so one call copies at most the largest page-aligned u32
        let mut want = len.min(u64::from(!0xfff_u32));
        if let Some(size) = end {
            want = want.min(size.saturating_sub(offset_in));
        }
        if want == 0 {
            return reply.written(0);
        }
        if capped && offset_out.checked_add(want).is_none_or(|e| e > FILE_MAX) {
            return reply.error(Errno::EFBIG);
        }
        let _writing = capped.then(|| self.core.writer.writing());
        match fsops::copy_range(src, offset_in, dst, offset_out, want as usize) {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(en(e)),
        }
    }
}

pub struct Mounted {
    bg: Option<BackgroundSession>,
    inval: Inval,
    path: PathBuf,
    // a project folder on a padded base rather than a volume of its own
    #[cfg(windows)]
    attached: Option<Attached>,
}

// how long a detach waits for calls already inside the project before it reports the folder still busy
#[cfg(windows)]
const DETACH_WAIT: Duration = Duration::from_secs(5);

#[cfg(windows)]
struct Attached {
    base: Arc<super::base::Base>,
    slot: Option<u64>,
}

#[cfg(windows)]
impl Attached {
    fn detach(&mut self) -> io::Result<()> {
        match self.slot.take() {
            Some(s) => self.base.detach(s, DETACH_WAIT),
            None => Ok(()),
        }
    }
}

#[cfg(windows)]
impl Drop for Attached {
    fn drop(&mut self) {
        let _ = self.detach();
    }
}

#[cfg(target_os = "linux")]
fn lazy_unmount(at: &Path) -> bool {
    Command::new("fusermount3")
        .arg("-uz")
        .arg(at)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// kernel cache invalidations; inode and entry ones wait on locks a request may hold, so request threads send only attrs
#[derive(Clone)]
pub struct Inval(Notifier, Arc<Switch>);

// the node whose kernel cache is moving to a newer version, and the attr replies held until it has
#[derive(Default)]
pub struct Switch {
    node: AtomicU64,
    held: Mutex<Vec<ReplyAttr>>,
    // nodes whose page cache still serves open readers an older version, and when it moves regardless
    waiting: Mutex<FxHashMap<NodeId, Instant>>,
}

impl Inval {
    pub fn inode(&self, id: NodeId) {
        let _ = self.0.inval_inode(INodeNo(id), 0, 0);
    }

    // attributes only: takes no inode or page lock, so a request thread may send it
    pub fn attrs(&self, id: NodeId) {
        let _ = self.0.inval_inode(INodeNo(id), -1, 0);
    }

    pub fn entry(&self, parent: NodeId, name: &Name) {
        let _ = self
            .0
            .inval_entry(INodeNo(parent), OsStr::new(name.as_str()));
    }

    // a size the kernel learns while it still holds the old version's pages would cut or pad them
    fn hold(&self, id: NodeId, reply: ReplyAttr) -> Option<ReplyAttr> {
        if self.1.node.load(SeqCst) != id {
            return Some(reply);
        }
        let mut held = lock(&self.1.held);
        if self.1.node.load(SeqCst) != id {
            return Some(reply);
        }
        held.push(reply);
        None
    }

    fn switching(&self, id: NodeId) -> bool {
        self.1.node.load(SeqCst) == id
    }

    // when the notify thread must next move a page cache whose readers have not let go
    pub fn next_due(&self) -> Option<Instant> {
        lock(&self.1.waiting).values().min().copied()
    }

    pub fn take_due(&self, now: Instant) -> Vec<NodeId> {
        let mut w = lock(&self.1.waiting);
        let due: Vec<NodeId> = w
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in &due {
            w.remove(id);
        }
        due
    }
}

impl Core {
    // replies naming the new size wait until the invalidation has dropped every old page
    pub fn reshow(&self, k: &Inval, id: NodeId) {
        let moves = |n: &&GNode| n.kernel_ver() != n.meta.version();
        let Some(size) = self.t().get(id).filter(moves).map(GNode::kernel_size) else {
            return;
        };
        let read_by = (PARKS && size <= u64::from(IO_MAX))
            .then(|| self.last_reader(id).map(|at| at + READ_LAG))
            .flatten();
        self.reload(k, id, read_by.is_some_and(|t| t <= Instant::now()));
        if let Some(t) = read_by
            && let Some(due) = lock(&k.1.waiting).get_mut(&id)
        {
            *due = (*due).min(t);
        }
    }

    // when the last of those who read the version the kernel shows opened it; none while another one is about to
    fn last_reader(&self, id: NodeId) -> Option<Instant> {
        let fs = lock(&self.served).upgrade()?;
        let (round, cached) = {
            let t = self.t();
            let n = t.get(id)?;
            (n.round, n.cached.load(Relaxed) as usize)
        };
        let handles = lock(&fs.handles);
        let ats: Vec<Instant> = handles
            .values()
            .filter(|h| {
                h.node == id
                    && match &h.src {
                        Src::Joined { seat, .. } => seat.round(),
                        _ => h.round,
                    } == Some(round)
            })
            .map(|h| h.at)
            .collect();
        ats.iter().max().copied().filter(|_| ats.len() >= cached)
    }

    pub fn reload(&self, k: &Inval, id: NodeId, force: bool) {
        if cfg!(target_os = "linux") && self.owe(id) {
            return;
        }
        let (moved, busy) = self.t().get(id).map_or((false, false), |n| {
            (
                n.kernel_ver() != n.meta.version(),
                n.cached.load(Relaxed) > 0,
            )
        });
        if !moved {
            lock(&k.1.waiting).remove(&id);
            return k.inode(id);
        }
        // readers part way through the old version keep it, with its size and times, until they let go
        if busy && !force {
            lock(&k.1.waiting)
                .entry(id)
                .or_insert_with(|| Instant::now() + SHOW_LAG);
            return;
        }
        k.1.node.store(id, SeqCst);
        {
            let mut t = self.tw();
            let Some(n) = t.get_mut(id) else {
                k.1.node.store(0, SeqCst);
                return;
            };
            if !force && n.cached.load(Relaxed) > 0 {
                drop(t);
                k.1.node.store(0, SeqCst);
                return self.reload(k, id, false);
            }
            if cfg!(target_os = "linux") || !super::inject::SIZES_FROM_ATTRS.load(Relaxed) {
                n.size_pending |= n.kernel_size() != n.meta.size;
                n.size_gen = n.size_gen.wrapping_add(1);
            }
            n.show_current();
            if force {
                *n.cached.get_mut() = 0;
                n.round = n.round.wrapping_add(1);
            }
        }
        lock(&k.1.waiting).remove(&id);
        k.inode(id);
        let held = {
            let mut g = lock(&k.1.held);
            k.1.node.store(0, SeqCst);
            std::mem::take(&mut *g)
        };
        TREE_BELL.ring();
        for r in held {
            match self.live_attr(id) {
                Ok((a, ttl, _)) => r.attr(&ttl, &a),
                Err(e) => r.error(e),
            }
        }
        // writeback cache takes a size only from a truncate reply, and an earlier one carried the old version's
        if !super::inject::SIZES_FROM_ATTRS.load(Relaxed) {
            self.kick(vec![Effect::Synth(Synth::Modify { node: id })]);
        }
    }
}

impl Mounted {
    pub fn inval(&self) -> Inval {
        self.inval.clone()
    }

    // the backend this mount ended up on, for the status line and doctor
    #[cfg(target_os = "macos")]
    pub fn backend(&self) -> Option<BackendKind> {
        self.bg.as_ref().map(|b| b.backend().into())
    }

    // where the project shows: the mount point, or its folder on a padded base
    #[cfg(windows)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn unmount(mut self) -> io::Result<()> {
        #[cfg(windows)]
        if let Some(mut a) = self.attached.take() {
            return a
                .detach()
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())));
        }
        let Some(bg) = self.bg.take() else {
            return Ok(());
        };
        #[cfg(unix)]
        let done = bg.umount_and_join();
        #[cfg(windows)]
        let done = bg
            .unmount()
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())));
        match done {
            Ok(()) => Ok(()),
            #[cfg(target_os = "linux")]
            Err(_) if lazy_unmount(&self.path) => Ok(()),
            #[cfg(target_os = "macos")]
            Err(_) if super::mount_mac::force_unmount(&self.path) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(target_os = "linux")]
fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|o| b[i] == b'\\' && o.iter().all(|c| (b'0'..=b'7').contains(c)));
        match oct {
            Some(o) => {
                out.push(
                    o.iter()
                        .fold(0u8, |a, c| a.wrapping_mul(8).wrapping_add(c - b'0')),
                );
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// winfsp takes a mount point down with the process that served it, so none is ever left behind
#[cfg(windows)]
pub fn clear_stale(_at: &Path) {}

// the mount point must not exist yet: winfsp makes it a link to the volume and removes it again on unmount
#[cfg(windows)]
pub fn mount(core: Arc<Core>, at: &Path, allow_other: bool) -> io::Result<Mounted> {
    let bg = super::fuse::mount(GuestFs::new(core.clone()), at, allow_other)?;
    let inval = Inval(bg.notifier(), Arc::default());
    let _ = core.inval.set(inval.clone());
    Ok(Mounted {
        bg: Some(bg),
        inval,
        path: at.to_path_buf(),
        attached: None,
    })
}

// the project shows as a folder of a mounted padded base; detaching it frees the folder and the core
#[cfg(windows)]
pub fn mount_in(
    core: Arc<Core>,
    base: &Arc<super::base::Base>,
    project: &Name,
) -> io::Result<Mounted> {
    let (slot, folder, notifier) =
        base.attach(project.as_str(), Box::new(GuestFs::new(core.clone())))?;
    let inval = Inval(notifier, Arc::default());
    let _ = core.inval.set(inval.clone());
    Ok(Mounted {
        bg: None,
        inval,
        path: base.path().join(folder),
        attached: Some(Attached {
            base: base.clone(),
            slot: Some(slot),
        }),
    })
}

// a proj mount listed in mountinfo at this path
#[cfg(target_os = "linux")]
fn proj_mounted_at(at: &Path) -> bool {
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    info.lines().any(|l| {
        let Some((pre, post)) = l.split_once(" - ") else {
            return false;
        };
        let mut post = post.split(' ');
        let (fstype, source) = (post.next().unwrap_or(""), post.next().unwrap_or(""));
        pre.split(' ')
            .nth(4)
            .is_some_and(|mp| Path::new(&unescape_mountinfo(mp)) == at)
            && (fstype == "fuse.proj" || (fstype.starts_with("fuse") && source == "proj"))
    })
}

// statfs always reaches the daemon, so ENOTCONN proves nobody serves the mount and a lazy unmount is safe
#[cfg(target_os = "linux")]
pub fn clear_stale(at: &Path) {
    let stale = match std::fs::metadata(at) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => true,
        _ => {
            proj_mounted_at(at)
                && rustix::fs::statfs(at).is_err_and(|e| e == crate::sys::fs::Errno::NOTCONN)
        }
    };
    if stale {
        lazy_unmount(at);
    }
}

#[cfg(target_os = "macos")]
pub fn clear_stale(at: &Path) {
    super::mount_mac::clear_stale(at);
}

#[cfg(target_os = "linux")]
pub fn mount(core: Arc<Core>, at: &Path, allow_other: bool) -> io::Result<Mounted> {
    clear_stale(at);
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::FSName("proj".into()),
        MountOption::Subtype("proj".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
    ];
    cfg.acl = if allow_other {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    cfg.n_threads = Some(workers());
    cfg.clone_fd = true;
    let session = Session::new(GuestFs::new(core.clone()), at, &cfg)?;
    let bg = session.spawn()?;
    let inval = Inval(bg.notifier(), Arc::default());
    let _ = core.inval.set(inval.clone());
    Ok(Mounted {
        bg: Some(bg),
        inval,
        path: at.to_path_buf(),
    })
}

// the volume is named for the project; the cache policy stays conservative until the self-test has run
#[cfg(target_os = "macos")]
pub fn mount(core: Arc<Core>, at: &Path, allow_other: bool, volname: &str) -> io::Result<Mounted> {
    clear_stale(at);
    fsops::init_umask();
    let bg = super::mount_mac::attach(&core, at, volname, allow_other)?;
    coherence::begin(bg.backend().into());
    let inval = Inval(bg.notifier(), Arc::default());
    let _ = core.inval.set(inval.clone());
    Ok(Mounted {
        bg: Some(bg),
        inval,
        path: at.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::cache::{CacheConfig, Done, Remote, RemoteSlot};
    use crate::guest::live::Undelivered;
    use crate::guest::pipe::Pipe;
    use crate::guest::prefetch::TreeView;
    use crate::guest::write::DELETES_MAX;
    use crate::net::rpc::{ChunkSink, RpcError};
    use crate::proto::{Body, Bytes, Op as WireOp, Reply, ReqId, Want, WireErr};
    use crate::settle::{End, Outbox, Sent, Settler, wait};

    const INDEX: u128 = 9;

    fn pending_meta(size: u64) -> Meta {
        Meta {
            kind: Kind::File,
            perm: 0o644,
            size,
            mtime_ns: 1,
            ctime_ns: 1,
            hash: None,
            link: None,
            git_ro: false,
        }
    }

    fn version(tag: u8, size: u64) -> Version {
        Version {
            hash: [tag; 32],
            size,
        }
    }

    fn path() -> RelPath {
        RelPath::new("a.rs").unwrap()
    }

    fn host_entry(tree: &RwLock<GTree>, meta: Meta, ver: Seq) {
        let up = Change::Upsert {
            path: path(),
            meta,
            ver,
        };
        tree.write().unwrap().apply(&up, &mut Vec::new());
    }

    fn tree_with(meta: Meta, ver: Seq) -> (RwLock<GTree>, NodeId) {
        let mut t = GTree::new();
        t.set_version(INDEX, 1);
        let tree = RwLock::new(t);
        host_entry(&tree, meta, ver);
        let id = tree.read().unwrap().resolve(&path()).unwrap();
        (tree, id)
    }

    fn learned(tree: &RwLock<GTree>, id: NodeId) -> Option<Hash32> {
        tree.read().unwrap().get(id).and_then(|n| n.meta.hash)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn no_word(_: &RelPath, _: Seq) -> bool {
        false
    }

    #[test]
    fn version_of_a_known_hash_asks_nobody() {
        let mut m = pending_meta(7);
        m.hash = Some([3; 32]);
        let (tree, id) = tree_with(m, 5);
        let got = resolve_node(&tree, id, soon(), no_word, |_, _, _, _| {
            panic!("resolved a known hash")
        });
        assert_eq!(got, Ok(version(3, 7)));
    }

    #[test]
    fn version_of_a_pending_file_resolves_then_learns() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let mut asked = Vec::new();
        let got = resolve_node(&tree, id, soon(), no_word, |p, key, inline, _| {
            asked.push((p.clone(), key, inline));
            Ok(version(4, 7))
        });
        assert_eq!(got, Ok(version(4, 7)));
        let key = VerKey {
            index: INDEX,
            ver: 5,
            size: 7,
        };
        assert_eq!(asked, vec![(path(), key, true)]);
        assert_eq!(learned(&tree, id), Some([4; 32]));
        let again = resolve_node(&tree, id, soon(), no_word, |_, _, _, _| {
            panic!("asked twice")
        });
        assert_eq!(again, Ok(version(4, 7)));
    }

    #[test]
    fn a_file_too_big_to_inline_is_resolved_without_its_bytes() {
        let size = INLINE_MAX as u64 + 1;
        let (tree, id) = tree_with(pending_meta(size), 5);
        let mut inline = None;
        let got = resolve_node(&tree, id, soon(), no_word, |_, _, i, _| {
            inline = Some(i);
            Ok(version(4, size))
        });
        assert_eq!(got, Ok(version(4, size)));
        assert_eq!(inline, Some(false));
    }

    #[test]
    fn version_of_retries_when_the_host_entry_changes_meanwhile() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let mut asked = Vec::new();
        let got = resolve_node(&tree, id, soon(), no_word, |_, key, _, _| {
            asked.push(key.ver);
            if key.ver == 5 {
                host_entry(&tree, pending_meta(8), 6);
                return Ok(version(4, 7));
            }
            Ok(version(5, 8))
        });
        assert_eq!(got, Ok(version(5, 8)));
        assert_eq!(asked, vec![5, 6]);
        assert_eq!(learned(&tree, id), Some([5; 32]));
    }

    #[test]
    fn version_of_gives_up_after_its_retry_bound() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let mut calls = 0;
        let got = resolve_node(&tree, id, soon(), no_word, |_, key, _, _| {
            calls += 1;
            host_entry(&tree, pending_meta(7), key.ver + 1);
            Ok(version(4, 7))
        });
        assert_eq!(got, Err(Errno::ESTALE));
        assert_eq!(calls, RESOLVE_TRIES);
        assert_eq!(learned(&tree, id), None);
    }

    #[test]
    fn a_gone_answer_is_stale_unless_a_newer_entry_arrives() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let got = resolve_node(&tree, id, Instant::now(), no_word, |_, _, _, _| {
            Err(crate::sys::errno::ESTALE)
        });
        assert_eq!(got, Err(Errno::ESTALE));

        let mut asked = Vec::new();
        let got = resolve_node(&tree, id, soon(), no_word, |_, key, _, _| {
            asked.push(key.ver);
            if key.ver == 5 {
                host_entry(&tree, pending_meta(8), 6);
                return Err(crate::sys::errno::ESTALE);
            }
            Ok(version(5, 8))
        });
        assert_eq!(got, Ok(version(5, 8)));
        assert_eq!(asked, vec![5, 6]);
    }

    #[test]
    fn other_resolve_errors_pass_through() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let got = resolve_node(&tree, id, soon(), no_word, |_, _, _, _| Err(libc::EIO));
        assert_eq!(got, Err(Errno::EIO));
        assert_eq!(learned(&tree, id), None);
    }

    #[test]
    fn a_file_the_host_has_not_reported_has_no_version_to_resolve() {
        let (tree, id) = tree_with(pending_meta(0), 0);
        let got = resolve_node(&tree, id, soon(), no_word, |_, _, _, _| {
            panic!("asked the host")
        });
        assert_eq!(got, Err(Errno::ENOENT));
    }

    #[test]
    fn a_directory_has_no_version() {
        let (tree, id) = tree_with(dir_meta(0o755), 5);
        let got = resolve_node(&tree, id, soon(), no_word, |_, _, _, _| {
            panic!("asked the host")
        });
        assert_eq!(got, Err(Errno::EINVAL));
    }

    #[test]
    fn a_ring_wakes_a_waiter_that_read_the_epoch_before_it() {
        let bell = Arc::new(TreeBell::new());
        let seen = bell.epoch();
        let waiter = {
            let bell = bell.clone();
            std::thread::spawn(move || {
                let t0 = Instant::now();
                bell.wait_past(seen, t0 + Duration::from_secs(30));
                t0.elapsed()
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        bell.ring();
        assert!(waiter.join().unwrap() < Duration::from_secs(10));
    }

    #[test]
    fn a_ring_between_the_epoch_read_and_the_wait_is_not_lost() {
        let bell = TreeBell::new();
        let seen = bell.epoch();
        bell.ring();
        let t0 = Instant::now();
        bell.wait_past(seen, t0 + Duration::from_secs(30));
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_wait_nobody_rings_for_ends_at_its_deadline() {
        let bell = TreeBell::new();
        let t0 = Instant::now();
        bell.wait_past(bell.epoch(), t0 + Duration::from_millis(30));
        assert!(t0.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn a_released_tree_write_rings_the_bell() {
        let (tree, _) = tree_with(pending_meta(7), 5);
        let before = TREE_BELL.epoch();
        drop(tree_write(&tree));
        assert!(TREE_BELL.epoch() > before);
    }

    #[test]
    fn await_ver_change_returns_when_the_host_replaces_the_version() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let got = std::thread::scope(|s| {
            let waiter = s.spawn(|| await_ver_change(&tree, id, 5, soon()));
            std::thread::sleep(Duration::from_millis(100));
            let up = Change::Upsert {
                path: path(),
                meta: pending_meta(8),
                ver: 6,
            };
            tree_write(&tree).apply(&up, &mut Vec::new());
            waiter.join().unwrap()
        });
        assert!(got);
    }

    #[test]
    fn a_version_kept_back_ends_the_wait_for_another_one() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        {
            let mut t = tree_write(&tree);
            t.replace_files(true);
            t.set_mounted(true);
            t.add_lookup(id);
            t.get(id).unwrap().turn.store(true, Relaxed);
            let up = Change::Upsert {
                path: path(),
                meta: pending_meta(8),
                ver: 6,
            };
            t.apply(&up, &mut Vec::new());
            assert!(t.get(id).unwrap().held.is_some());
        }
        let t0 = Instant::now();
        assert!(await_ver_change(&tree, id, 5, soon()));
        let asked = |_: &RelPath, _, _, _| unreachable!("nobody has the old one any more");
        let got = resolve_node(&tree, id, soon(), |_, _| unreachable!(), asked);
        assert_eq!(got, Err(Errno::ESTALE));
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn only_the_open_right_after_one_that_was_sent_back_is_the_last_try() {
        let back = SentBack::default();
        let again = |pid| back.asker(pid).again;
        assert_eq!(again(7), cfg!(windows));
        back.note(7);
        assert_eq!(again(8), cfg!(windows), "another thread");
        let who = back.asker(7);
        assert_eq!((who.again, who.at, who.last), (true, None, false));
        assert_eq!(again(7), cfg!(windows), "that open is over");
        assert!(!back.any.load(SeqCst), "and nobody looks for one again");
        // threads of other containers cannot be told apart
        back.note(0);
        assert!(again(0) && again(0));
    }

    #[test]
    fn a_reader_is_known_by_when_it_opened_the_version_shown() {
        let r = rig("last-reader");
        let gfs = GuestFs::new(r.core.clone());
        host_file(&r.core.tree, "a.rs", 3);
        let id = r.core.t().resolve(&rp("a.rs")).unwrap();
        assert_eq!(r.core.last_reader(id), None, "nothing is served yet");
        *lock(&r.core.served) = Arc::downgrade(&gfs.0);
        assert_eq!(r.core.last_reader(id), None);
        let ago = |s| Instant::now().checked_sub(Duration::from_secs(s)).unwrap();
        let open = |round, at| {
            r.core.t().get(id).unwrap().cached.fetch_add(1, Relaxed);
            gfs.add_handle(Handle {
                node: id,
                io: Io::Cached,
                src: Src::Empty,
                round,
                at,
            });
        };
        let (old, late) = (ago(9), ago(4));
        open(Some(0), late);
        open(Some(0), old);
        assert_eq!(r.core.last_reader(id), Some(late));
        r.core.t().get(id).unwrap().cached.fetch_add(1, Relaxed);
        assert_eq!(r.core.last_reader(id), None, "one more is about to read");
        {
            let mut t = r.core.tw();
            let n = t.get_mut(id).unwrap();
            (n.round, *n.cached.get_mut()) = (1, 0);
        }
        assert_eq!(r.core.last_reader(id), None, "those are left behind");
    }

    #[test]
    fn the_kernel_is_sent_back_to_a_path_only_while_it_still_asks() {
        let (mut r, t0) = (Redrives::default(), Instant::now());
        let at = |ms| t0 + Duration::from_millis(ms);
        // when a kernel asks that finds the old file each time
        let asks = [0, 0, 1, 1, 1, 61, 131, 211, 301];
        let f = (7, 1);
        assert!(asks.iter().all(|&ms| r.again(f, 1, at(ms))));
        assert!(r.again(f, 2, at(360)), "another program's first try");
        assert!(!r.again(f, 1, at(401)), "the program would get this answer");
        assert!(!r.again(f, 1, at(402)), "or the thread is one of several");
        assert!(r.again((8, 1), 1, at(403)), "another file");
        assert!(r.again((7, 2), 1, at(404)), "another with its number");
        assert!(r.again(f, 1, at(1_002)), "long after");
        assert_eq!(r.0.len(), 4);
    }

    #[test]
    fn await_ver_change_gives_up_at_its_deadline_when_nothing_changes() {
        let (tree, id) = tree_with(pending_meta(7), 5);
        let t0 = Instant::now();
        assert!(!await_ver_change(
            &tree,
            id,
            5,
            t0 + Duration::from_millis(60)
        ));
        assert!(t0.elapsed() >= Duration::from_millis(60));
    }

    // the host as a script: each op is logged as "verb path" and answered as the plan for that name says
    #[derive(Clone, Copy)]
    enum Ans {
        Done,
        Fail(WireErr),
        Hold,
        // the sender thread stops inside submit until release()
        Block,
    }

    type Meanwhile = Box<dyn Fn(usize) + Send>;

    struct Fake {
        log: Mutex<Vec<String>>,
        plan: Mutex<FxHashMap<String, Ans>>,
        held: Mutex<VecDeque<Done>>,
        gate: Mutex<bool>,
        open: Condvar,
        // content the host serves by hash; None for a version it no longer has
        blobs: Mutex<FxHashMap<Hash32, Option<Vec<u8>>>>,
        // what the host says it holds at a path when asked
        looks: Mutex<FxHashMap<String, Result<Meta, WireErr>>>,
        // what goes on between a question and its answer, given how many came before
        meanwhile: Mutex<Option<Meanwhile>>,
        asked: Mutex<Vec<String>>,
        // every commit: its path, expectation and inline content
        commits: Mutex<Vec<(String, Expect, Vec<u8>)>>,
        // every rename: where to, and what is expected there
        moves: Mutex<Vec<(String, Expect)>>,
    }

    fn verb(op: &WireOp) -> String {
        match op {
            WireOp::Mk { path, .. } => format!("mk {}", path.as_str()),
            WireOp::Commit { path, .. } => format!("commit {}", path.as_str()),
            WireOp::SetAttr { path, .. } => format!("attr {}", path.as_str()),
            WireOp::Remove { path, .. } => format!("rm {}", path.as_str()),
            WireOp::Rename { from, to, .. } => format!("mv {} {}", from.as_str(), to.as_str()),
            _ => "other".to_owned(),
        }
    }

    impl Fake {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                log: Mutex::new(Vec::new()),
                plan: Mutex::new(FxHashMap::default()),
                held: Mutex::new(VecDeque::new()),
                gate: Mutex::new(false),
                open: Condvar::new(),
                blobs: Mutex::new(FxHashMap::default()),
                looks: Mutex::new(FxHashMap::default()),
                meanwhile: Mutex::default(),
                asked: Mutex::default(),
                commits: Mutex::new(Vec::new()),
                moves: Mutex::new(Vec::new()),
            })
        }

        fn holds(&self, path: &str, r: Result<Meta, WireErr>) {
            lock(&self.looks).insert(path.to_owned(), r);
        }

        fn plan(&self, op: &str, a: Ans) {
            lock(&self.plan).insert(op.to_owned(), a);
        }

        fn sent(&self) -> Vec<String> {
            lock(&self.log).clone()
        }

        fn answer(&self, r: Result<Reply, RpcError>) {
            let d = lock(&self.held).pop_front().expect("nothing held");
            d(r);
        }

        fn answer_newest(&self, r: Result<Reply, RpcError>) {
            let d = lock(&self.held).pop_back().expect("nothing held");
            d(r);
        }

        fn release(&self) {
            *lock(&self.gate) = true;
            self.open.notify_all();
        }
    }

    impl Remote for Fake {
        fn call(&self, op: WireOp, _d: Instant) -> Result<Reply, RpcError> {
            let WireOp::Fetch { path, .. } = op else {
                return Err(RpcError::Closed);
            };
            let before = {
                let mut asked = lock(&self.asked);
                asked.push(path.as_str().to_owned());
                asked.len() - 1
            };
            let now = lock(&self.looks).get(path.as_str()).cloned();
            if let Some(f) = lock(&self.meanwhile).as_ref() {
                f(before);
            }
            match now {
                Some(Ok(meta)) => Ok(Reply::Blob {
                    meta,
                    body: Body::Empty,
                }),
                Some(Err(e)) => Err(RpcError::Wire(e)),
                None => Err(RpcError::Closed),
            }
        }
        fn call_stream(
            &self,
            _op: WireOp,
            _s: Box<dyn ChunkSink>,
            _d: Instant,
        ) -> Result<Reply, RpcError> {
            Err(RpcError::Closed)
        }
        fn submit(&self, op: WireOp, done: Done) -> Result<ReqId, RpcError> {
            let key = verb(&op);
            let ans = lock(&self.plan).get(&key).copied().unwrap_or(Ans::Done);
            let mut answer = dir_meta(0o755);
            if let WireOp::Commit {
                path,
                base,
                new,
                body,
                ..
            } = &op
            {
                let data = match body {
                    Body::Inline(b) => b.0.clone(),
                    _ => Vec::new(),
                };
                lock(&self.commits).push((path.as_str().to_owned(), *base, data));
                answer = Meta {
                    hash: Some(new.hash),
                    ..pending_meta(new.size)
                };
            }
            if let WireOp::Rename { to, to_expect, .. } = &op {
                lock(&self.moves).push((to.as_str().to_owned(), *to_expect));
            }
            // a held op is logged once it can be answered
            if let Ans::Hold = ans {
                lock(&self.held).push_back(done);
                lock(&self.log).push(key);
                return Ok(1);
            }
            lock(&self.log).push(key);
            match ans {
                Ans::Done => done(Ok(Reply::Done { meta: answer })),
                Ans::Fail(e) => done(Err(RpcError::Wire(e))),
                Ans::Hold => {}
                Ans::Block => {
                    let mut g = lock(&self.gate);
                    while !*g {
                        g = self.open.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    drop(g);
                    done(Err(RpcError::Wire(WireErr::NotFound)));
                }
            }
            Ok(1)
        }
        fn submit_stream(
            &self,
            op: WireOp,
            _s: Box<dyn ChunkSink>,
            done: Done,
        ) -> Result<ReqId, RpcError> {
            let WireOp::Fetch {
                path,
                want: Some(Want::Hash(h)),
                ..
            } = op
            else {
                return Err(RpcError::Closed);
            };
            let Some(b) = lock(&self.blobs).get(&h).cloned() else {
                return Err(RpcError::Closed);
            };
            lock(&self.log).push(format!("fetch {}", path.as_str()));
            match b {
                Some(b) => done(Ok(Reply::Blob {
                    meta: pending_meta(b.len() as u64),
                    body: Body::Inline(Bytes(b)),
                })),
                None => done(Err(RpcError::Wire(WireErr::Gone))),
            }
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

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // field order is drop order: the core and its pipe go before the scratch directory
    struct Rig {
        core: Arc<Core>,
        fake: Arc<Fake>,
        notes: Arc<Mutex<Vec<Notice>>>,
        scratch: Scratch,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            // a sender held inside the fake would never let the pipe close
            self.fake.release();
        }
    }

    fn rig(tag: &str) -> Rig {
        rig_of(tag, false)
    }

    fn rig_of(tag: &str, viewer: bool) -> Rig {
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "proj-fs-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("overlay")).unwrap();
        let slot = RemoteSlot::new();
        let fake = Fake::new();
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        let (landed, _) = crossbeam_channel::unbounded();
        let pipe = Pipe::new(slot.clone(), landed).unwrap();
        let cache = Arc::new(
            BlobCache::open(
                &CacheConfig {
                    dir: base.join("cache"),
                    cap: Some(1 << 30),
                },
                slot,
            )
            .unwrap(),
        );
        let notes = Arc::new(Mutex::new(Vec::new()));
        let sink = notes.clone();
        let notice: NoticeFn = Arc::new(move |n: Notice| lock(&sink).push(n));
        let writer = Writer::new(cache.clone(), pipe, notice.clone()).with_read_only(viewer);
        let tree = Arc::new(RwLock::new(GTree::new()));
        let view: Arc<dyn TreeView> = tree.clone();
        let prefetch = Prefetch::start(cache.clone(), view).unwrap();
        let overlay = crate::sys::fs::open(
            base.join("overlay").as_path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let (kick, _) = crossbeam_channel::bounded(1);
        let core = Arc::new(Core {
            tree,
            cache,
            writer,
            prefetch,
            rules: RwLock::new(Rules::new(&[])),
            initial_rules: OnceLock::new(),
            #[cfg(unix)]
            inj: OnceLock::new(),
            inval: OnceLock::new(),
            overlay,
            uid: 0,
            gid: 0,
            ctr: Arc::new(Counters::default()),
            kicked: Mutex::new(Vec::new()),
            kick,
            case_fold: AtomicBool::new(false),
            norm_fold: AtomicBool::new(false),
            passthrough: AtomicBool::new(false),
            notice,
            werrs: AtomicU32::new(0),
            staging_busy: Mutex::new(FxHashSet::default()),
            staging_done: Condvar::new(),
            promote_later: Mutex::new(FxHashSet::default()),
            own_scopes: Mutex::new(FxHashSet::default()),
            strays: Mutex::default(),
            names: RwLock::default(),
            git: GitView::default(),
            #[cfg(target_os = "macos")]
            redrives: Mutex::default(),
            served: Mutex::default(),
        });
        Rig {
            core,
            fake,
            notes,
            scratch: Scratch(base),
        }
    }

    fn nm(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    // one answer, dealt with as the settler thread would
    fn pump(core: &Core) {
        let job = core
            .writer
            .jobs()
            .recv_timeout(Duration::from_secs(5))
            .expect("a job for the settler");
        assert!(settle_job(core, job));
    }

    fn pump_all(core: &Core) {
        while let Ok(job) = core.writer.jobs().try_recv() {
            assert!(settle_job(core, job));
        }
    }

    fn refused(r: &Rig) -> Vec<RelPath> {
        lock(&r.notes)
            .iter()
            .filter(|n| n.kind == NoticeKind::Refused)
            .map(|n| n.path.clone())
            .collect()
    }

    fn host_done(perm: u16) -> Result<Reply, RpcError> {
        Ok(Reply::Done {
            meta: dir_meta(perm),
        })
    }

    fn host_file(tree: &RwLock<GTree>, name: &str, ver: Seq) {
        let up = Change::Upsert {
            path: rp(name),
            meta: pending_meta(1),
            ver,
        };
        tree.write().unwrap().apply(&up, &mut Vec::new());
    }

    #[test]
    fn git_priming_leaves_a_working_tree_blobs_cache_entry_alone() {
        let r = rig("prime-working-tree");
        let data = b"content";
        let hash = *blake3::hash(data).as_bytes();
        r.core
            .cache
            .insert_bytes(&hash, data, Some(&path()))
            .unwrap();
        let meta = Meta {
            hash: Some(hash),
            ..pending_meta(data.len() as u64)
        };
        host_entry(&r.core.tree, meta, 5);
        let hex = blake3::Hash::from_bytes(hash).to_hex();
        let blob = r
            .scratch
            .0
            .join("cache/blobs")
            .join(&hex[..2])
            .join(hex.as_str());
        std::fs::rename(&blob, blob.with_extension("held")).unwrap();
        GuestFs::new(r.core.clone()).git_prime(ROOT, path().as_str());
        assert!(r.core.cache.contains(&hash));
    }

    #[test]
    fn git_files_a_host_serves_are_held_to_the_commit_guard() {
        let r = rig("git-guard");
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        let gfs = GuestFs::new(r.core.clone());
        let serve = |b: &[u8]| {
            let v = Version {
                hash: *blake3::hash(b).as_bytes(),
                size: b.len() as u64,
            };
            lock(&r.fake.blobs).insert(v.hash, Some(b.to_vec()));
            v
        };
        let evil = serve(b"[core]\n\tbare = false\n[filter \"x\"]\n\tclean = touch /tmp/pwn\n");
        let good = serve(b"[core]\n\tbare = false\n");
        assert_eq!(gfs.git_guard(&rp(".git/config"), evil), Err(Errno::EIO));
        assert_eq!(refused(&r), [rp(".git/config")]);
        // the verdict is kept: a reread is refused again without another notice
        assert_eq!(gfs.git_guard(&rp(".git/config"), evil), Err(Errno::EIO));
        assert_eq!(refused(&r).len(), 1);
        assert_eq!(gfs.git_guard(&rp(".git/config"), good), Ok(()));
        assert_eq!(
            gfs.git_guard(&rp(".git/modules/m/config"), evil),
            Err(Errno::EIO)
        );

        // a gitlink or commondir must lead into a .git tree from where it sits, and hooks are never served
        let link = serve(b"gitdir: ../plain\n");
        assert_eq!(gfs.git_guard(&rp("sub/.git"), link), Err(Errno::EIO));
        let into = serve(b"gitdir: ../.git/modules/sub\n");
        assert_eq!(gfs.git_guard(&rp("sub/.git"), into), Ok(()));
        let up = serve(b"../..\n");
        assert_eq!(gfs.git_guard(&rp(".git/worktrees/w/commondir"), up), Ok(()));
        assert_eq!(gfs.git_guard(&rp(".git/b/commondir"), up), Err(Errno::EIO));
        assert_eq!(
            gfs.git_guard(&rp(".git/hooks/post-checkout"), good),
            Err(Errno::EIO)
        );

        // the same bytes outside .git are ordinary content
        assert_eq!(gfs.git_guard(&rp("docs/config"), evil), Ok(()));
        assert_eq!(gfs.git_guard(&rp(".git/HEAD"), evil), Ok(()));
    }

    #[test]
    fn a_cold_open_of_a_version_the_host_replaced_opens_the_replacement() {
        let r = rig("open-replaced");
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        let (old, new) = (b"fn f0() {}\n".to_vec(), b"fn edited0() {}\n".to_vec());
        let ver = |b: &[u8]| Version {
            hash: *blake3::hash(b).as_bytes(),
            size: b.len() as u64,
        };
        let (v1, v2) = (ver(&old), ver(&new));
        let hashed = |v: Version| Meta {
            hash: Some(v.hash),
            ..pending_meta(v.size)
        };
        host_entry(&r.core.tree, hashed(v1), 5);
        let id = r.core.t().resolve(&path()).unwrap();
        lock(&r.fake.blobs).insert(v1.hash, None);
        lock(&r.fake.blobs).insert(v2.hash, Some(new.clone()));
        let opener = {
            let core = r.core.clone();
            std::thread::spawn(move || core.fetch_for_open(id, v1, &path(), INLINE_MAX as u64))
        };
        wait_for("the fetch of the old version", || {
            r.fake.sent().contains(&"fetch a.rs".to_owned())
        });
        host_entry(&r.core.tree, hashed(v2), 6);
        assert_eq!(opener.join().unwrap(), Ok((v2, path())));
        let b = r.core.cache.get(&v2.hash).unwrap();
        assert!(b.is_complete());
        assert_eq!(b.read_all(64).unwrap(), new);
    }

    #[test]
    fn a_rewound_read_of_an_open_directory_shows_what_the_host_added_since() {
        let r = rig("dir-rewind");
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        host_file(&r.core.tree, "a.rs", 1);
        let gfs = GuestFs::new(r.core.clone());
        let opened = Snap::new(gfs.listing(ROOT).unwrap());
        let fh = gfs.add_handle(Handle {
            node: ROOT,
            io: Io::None,
            round: None,
            at: Instant::now(),
            src: Src::Dir(opened),
        });
        host_file(&r.core.tree, "b.rs", 2);
        let first = gfs.dir_list(ROOT, fh, 0).unwrap();
        assert_eq!(
            first.len(),
            1,
            "the first read serves the listing opendir made"
        );
        host_file(&r.core.tree, "c.rs", 3);
        let rewound = gfs.dir_list(ROOT, fh, 0).unwrap();
        assert_eq!(rewound.len(), 3, "a rewound pass lists the directory again");
        host_file(&r.core.tree, "d.rs", 4);
        let next = gfs.dir_list(ROOT, fh, 3).unwrap();
        assert_eq!(
            next.len(),
            3,
            "a later offset continues the pass's snapshot"
        );
        assert!(Arc::ptr_eq(&rewound, &next));
        assert_eq!(gfs.dir_list(ROOT, fh, 0).unwrap().len(), 4);
    }

    fn git_entry(tree: &RwLock<GTree>, name: &str, dir: bool, ver: Seq) {
        let meta = if dir {
            dir_meta(0o755)
        } else {
            pending_meta(1)
        };
        let up = Change::Upsert {
            path: rp(name),
            meta: Meta {
                git_ro: true,
                ..meta
            },
            ver,
        };
        tree.write().unwrap().apply(&up, &mut Vec::new());
    }

    #[test]
    fn a_git_listing_read_without_opendir_is_one_tagged_snapshot() {
        let r = rig("git-pass");
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        git_entry(&r.core.tree, ".git", true, 1);
        git_entry(&r.core.tree, ".git/HEAD", false, 2);
        host_file(&r.core.tree, "a.rs", 3);
        let mut gfs = GuestFs::new(r.core.clone());
        Arc::get_mut(&mut gfs.0).unwrap().no_opendir = true;
        let git = r.core.t().resolve(&rp(".git")).unwrap();
        let first = gfs.dir_pass(git, INJ_FH, 0).unwrap();
        assert_ne!(first.tag, 0, "a .git pass is tagged");
        assert_eq!(first.base, u64::from(first.tag) << TAG_SHIFT);
        assert_eq!(first.list.len(), 1);
        git_entry(&r.core.tree, ".git/config", false, 4);
        let next = gfs.dir_pass(git, INJ_FH, first.base | 3).unwrap();
        assert_eq!((next.tag, next.start), (first.tag, 3));
        assert!(
            Arc::ptr_eq(&first.list, &next.list),
            "later offsets continue the pass's snapshot"
        );
        let again = gfs.dir_pass(git, INJ_FH, 0).unwrap();
        assert_ne!(again.tag, first.tag, "each pass has its own tag");
        assert_eq!(again.list.len(), 2);
        let taken = |tag: u32| {
            lock(&gfs.git_passes)
                .get(&git)
                .and_then(|v| v.iter().find(|p| p.0 == tag).map(|p| p.1))
        };
        assert_eq!(taken(again.tag), Some(Some(r.core.t().stamp())));
        for _ in 0..GIT_PASSES {
            gfs.dir_pass(git, INJ_FH, 0).unwrap();
        }
        let lost = gfs.dir_pass(git, INJ_FH, first.base | 3).unwrap();
        assert_ne!(
            lost.tag, first.tag,
            "a lost snapshot continues under a new tag"
        );
        assert_eq!(lost.start, 3);
        assert_eq!(
            taken(lost.tag),
            Some(None),
            "a pass that may continue a lost snapshot is never current"
        );
        let synced = gfs.dir_pass(ROOT, INJ_FH, 0).unwrap();
        assert_eq!(
            (synced.tag, synced.base),
            (0, 0),
            "other listings keep plain offsets"
        );
        Arc::get_mut(&mut gfs.0).unwrap().no_opendir = false;
        assert_eq!(gfs.dir_pass(git, INJ_FH, 0).unwrap().tag, 0);
    }

    #[test]
    fn a_git_listing_the_kernel_completed_is_dropped_once_the_tree_moves() {
        let k = Kept::default();
        let drops = std::cell::Cell::new(0);
        let inval = || drops.set(drops.get() + 1);
        k.complete(7, Some(5), 5, inval);
        k.reach(7, 5, inval);
        assert_eq!(drops.get(), 0, "a current listing stays with the kernel");
        k.reach(7, 6, inval);
        assert_eq!(
            drops.get(),
            1,
            "the tree moved: dropped before the walk goes on"
        );
        k.reach(7, 7, inval);
        assert_eq!(drops.get(), 1, "dropped once");
        k.complete(7, Some(7), 8, inval);
        assert_eq!(drops.get(), 2, "a pass taken before the tree moved");
        k.reach(7, 9, inval);
        assert_eq!(drops.get(), 2, "nothing is kept from a stale pass");
        k.complete(7, None, 9, inval);
        assert_eq!(drops.get(), 3, "a pass that may continue a lost snapshot");
        k.complete(7, Some(9), 9, inval);
        k.complete(7, Some(10), 10, inval);
        assert_eq!(drops.get(), 4, "an older listing the kernel may still hold");
        k.reach(7, 10, inval);
        k.reach(8, 11, inval);
        assert_eq!(drops.get(), 4);
    }

    #[test]
    fn new_names_under_a_synced_git_are_allowed_and_under_a_read_only_git_are_not() {
        let r = rig("git-claim-classify");
        let c = &r.core;
        let new = |parent, path: &str, dir| c.classify_new(parent, &rp(path), dir);
        assert_eq!(new(GDomain::GitRo, ".git/x", false), Err(Errno::EROFS));
        assert_eq!(new(GDomain::Synced, ".git/x", false), Ok(GDomain::Synced));
        assert_eq!(
            new(GDomain::Synced, ".git/objects/ab", true),
            Ok(GDomain::Synced)
        );
        assert_eq!(
            new(GDomain::Synced, "sub/.git/index.lock", false),
            Ok(GDomain::Synced)
        );
        assert_eq!(new(GDomain::Synced, ".git", true), Err(Errno::EROFS));
        assert_eq!(new(GDomain::Synced, "sub/.git", true), Err(Errno::EROFS));
        assert_eq!(new(GDomain::Synced, "src/a.rs", false), Ok(GDomain::Synced));
        assert_eq!(new(GDomain::Local, "src/a.rs", false), Ok(GDomain::Local));
    }

    #[test]
    fn mkdir_inside_git_is_sent_to_the_host_only_when_the_host_stamped_git_writable() {
        let r = rig("git-claim-mkdir");
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        git_entry(&r.core.tree, ".git", true, 1);
        let gfs = GuestFs::new(r.core.clone());
        let git = r.core.t().resolve(&rp(".git")).unwrap();
        assert_eq!(r.core.t().get(git).unwrap().domain, GDomain::GitRo);
        assert_eq!(
            gfs.make_dir(git, &nm("refs"), 0o755).err(),
            Some(Errno::EROFS)
        );
        assert!(r.fake.sent().is_empty());

        let writable = Change::Upsert {
            path: rp(".git"),
            meta: Meta {
                git_ro: false,
                ..dir_meta(0o755)
            },
            ver: 2,
        };
        r.core
            .tree
            .write()
            .unwrap()
            .apply(&writable, &mut Vec::new());
        assert_eq!(r.core.t().get(git).map(|n| n.domain), Some(GDomain::Synced));
        r.fake.plan("mk .git/refs", Ans::Hold);
        gfs.make_dir(git, &nm("refs"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent() == ["mk .git/refs"]);
        r.fake.answer(host_done(0o755));
        pump(&r.core);
        assert!(r.core.writer.drain(Instant::now()));
    }

    fn claim_rig(tag: &str, editor: bool) -> Rig {
        let r = rig(tag);
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        r.core.tree.write().unwrap().set_git_claim(true);
        r.core.git.announce(editor);
        r
    }

    fn claim_entry(tree: &RwLock<GTree>, name: &str, dir: bool, ver: Seq) {
        let meta = if dir {
            dir_meta(0o755)
        } else {
            pending_meta(1)
        };
        let up = Change::Upsert {
            path: rp(name),
            meta,
            ver,
        };
        tree.write().unwrap().apply(&up, &mut Vec::new());
    }

    fn held_by(who: &str) -> Notice {
        Notice {
            kind: NoticeKind::GitClaimed,
            path: rp(who),
        }
    }

    #[test]
    fn a_claimed_git_keeps_zero_lifetime_and_its_git_domain_but_stays_writable() {
        let r = claim_rig("claim-attrs", true);
        claim_entry(&r.core.tree, ".git", true, 1);
        claim_entry(&r.core.tree, ".git/HEAD", false, 2);
        host_file(&r.core.tree, "a.rs", 3);
        let t = r.core.t();
        let (git, head, src) = (
            t.resolve(&rp(".git")).unwrap(),
            t.resolve(&rp(".git/HEAD")).unwrap(),
            t.resolve(&rp("a.rs")).unwrap(),
        );
        for id in [git, head] {
            let n = t.get(id).unwrap();
            assert_eq!(n.domain, GDomain::GitRo);
            assert_eq!(ttl_of(n), Duration::ZERO);
            assert_ne!(r.core.attr(id, n).perm & 0o200, 0, "the owner may write");
        }
        assert_eq!(t.get(src).unwrap().domain, GDomain::Synced);
        drop(t);

        let viewer = claim_rig("claim-viewer-attrs", false);
        claim_entry(&viewer.core.tree, ".git", true, 1);
        let t = viewer.core.t();
        let g = t.resolve(&rp(".git")).unwrap();
        let n = t.get(g).unwrap();
        assert_eq!(n.domain, GDomain::GitRo);
        assert_eq!(
            viewer.core.attr(g, n).perm & 0o222,
            0,
            "a viewer cannot write"
        );
    }

    #[test]
    fn the_first_git_in_a_claim_project_can_be_made_by_an_editor_and_not_by_a_lan_guest_or_a_viewer()
     {
        let r = claim_rig("claim-first-git", true);
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("mk .git", Ans::Hold);
        let git = gfs.make_dir(ROOT, &nm(".git"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent() == ["mk .git"]);
        assert_eq!(r.core.t().get(git).unwrap().domain, GDomain::GitRo);
        r.fake.answer(host_done(0o755));
        pump(&r.core);
        assert!(r.core.writer.drain(Instant::now()));
        r.fake.plan("mk .git/refs", Ans::Hold);
        let refs = gfs.make_dir(git, &nm("refs"), 0o755).unwrap();
        wait_for("the inner mk", || {
            r.fake.sent().contains(&"mk .git/refs".to_owned())
        });
        assert_eq!(r.core.t().get(refs).unwrap().domain, GDomain::GitRo);
        r.fake.answer(host_done(0o755));
        pump(&r.core);
        assert!(r.core.writer.drain(Instant::now()));

        let lan = rig("lan-first-git");
        let gfs = GuestFs::new(lan.core.clone());
        assert_eq!(
            gfs.make_dir(ROOT, &nm(".git"), 0o755).err(),
            Some(Errno::EROFS)
        );
        assert!(lan.fake.sent().is_empty());

        let viewer = claim_rig("claim-viewer-git", false);
        let gfs = GuestFs::new(viewer.core.clone());
        assert_eq!(
            gfs.make_dir(ROOT, &nm(".git"), 0o755).err(),
            Some(Errno::EROFS)
        );
        assert!(viewer.fake.sent().is_empty());
    }

    #[test]
    fn a_session_that_knows_another_holds_the_claim_fails_git_changes_with_ebusy_until_it_is_freed()
    {
        let r = claim_rig("claim-busy", true);
        claim_entry(&r.core.tree, ".git", true, 1);
        let gfs = GuestFs::new(r.core.clone());
        let git = r.core.t().resolve(&rp(".git")).unwrap();
        assert!(r.core.git.apply(&held_by("bob")));
        assert_eq!(r.core.git.busy().as_deref(), Some("bob"));
        assert_eq!(
            gfs.make_dir(git, &nm("refs"), 0o755).err(),
            Some(Errno::EBUSY)
        );
        assert_eq!(r.core.git_busy(GDomain::GitRo), Err(Errno::EBUSY));
        assert_eq!(r.core.git_busy(GDomain::Synced), Ok(()));
        assert!(
            !r.fake.sent().iter().any(|s| s.contains(".git/refs")),
            "nothing was sent for the refused change"
        );
        let freed = Notice {
            kind: NoticeKind::GitReleased,
            path: RelPath::root(),
        };
        assert!(r.core.git.apply(&freed));
        assert!(r.core.git.busy().is_none());
        assert!(!r.core.git.apply(&freed), "a repeat changes nothing");
        r.fake.plan("mk .git/refs", Ans::Hold);
        gfs.make_dir(git, &nm("refs"), 0o755).unwrap();
        wait_for("the mk", || {
            r.fake.sent().contains(&"mk .git/refs".to_owned())
        });
        r.fake.answer(host_done(0o755));
        pump(&r.core);
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn a_git_file_being_saved_here_is_looked_up_without_asking_the_host() {
        let r = claim_rig("git-prime-staged", true);
        claim_entry(&r.core.tree, ".git", true, 1);
        let gfs = GuestFs::new(r.core.clone());
        let git = r.core.t().resolve(&rp(".git")).unwrap();
        r.fake.plan("commit .git/index.lock", Ans::Hold);
        let f = write_new(&r, &gfs, git, "index.lock", b"DIRC");
        wait_for("the commit", || r.fake.sent() == ["commit .git/index.lock"]);
        {
            let t = r.core.t();
            let n = t.get(f).unwrap();
            assert_eq!(n.domain, GDomain::GitRo);
            assert!(n.staging.is_some() && n.meta.hash.is_some());
        }
        let began = Instant::now();
        gfs.git_prime(git, "index.lock");
        assert!(began.elapsed() < WAIT / 4);

        let hash = *blake3::hash(b"DIRC").as_bytes();
        r.fake.answer(Ok(Reply::Done {
            meta: Meta {
                hash: Some(hash),
                ..pending_meta(4)
            },
        }));
        pump(&r.core);
        assert!(r.core.t().get(f).unwrap().staging.is_none());
        assert!(r.core.cache.has_verified(&hash));
        gfs.git_prime(git, "index.lock");
        assert_eq!(r.fake.sent(), ["commit .git/index.lock"]);
    }

    #[test]
    fn a_submodules_config_being_saved_here_names_its_worktree() {
        let r = claim_rig("git-worktree-staged", true);
        for (i, d) in [".git", ".git/modules", ".git/modules/m", "sub"]
            .iter()
            .enumerate()
        {
            claim_entry(&r.core.tree, d, true, i as Seq + 1);
        }
        let gfs = GuestFs::new(r.core.clone());
        let up = r.core.t().resolve(&rp(".git/modules/m")).unwrap();
        r.fake.plan("commit .git/modules/m/config", Ans::Hold);
        let text = b"[core]\n\tworktree = ../../../sub\n";
        write_new(&r, &gfs, up, "config", text);
        let sub = r.core.t().resolve(&rp("sub"));
        assert!(sub.is_some());
        assert_eq!(gfs.git_worktree(".git/modules/m"), sub);
        assert!(!r.fake.sent().iter().any(|s| s.starts_with("fetch")));
    }

    #[test]
    fn the_claim_view_follows_the_hosts_notices_and_resets_on_a_new_link() {
        let v = GitView::default();
        assert_eq!(v.ui(), GitUi::Off);
        assert!(
            !v.apply(&held_by("bob")),
            "without the claim there is nothing to track"
        );
        v.announce(true);
        assert!(v.writable());
        assert_eq!(v.ui(), GitUi::Free);
        let held = Notice {
            kind: NoticeKind::GitHeld,
            path: RelPath::root(),
        };
        assert!(v.apply(&held));
        assert_eq!(v.ui(), GitUi::Held);
        assert!(v.busy().is_none());
        assert!(v.apply(&held_by("bob")));
        assert_eq!(v.ui(), GitUi::Busy("bob".to_owned()));
        assert!(v.apply(&Notice {
            kind: NoticeKind::GitClaimed,
            path: RelPath::root(),
        }));
        assert_eq!(v.ui(), GitUi::Busy("another session".to_owned()));
        v.relink();
        assert_eq!(v.ui(), GitUi::Free);
        let viewer = GitView::default();
        viewer.announce(false);
        assert!(!viewer.writable());
        assert_eq!(viewer.ui(), GitUi::Off);
    }

    #[test]
    fn a_read_of_a_handle_that_is_not_a_directory_is_refused() {
        let r = rig("dir-badfh");
        let gfs = GuestFs::new(r.core.clone());
        assert_eq!(gfs.dir_list(ROOT, 77, 0).err(), Some(Errno::EBADF));
    }

    #[test]
    fn mkdir_replies_before_the_host_and_the_mk_is_already_queued() {
        let r = rig("mk-reply");
        r.fake.plan("mk d", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let d = gfs.make_dir(ROOT, &nm("d"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent() == ["mk d"]);
        {
            let t = r.core.t();
            assert_eq!(t.lookup(ROOT, "d").map(|(id, _)| id), Some(d));
            let n = t.get(d).unwrap();
            assert!(n.unacked.is_some());
            assert_eq!((n.meta.kind, n.meta.perm), (Kind::Dir, 0o755));
        }
        assert!(
            !r.core.writer.drain(Instant::now()),
            "the host has not answered"
        );

        r.fake.answer(host_done(0o755));
        pump(&r.core);
        assert!(r.core.t().get(d).unwrap().unacked.is_none());
        assert!(r.core.writer.drain(Instant::now()));
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_child_made_right_after_its_parent_is_queued_after_it() {
        let r = rig("mk-order");
        let gfs = GuestFs::new(r.core.clone());
        let a = gfs.make_dir(ROOT, &nm("a"), 0o755).unwrap();
        let b = gfs.make_dir(a, &nm("b"), 0o755).unwrap();
        let l = gfs.make_link(a, &nm("l"), "b").unwrap();
        wait_for("three mks", || r.fake.sent().len() == 3);
        assert_eq!(r.fake.sent(), ["mk a", "mk a/b", "mk a/l"]);
        for _ in 0..3 {
            pump(&r.core);
        }
        {
            let t = r.core.t();
            for id in [a, b, l] {
                assert!(t.get(id).unwrap().unacked.is_none());
            }
            let link = t.get(l).unwrap().meta.link.as_ref();
            assert_eq!(link.map(LinkTarget::as_str), Some("b"));
        }
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn a_refused_directory_takes_its_subtree_and_says_so_once() {
        let r = rig("mk-refused");
        r.fake.plan("mk a", Ans::Fail(WireErr::Exists));
        r.fake.plan("mk a/b", Ans::Block);
        let gfs = GuestFs::new(r.core.clone());
        let a = gfs.make_dir(ROOT, &nm("a"), 0o755).unwrap();
        wait_for("mk a", || r.fake.sent() == ["mk a"]);
        let b = gfs.make_dir(a, &nm("b"), 0o755).unwrap();
        wait_for("mk a/b on the wire", || r.fake.sent().len() == 2);

        // the sender is held inside mk a/b, so what follows stays queued
        let c = gfs.make_dir(a, &nm("c"), 0o755).unwrap();
        let (f, src) = gfs.new_file(a, &nm("f"), 0o644).unwrap();
        let Src::Staged { id: sid, fd } = src else {
            panic!("a synced file is staged");
        };
        pwrite_all(fd.as_fd(), b"x", 0).unwrap();
        assert!(r.core.writer.flush(sid, false).is_ok());
        assert_eq!(r.fake.sent(), ["mk a", "mk a/b"]);

        pump(&r.core);
        assert_eq!(refused(&r), [rp("a")]);
        {
            let t = r.core.t();
            assert!(t.resolve(&rp("a")).is_none());
            for id in [a, b, c, f] {
                assert!(t.get(id).is_some_and(|n| !n.attached()));
            }
        }
        assert_eq!(r.core.take_werr(f), Err(Errno::EIO));
        assert_eq!(r.core.take_werr(f), Ok(()), "given out once");
        assert_eq!(
            r.core.writer.flush(sid, false).map_err(|e| e.errno),
            Err(libc::ECANCELED)
        );

        // the dropped mk and the one that was on the wire find their nodes gone
        r.fake.release();
        pump(&r.core);
        pump(&r.core);
        assert!(r.core.writer.drain(Instant::now()));
        assert_eq!(refused(&r), [rp("a")], "still one notice");
        assert_eq!(
            r.fake.sent(),
            ["mk a", "mk a/b"],
            "nothing queued below the refused directory was sent"
        );
    }

    #[test]
    fn an_ignored_directory_is_demoted_to_the_overlay_not_deleted() {
        let r = rig("mk-ignored");
        r.fake.plan("mk build", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let d = gfs.make_dir(ROOT, &nm("build"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent() == ["mk build"]);
        let rule = &b"build/\n"[..];
        r.core
            .rules_mut()
            .update_rule_file(&rp(".gitignore"), Some(rule));
        r.fake.answer(Err(RpcError::Wire(WireErr::Ignored)));
        pump(&r.core);
        {
            let t = r.core.t();
            let n = t.get(d).expect("the node stays");
            assert_eq!(
                (n.domain, n.unacked, n.attached()),
                (GDomain::Local, None, true)
            );
        }
        assert!(refused(&r).is_empty());
        assert!(r.scratch.0.join("overlay/build").is_dir());
        assert!(r.core.writer.drain(Instant::now()));
    }

    // a file of the host's whose bytes are in the cache
    fn cached_file(r: &Rig, name: &str, data: &[u8], ver: Seq) {
        let hash = *blake3::hash(data).as_bytes();
        r.core.cache.insert_bytes(&hash, data, None).unwrap();
        let meta = Meta {
            hash: Some(hash),
            ..pending_meta(data.len() as u64)
        };
        let up = Change::Upsert {
            path: rp(name),
            meta,
            ver,
        };
        r.core.tw().apply(&up, &mut Vec::new());
    }

    #[test]
    fn a_folder_moved_onto_an_ignored_name_keeps_its_files_though_the_host_says_they_went() {
        let r = rig("mv-out");
        r.core
            .rules_mut()
            .update_rule_file(&rp(".gitignore"), Some(&b"build/\n"[..]));
        host_dir(&r.core.tree, "tmp", 1);
        host_dir(&r.core.tree, "tmp/s", 2);
        cached_file(&r, "tmp/f", b"one", 3);
        cached_file(&r, "tmp/s/g", b"two", 4);
        r.core.tw().set_mounted(true);
        r.fake.plan("rm tmp", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        std::thread::scope(|s| {
            let h = s.spawn(|| rename(&gfs, "tmp", "build"));
            wait_for("the last delete", || {
                r.fake.sent().last().is_some_and(|l| l == "rm tmp")
            });
            // the host's word of its deletes comes before its answer to the last of them
            let mut t = r.core.tw();
            for gone in ["tmp/s/g", "tmp/s", "tmp/f", "tmp"] {
                t.apply(&Change::Remove { path: rp(gone) }, &mut Vec::new());
            }
            drop(t);
            r.fake.answer(host_done(0o755));
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        assert!(!there(&r, "tmp"));
        for (path, data) in [("build/f", &b"one"[..]), ("build/s/g", b"two")] {
            let dir = rp(path).parent().unwrap();
            let dir = r.core.t().resolve(&dir).unwrap();
            r.core.load_local(dir);
            let t = r.core.t();
            let n = t.get(t.resolve(&rp(path)).expect(path)).unwrap();
            assert_eq!((n.domain, n.vis), (GDomain::Local, Vis::Live), "{path}");
            let held = std::fs::read(r.scratch.0.join("overlay").join(path)).unwrap();
            assert_eq!(held, data);
        }
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_folder_written_in_while_it_is_copied_is_not_moved_as_it_was() {
        let r = rig("mv-out-busy");
        host_dir(&r.core.tree, "tmp", 1);
        cached_file(&r, "tmp/f", b"one", 2);
        let gfs = GuestFs::new(r.core.clone());
        let root = r.core.t().resolve(&rp("tmp")).unwrap();
        let items = gfs.scan_moved(root).unwrap();
        assert!(copied_whole(&r.core.t(), root, &items));
        cached_file(&r, "tmp/new", b"new", 3);
        assert!(!copied_whole(&r.core.t(), root, &items), "one more file");
        let items = gfs.scan_moved(root).unwrap();
        cached_file(&r, "tmp/f", b"two", 4);
        assert!(!copied_whole(&r.core.t(), root, &items), "another content");
        let items = gfs.scan_moved(root).unwrap();
        r.core
            .tw()
            .apply(&Change::Remove { path: rp("tmp/f") }, &mut Vec::new());
        assert!(!copied_whole(&r.core.t(), root, &items), "a file less");
    }

    #[test]
    fn a_file_the_host_has_numbered_anew_since_is_deleted_as_what_was_last_read_here() {
        let r = rig("rm-renumbered");
        held_file(&r, "f", 1);
        let last = Version {
            hash: [7; 32],
            size: 1,
        };
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.tw().get_mut(f).unwrap().read_ver = Some(last);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent().len() == 1);
        r.fake.answer(refused_with(1));
        pump(&r.core);
        wait_for("the delete by its content", || r.fake.sent().len() == 2);
        r.fake.answer(host_done(0o644));
        pump(&r.core);
        assert!(!there(&r, "f") && refused(&r).is_empty());

        held_file(&r, "g", 2);
        let g = r.core.t().resolve(&rp("g")).unwrap();
        r.core.tw().get_mut(g).unwrap().read_ver = Some(Version {
            hash: [8; 32],
            size: 1,
        });
        unlink(&gfs, ROOT, "g").unwrap();
        wait_for("the delete", || r.fake.sent().len() == 3);
        r.fake.answer(kept(timed(2, Some([7; 32]))));
        pump(&r.core);
        assert_eq!(refused(&r), [rp("g")], "never seen here, so it stays");
    }

    // the host's file with its times, before and after it was hashed there
    fn timed(ctime_ns: i64, hash: Option<Hash32>) -> Meta {
        Meta {
            hash,
            mtime_ns: 5,
            ctime_ns,
            ..pending_meta(1)
        }
    }

    fn kept(meta: Meta) -> Result<Reply, RpcError> {
        Ok(Reply::Conflict {
            current: Some(meta),
            inline: None,
        })
    }

    #[test]
    fn a_change_of_a_file_the_host_has_hashed_meanwhile_is_sent_again_by_its_content() {
        let r = rig("renumbered-same");
        let gfs = GuestFs::new(r.core.clone());
        let on_host = |name: &str, ver| {
            let up = Change::Upsert {
                path: rp(name),
                meta: timed(7, None),
                ver,
            };
            r.core.tw().apply(&up, &mut Vec::new());
            r.core.t().resolve(&rp(name)).unwrap()
        };
        let hashed = || kept(timed(7, Some([7; 32])));
        for (i, n) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            on_host(n, 1 + i as Seq);
        }
        for op in ["rm a", "mv b z", "mv z c", "attr d", "mv e y"] {
            r.fake.plan(op, Ans::Hold);
        }
        unlink(&gfs, ROOT, "a").unwrap();
        wait_for("the delete", || r.fake.sent().len() == 1);
        r.fake.answer(hashed());
        pump(&r.core);
        wait_for("the delete by its content", || r.fake.sent().len() == 2);
        r.fake.answer(host_done(0o644));
        pump(&r.core);
        assert!(!there(&r, "a") && refused(&r).is_empty());

        // the ones that wait for the answer: moved, moved over another, and given a mode
        let done = || {
            Ok(Reply::Done {
                meta: timed(8, Some([7; 32])),
            })
        };
        let twice = |f: &(dyn Fn() -> Result<(), Errno> + Sync), first: Result<Reply, RpcError>| {
            let n = r.fake.sent().len();
            std::thread::scope(|s| {
                let h = s.spawn(f);
                wait_for("the change", || r.fake.sent().len() == n + 1);
                r.fake.answer(first);
                wait_for("it by its content", || {
                    h.is_finished() || r.fake.sent().len() == n + 2
                });
                if r.fake.sent().len() == n + 2 {
                    r.fake.answer(done());
                }
                h.join().unwrap()
            })
        };
        let to = |from: &'static str, to: &'static str| {
            let gfs = &gfs;
            move || {
                gfs.do_rename(
                    ROOT,
                    OsStr::new(from),
                    ROOT,
                    OsStr::new(to),
                    RenameFlags::empty(),
                )
            }
        };
        assert_eq!(twice(&to("b", "z"), hashed()), Ok(()));
        assert!(there(&r, "z") && !there(&r, "b"));
        assert_eq!(twice(&to("z", "c"), hashed()), Ok(()), "over one");
        assert!(there(&r, "c") && !there(&r, "z"));
        let d = r.core.t().resolve(&rp("d")).unwrap();
        let mode = || gfs.do_setattr(d, Some(0o600), None, None, None, None, None, None);
        assert_eq!(twice(&mode, hashed()), Ok(()));
        assert!(refused(&r).is_empty());

        let other = kept(timed(9, Some([9; 32])));
        assert_eq!(
            twice(&to("e", "y"), other),
            Err(en(REFUSED)),
            "another file"
        );
    }

    #[test]
    fn what_the_host_told_of_a_name_during_its_rename_is_settled_by_the_answer() {
        let tell = |r: &Rig, c: Change| r.core.tw().apply(&c, &mut Vec::new());
        let gone = |p: &str| Change::Remove { path: rp(p) };
        let has = |p: &str, meta, ver| Change::Upsert {
            path: rp(p),
            meta,
            ver,
        };
        let during = |r: &Rig,
                      gfs: &GuestFs,
                      (from, to): (&str, &str),
                      tell: &dyn Fn(),
                      answer: Result<Reply, RpcError>| {
            r.fake.plan(&format!("mv {from} {to}"), Ans::Hold);
            let n = r.fake.sent().len();
            std::thread::scope(|s| {
                let h = s.spawn(|| rename(gfs, from, to));
                wait_for("the rename", || r.fake.sent().len() == n + 1);
                tell();
                r.fake.answer(answer);
                h.join().unwrap()
            })
        };
        let no = || Err(RpcError::Wire(WireErr::NotFound));

        // removed there before the rename came: that stands once the rename has failed
        let r = rig("told-gone");
        let gfs = GuestFs::new(r.core.clone());
        tell(&r, has("s", dir_meta(0o755), 1));
        host_file(&r.core.tree, "s/old", 1);
        r.fake.holds("s", Err(WireErr::NotFound));
        let told = || {
            tell(&r, gone("s"));
            assert!(there(&r, "s/old"), "it may be the rename that is told of");
        };
        assert_eq!(
            during(&r, &gfs, ("s", "t"), &told, no()),
            Err(Errno::ENOENT)
        );
        assert!(!there(&r, "s") && !there(&r, "t"));

        // and made again, so it is another one that was renamed, or not
        for (tag, answer) in [("remade-done", Some(host_done(0o755))), ("remade-no", None)] {
            let r = rig(tag);
            let gfs = GuestFs::new(r.core.clone());
            tell(&r, has("s", dir_meta(0o755), 1));
            host_file(&r.core.tree, "s/old", 1);
            r.fake.holds("s", Err(WireErr::NotFound));
            let done = answer.is_some();
            let told = || {
                tell(&r, gone("s"));
                tell(&r, has("s", dir_meta(0o755), 2));
                tell(&r, has("s/new", pending_meta(1), 3));
            };
            let out = during(&r, &gfs, ("s", "t"), &told, answer.unwrap_or_else(no));
            assert_eq!(out.is_ok(), done);
            let at = if done { "t" } else { "s" };
            assert!(there(&r, &format!("{at}/new")), "{tag}");
            assert!(!there(&r, &format!("{at}/old")), "{tag}");
        }

        // a file someone saved under the old name since is still there
        let r = rig("told-file");
        let gfs = GuestFs::new(r.core.clone());
        host_file(&r.core.tree, "f", 1);
        r.fake.holds("f", Ok(timed(9, Some([9; 32]))));
        let told = || tell(&r, has("f", timed(9, Some([9; 32])), 2));
        let moved = Ok(Reply::Done {
            meta: timed(3, Some([3; 32])),
        });
        assert_eq!(during(&r, &gfs, ("f", "g"), &told, moved), Ok(()));
        let hash = |p: &str| {
            let t = r.core.t();
            t.resolve(&rp(p)).and_then(|id| t.get(id)?.meta.hash)
        };
        assert_eq!((hash("g"), hash("f")), (Some([3; 32]), Some([9; 32])));

        // all of it went away after the rename, which was done all the same
        let r = rig("told-parent");
        let gfs = GuestFs::new(r.core.clone());
        host_file(&r.core.tree, "a", 1);
        tell(&r, has("d", dir_meta(0o755), 1));
        host_file(&r.core.tree, "d/x", 2);
        r.fake.holds("a", Err(WireErr::NotFound));
        r.fake.holds("d/b", Err(WireErr::NotFound));
        let d = r.core.t().resolve(&rp("d")).unwrap();
        r.fake.plan("mv a d/b", Ans::Hold);
        let out = std::thread::scope(|s| {
            let into = || {
                let flags = RenameFlags::empty();
                gfs.do_rename(ROOT, OsStr::new("a"), d, OsStr::new("b"), flags)
            };
            let h = s.spawn(into);
            wait_for("the rename", || r.fake.sent().len() == 1);
            tell(&r, gone("a"));
            tell(&r, gone("d"));
            r.fake.answer(Ok(Reply::Done {
                meta: timed(3, Some([3; 32])),
            }));
            h.join().unwrap()
        });
        assert_eq!(out, Ok(()), "it was done, and then all of it went");
        assert!(!there(&r, "d") && !there(&r, "a"));

        // gone and not made again, by all that was told: what was in it is asked about where it is now
        let r = rig("gone-done");
        let gfs = GuestFs::new(r.core.clone());
        tell(&r, has("s", dir_meta(0o755), 1));
        for n in ["old", "kept", "again"] {
            host_file(&r.core.tree, &format!("s/{n}"), 1);
        }
        r.fake.holds("t/old", Err(WireErr::NotFound));
        r.fake.holds("t/kept", Ok(pending_meta(1)));
        r.fake.holds("t/again", Err(WireErr::NotFound));
        let told = || tell(&r, gone("s"));
        let out = during(&r, &gfs, ("s", "t"), &told, host_done(0o755));
        assert_eq!(out, Ok(()));
        tell(&r, has("t/again", pending_meta(2), 9));
        assert!(there(&r, "t/old"), "the host has yet to tell of it");
        wait_for("the question", || !there(&r, "t/old"));
        assert!(there(&r, "t/kept") && there(&r, "t/again"));

        // the folder it went to was made again meanwhile
        let r = rig("told-parent-again");
        let gfs = GuestFs::new(r.core.clone());
        host_file(&r.core.tree, "a", 1);
        tell(&r, has("d", dir_meta(0o755), 1));
        let d = r.core.t().resolve(&rp("d")).unwrap();
        r.fake.plan("mv a d/b", Ans::Hold);
        let out = std::thread::scope(|s| {
            let h = s.spawn(|| {
                let flags = RenameFlags::empty();
                gfs.do_rename(ROOT, OsStr::new("a"), d, OsStr::new("b"), flags)
            });
            wait_for("the rename", || r.fake.sent().len() == 1);
            tell(&r, gone("d"));
            tell(&r, has("d", dir_meta(0o755), 2));
            r.fake.answer(Ok(Reply::Done {
                meta: timed(3, Some([3; 32])),
            }));
            h.join().unwrap()
        });
        assert_eq!(out, Ok(()));
        assert!(there(&r, "d/b") && !there(&r, "a"));
    }

    #[test]
    fn a_rename_is_made_here_while_a_save_of_what_it_replaced_waits_for_the_host() {
        let r = rig("over-saving");
        let gfs = GuestFs::new(r.core.clone());
        let (b, src) = gfs.new_file(ROOT, &nm("b"), 0o644).unwrap();
        let Src::Staged { id: sid, fd } = src else {
            panic!("a synced file is staged");
        };
        pwrite_all(fd.as_fd(), b"x", 0).unwrap();
        assert!(r.core.writer.flush(sid, true).is_ok());
        host_file(&r.core.tree, "a", 1);
        let a = r.core.t().resolve(&rp("a")).unwrap();
        r.fake.plan("mv a b", Ans::Hold);
        r.fake.plan("commit b", Ans::Hold);
        std::thread::scope(|s| {
            let h = s.spawn(|| rename(&gfs, "a", "b"));
            wait_for("the rename", || r.fake.sent().last().unwrap() == "mv a b");
            // the settler's save of the one replaced comes after it
            assert!(r.core.try_stage_turn(b).is_none());
            pwrite_all(fd.as_fd(), b"later", 0).unwrap();
            s.spawn(|| r.core.writer.flush(sid, true));
            wait_for("the save", || r.fake.sent().last().unwrap() == "commit b");
            let any = r.core.writer.moves.answered(&(rp("a"), rp("b")));
            assert_eq!(any.len(), 1);
            r.fake.answer(host_done(0o644));
            // whoever hands out the answers waits for this, the one to the save too
            let core = &r.core;
            let waits = s.spawn(move || core.writer.moves.await_any(&any));
            wait_for("the move", || waits.is_finished());
            assert_eq!(r.core.t().resolve(&rp("b")), Some(a));
            r.fake.answer(refused_with(1));
            assert_eq!(h.join().unwrap(), Ok(()));
        });
    }

    #[test]
    fn whoever_hands_out_an_answer_waits_for_the_move_it_is_for_alone() {
        let r = rig("await-move");
        let ends = (rp("a"), rp("b"));
        let begin = |alone| r.core.begin_move(None, &ends.0, &ends.1, alone);
        r.core
            .writer
            .moves
            .await_any(&r.core.writer.moves.answered(&ends));
        let with_copy = begin(false);
        assert!(
            r.core.writer.moves.answered(&ends).is_empty(),
            "it has more to ask"
        );
        let (one, two) = (begin(true), begin(true));
        let both = r.core.writer.moves.answered(&ends);
        assert_eq!(both.len(), 2);
        drop(two);
        r.core.writer.moves.await_any(&both);
        std::thread::scope(|s| {
            let left = r.core.writer.moves.answered(&ends);
            let core = &r.core;
            let h = s.spawn(move || core.writer.moves.await_any(&left));
            std::thread::sleep(Duration::from_millis(30));
            assert!(!h.is_finished());
            drop(one);
        });
        drop(with_copy);
    }

    #[test]
    fn a_file_the_host_made_is_deleted_and_moved_before_its_making_was_shown() {
        let r = rig("unshown");
        let gfs = GuestFs::new(r.core.clone());
        r.core.tw().set_mounted(true);
        for (n, v) in [("a", 1), ("b", 2)] {
            host_file(&r.core.tree, n, v);
            let t = r.core.t();
            assert!(t.lookup(ROOT, n).is_none() && t.named(ROOT, n).is_some());
        }
        unlink(&gfs, ROOT, "a").unwrap();
        assert!(!there(&r, "a"));
        gfs.do_rename(
            ROOT,
            OsStr::new("b"),
            ROOT,
            OsStr::new("c"),
            RenameFlags::empty(),
        )
        .unwrap();
        assert!(r.core.t().lookup(ROOT, "c").is_some(), "nothing is to come");
    }

    #[test]
    fn a_file_whose_number_the_host_no_longer_knows_is_asked_for_again() {
        let r = rig("renumbered");
        host_file(&r.core.tree, "f", 5);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        let now = Meta {
            hash: Some([9; 32]),
            ..pending_meta(4)
        };
        r.fake.holds("f", Ok(now.clone()));
        assert!(!r.core.ask_anew(f, &rp("g"), 5), "nobody knows of it");
        assert!(
            r.core.ask_anew(f, &rp("f"), 4),
            "told of a newer one meanwhile"
        );
        assert_eq!(r.core.t().get(f).unwrap().meta.hash, None);
        assert!(r.core.ask_anew(f, &rp("f"), 5));
        assert_eq!(r.core.t().get(f).unwrap().meta.version(), now.version());
        assert_eq!(r.core.version_of(f, soon()), Ok(now.version().unwrap()));
    }

    #[test]
    fn an_ignored_answer_the_guests_rules_do_not_share_is_a_refusal() {
        let r = rig("mk-ignored-refused");
        r.fake.plan("mk x", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        gfs.make_dir(ROOT, &nm("x"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent() == ["mk x"]);
        r.fake.answer(Err(RpcError::Wire(WireErr::Ignored)));
        pump(&r.core);
        assert!(r.core.t().resolve(&rp("x")).is_none());
        assert_eq!(refused(&r), [rp("x")]);
        assert!(!r.scratch.0.join("overlay/x").exists());
    }

    #[test]
    fn a_chmod_of_a_pending_directory_is_queued_and_of_an_acked_one_waits() {
        let r = rig("attr-dir");
        r.fake.plan("mk d", Ans::Hold);
        r.fake.plan("attr d", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let d = gfs.make_dir(ROOT, &nm("d"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent().len() == 1);

        gfs.do_setattr(d, Some(0o700), None, None, None, None, None, None)
            .unwrap();
        wait_for("the attr", || r.fake.sent() == ["mk d", "attr d"]);
        assert_eq!(r.core.t().get(d).unwrap().meta.perm, 0o700);

        r.fake.answer(host_done(0o755));
        r.fake.answer(host_done(0o700));
        pump(&r.core);
        pump(&r.core);
        assert!(r.core.t().get(d).unwrap().unacked.is_none());

        let returned = AtomicBool::new(false);
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let res = gfs.do_setattr(d, Some(0o750), None, None, None, None, None, None);
                returned.store(true, SeqCst);
                res
            });
            wait_for("the second attr on the wire", || r.fake.sent().len() == 3);
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                !returned.load(SeqCst),
                "a directory the host has acked waits for it"
            );
            r.fake.answer(host_done(0o750));
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        assert_eq!(r.core.t().get(d).unwrap().meta.perm, 0o750);
    }

    fn host_dir(tree: &RwLock<GTree>, name: &str, ver: Seq) {
        let up = Change::Upsert {
            path: rp(name),
            meta: dir_meta(0o755),
            ver,
        };
        tree.write().unwrap().apply(&up, &mut Vec::new());
    }

    fn held_file(r: &Rig, name: &str, ver: Seq) {
        host_file(&r.core.tree, name, ver);
        r.fake.plan(&format!("rm {name}"), Ans::Hold);
    }

    fn unlink(gfs: &GuestFs, parent: NodeId, name: &str) -> Result<(), Errno> {
        gfs.do_unlink(parent, OsStr::new(name), false)
    }

    fn rmdir(gfs: &GuestFs, parent: NodeId, name: &str) -> Result<(), Errno> {
        gfs.do_unlink(parent, OsStr::new(name), true)
    }

    fn there(r: &Rig, path: &str) -> bool {
        r.core.t().resolve(&rp(path)).is_some()
    }

    #[test]
    fn deletes_return_before_the_host_answers_and_drain_waits_for_them() {
        let r = rig("rm-many");
        let names: Vec<String> = (0..32).map(|i| format!("f{i}")).collect();
        for n in &names {
            held_file(&r, n, 1);
        }
        let gfs = GuestFs::new(r.core.clone());
        for n in &names {
            assert_eq!(unlink(&gfs, ROOT, n), Ok(()));
            assert!(!there(&r, n));
        }
        assert_eq!(unlink(&gfs, ROOT, "f0"), Err(Errno::ENOENT));
        wait_for("the deletes", || r.fake.sent().len() == names.len());
        assert!(!r.core.writer.drain(Instant::now()));
        for _ in &names {
            r.fake.answer(host_done(0o644));
            pump(&r.core);
        }
        assert!(r.core.writer.drain(Instant::now()));
        assert!(refused(&r).is_empty());
        assert!(names.iter().all(|n| !there(&r, n)));
    }

    #[test]
    fn a_new_file_can_be_deleted_while_its_save_is_being_finished() {
        let r = rig("rm-saving");
        r.fake.plan("commit big", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let (f, src) = gfs.new_file(ROOT, &nm("big"), 0o644).unwrap();
        let Src::Staged { id, fd } = src else {
            panic!("a synced file is staged");
        };
        // so much is waited for by the close itself
        let data = vec![7; 1 << 20];
        pwrite_all(fd.as_fd(), &data, 0).unwrap();
        std::thread::scope(|s| {
            let save = s.spawn(|| {
                let _turn = r.core.stage_turn(f);
                r.core.place(f, id);
                r.core.finish(f, r.core.writer.flush(id, false))
            });
            wait_for("the save", || r.fake.sent() == ["commit big"]);
            let rm = s.spawn(|| unlink(&gfs, ROOT, "big"));
            std::thread::sleep(Duration::from_millis(100));
            let meta = Meta {
                size: data.len() as u64,
                hash: Some(*blake3::hash(&data).as_bytes()),
                ..dir_meta(0o644)
            };
            let kind = Kind::File;
            r.fake.answer(Ok(Reply::Done {
                meta: Meta { kind, ..meta },
            }));
            assert_eq!(save.join().unwrap(), Ok(()));
            assert_eq!(rm.join().unwrap(), Ok(()));
        });
        assert!(!there(&r, "big"));
    }

    #[test]
    fn a_directory_renamed_here_while_one_in_it_waits_asks_the_host_nothing() {
        let r = rig("mv-waiting");
        r.fake.plan("mk a/b", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let a = gfs.make_dir(ROOT, &nm("a"), 0o755).unwrap();
        gfs.make_dir(a, &nm("b"), 0o755).unwrap();
        wait_for("the directory", || {
            r.fake.sent().contains(&"mk a/b".to_owned())
        });
        std::thread::scope(|s| {
            let mv = s.spawn(|| rename(&gfs, "a", "c"));
            std::thread::sleep(Duration::from_millis(50));
            r.fake.answer(host_done(0o755));
            assert_eq!(mv.join().unwrap(), Ok(()));
        });
        while let Ok(job) = r
            .core
            .writer
            .jobs()
            .recv_timeout(Duration::from_millis(200))
        {
            assert!(settle_job(&r.core, job));
        }
        assert!(there(&r, "c/b"));
        assert_eq!(*lock(&r.fake.asked), Vec::<String>::new());
    }

    #[test]
    fn a_directorys_second_mode_is_not_undone_by_word_of_the_first() {
        let r = rig("mode-twice");
        host_dir(&r.core.tree, "d", 1);
        let mode = |perm, ctime_ns| Meta {
            ctime_ns,
            ..dir_meta(perm)
        };
        let (d, born, ver) = {
            let mut t = r.core.tw();
            let d = t.resolve(&rp("d")).unwrap();
            // the first is on its way, and the host told of it before it answered
            let n = t.get_mut(d).unwrap();
            (n.attrs, n.said) = (1, Some(Box::new(mode(0o740, 5))));
            (d, n.r#gen, n.ver)
        };
        r.core.attrs_set(d, ver, &mode(0o700, 6), true);
        let at = SentFor {
            node: d,
            born,
            path: rp("d"),
        };
        let set = AttrSet {
            expect: Expect::Dir,
            perm: Some(0o700),
            mtime_ns: None,
            was: Was::default(),
        };
        r.core.landed(at.clone(), Some(set), Landing::Done(5));
        assert_eq!(r.core.t().get(d).unwrap().meta.perm, 0o700);

        // it tells of both before the first is answered
        r.core.tw().get_mut(d).unwrap().attrs = 1;
        for (perm, ctime_ns, ver) in [(0o740, 7, 2), (0o700, 8, 3)] {
            let (path, meta) = (rp("d"), mode(perm, ctime_ns));
            let word = Change::Upsert { path, meta, ver };
            r.core.tw().apply(&word, &mut Vec::new());
        }
        r.core.landed(at, Some(set), Landing::Done(7));
        assert_eq!(r.core.t().get(d).unwrap().meta.perm, 0o700);
    }

    #[test]
    fn a_name_being_deleted_is_made_again_only_after_the_answer() {
        let r = rig("rm-create");
        held_file(&r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let (_, src) = gfs.new_file(ROOT, &nm("f"), 0o644).unwrap();
                let Src::Staged { id, fd } = src else {
                    panic!("a synced file is staged");
                };
                pwrite_all(fd.as_fd(), b"x", 0).unwrap();
                assert!(r.core.writer.flush(id, false).is_ok());
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished(), "created over an unanswered delete");
            r.fake.answer(host_done(0o644));
            pump(&r.core);
            h.join().unwrap();
        });
        wait_for("the commit", || r.fake.sent().len() == 2);
        assert_eq!(r.fake.sent(), ["rm f", "commit f"]);
    }

    #[test]
    fn a_rename_onto_a_name_being_deleted_goes_after_the_delete() {
        let r = rig("rm-rename");
        host_file(&r.core.tree, "a", 1);
        held_file(&r, "b", 2);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "b").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm b"]);
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                let (a, b) = (OsStr::new("a"), OsStr::new("b"));
                gfs.do_rename(ROOT, a, ROOT, b, RenameFlags::empty())
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished(), "renamed over an unanswered delete");
            r.fake.answer(host_done(0o644));
            pump(&r.core);
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        assert_eq!(r.fake.sent(), ["rm b", "mv a b"]);
    }

    #[test]
    fn a_directory_the_host_has_just_put_something_in_is_not_empty() {
        let r = rig("rm-told");
        host_dir(&r.core.tree, "d", 1);
        host_dir(&r.core.tree, "e", 2);
        r.core.tw().set_mounted(true);
        let put = Change::Upsert {
            path: rp("d/x"),
            meta: pending_meta(1),
            ver: 3,
        };
        r.core.tw().apply(&put, &mut Vec::new());
        let gfs = GuestFs::new(r.core.clone());
        let d = r.core.t().resolve(&rp("d")).unwrap();
        let mut listed = Vec::new();
        assert!(r.core.t().list(d, &mut listed) && listed.is_empty());
        assert_eq!(rmdir(&gfs, ROOT, "d"), Err(Errno::ENOTEMPTY));
        assert_eq!(rename(&gfs, "e", "d"), Err(Errno::ENOTEMPTY));
        assert_eq!(r.fake.sent(), Vec::<String>::new());
    }

    #[test]
    fn a_directory_is_deleted_after_what_it_held() {
        let r = rig("rm-tree");
        host_dir(&r.core.tree, "d", 1);
        held_file(&r, "d/x", 2);
        r.fake.plan("rm d", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let d = r.core.t().resolve(&rp("d")).unwrap();
        assert_eq!(rmdir(&gfs, ROOT, "d"), Err(Errno::ENOTEMPTY));
        assert_eq!(unlink(&gfs, ROOT, "d"), Err(Errno::EISDIR));
        unlink(&gfs, d, "x").unwrap();
        rmdir(&gfs, ROOT, "d").unwrap();
        wait_for("both", || r.fake.sent().len() == 2);
        assert_eq!(r.fake.sent(), ["rm d/x", "rm d"]);
        for _ in 0..2 {
            r.fake.answer(host_done(0o755));
            pump(&r.core);
        }
        assert!(!there(&r, "d"));
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn a_delete_refused_over_a_host_edit_brings_back_the_hosts_file() {
        let r = rig("rm-conflict");
        held_file(&r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        let theirs = Meta {
            hash: Some([7; 32]),
            ..pending_meta(5)
        };
        r.fake.answer(Ok(Reply::Conflict {
            current: Some(theirs.clone()),
            inline: None,
        }));
        pump(&r.core);
        let t = r.core.t();
        let id = t.resolve(&rp("f")).expect("the file is back");
        assert_eq!(t.get(id).unwrap().meta, theirs);
        drop(t);
        assert_eq!(refused(&r), [rp("f")]);
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn every_refusal_of_a_delete_brings_the_entry_back_with_a_notice() {
        let errors = [
            WireErr::Denied,
            WireErr::GitClaimed,
            WireErr::ReadOnly,
            WireErr::Io,
        ];
        for (i, e) in errors.into_iter().enumerate() {
            let r = rig(&format!("rm-refused-{i}"));
            host_file(&r.core.tree, "f", 1);
            r.fake.plan("rm f", Ans::Fail(e));
            let gfs = GuestFs::new(r.core.clone());
            assert_eq!(unlink(&gfs, ROOT, "f"), Ok(()), "{e:?}");
            pump(&r.core);
            assert!(there(&r, "f"), "{e:?}");
            assert_eq!(refused(&r), [rp("f")], "{e:?}");
            assert!(r.core.writer.drain(Instant::now()));
        }
    }

    #[test]
    fn a_directory_the_host_finds_full_is_tried_again_then_restored_with_what_it_holds() {
        let r = rig("rm-notempty");
        host_dir(&r.core.tree, "d", 1);
        r.fake.plan("rm d", Ans::Hold);
        r.fake.holds("d", Err(WireErr::IsDir));
        let gfs = GuestFs::new(r.core.clone());
        rmdir(&gfs, ROOT, "d").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm d"]);
        host_file(&r.core.tree, "d/new", 2);
        assert!(!there(&r, "d"), "a host change does not show it again");

        r.fake.answer(Err(RpcError::Wire(WireErr::NotEmpty)));
        pump(&r.core);
        wait_for("the second try", || r.fake.sent().len() == 2);
        assert!(refused(&r).is_empty());
        r.fake.answer(Err(RpcError::Wire(WireErr::NotEmpty)));
        pump(&r.core);
        assert!(there(&r, "d/new"));
        assert_eq!(refused(&r), [rp("d")]);
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn a_host_change_seen_during_a_done_delete_is_checked_with_the_host() {
        for (tag, held, back) in [
            ("rm-echo", Err(WireErr::NotFound), false),
            ("rm-remade", Ok(pending_meta(3)), true),
        ] {
            let r = rig(tag);
            held_file(&r, "f", 1);
            r.fake.holds("f", held);
            let gfs = GuestFs::new(r.core.clone());
            unlink(&gfs, ROOT, "f").unwrap();
            wait_for("the delete", || r.fake.sent() == ["rm f"]);
            host_file(&r.core.tree, "f", 2);
            assert!(!there(&r, "f"));
            r.fake.answer(host_done(0o644));
            pump(&r.core);
            assert_eq!(there(&r, "f"), back, "{tag}");
            assert!(refused(&r).is_empty());
        }
    }

    #[test]
    fn a_merge_that_the_host_saved_over_since_gives_way_to_that() {
        let r = rig("merge-newer");
        held_file(&r, "f", 1);
        r.core.tw().set_mounted(true);
        r.core.replace_files(true);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        let own = b"mine\n";
        let own = Version {
            hash: *blake3::hash(own).as_bytes(),
            size: own.len() as u64,
        };
        r.core
            .cache
            .insert_bytes(&own.hash, b"mine\n", None)
            .unwrap();
        {
            let t = r.core.t();
            t.add_lookup(f);
            t.add_open(f);
        }
        let of = |tag, size| Meta {
            hash: Some([tag; 32]),
            ..pending_meta(size)
        };
        let turn = r.core.stage_turn(f);
        host_file(&r.core.tree, "f", 2);
        // the merge has what that was, and the host is asked again on account of it
        r.fake.holds("f", Ok(of(9, 9)));
        let merged = Flushed::Committed {
            meta: of(5, 5),
            merged: true,
            anew: None,
            own: Some(own),
        };
        r.core.tw().get_mut(f).unwrap().staging = Some(77);
        assert_eq!(r.core.finish(f, Ok(merged)), Ok(()));
        drop(turn);
        {
            let t = r.core.t();
            let now = t.resolve(&rp("f")).unwrap();
            assert_ne!(now, f);
            assert_eq!(t.get(now).unwrap().meta, of(9, 9));
            assert_eq!(t.get(f).unwrap().meta.version(), Some(own));
        }
        // whoever has the old one open reads on in it
        let gfs = GuestFs::new(r.core.clone());
        assert_eq!(gfs.shared(f), Some((Some(own), RelPath::root())));
    }

    #[test]
    fn a_delete_of_a_file_someone_elses_took_the_place_of_meanwhile_is_refused() {
        let r = rig("rm-displaced");
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("commit f", Ans::Hold);
        let f = write_new(&r, &gfs, ROOT, "f", b"mine\0");
        wait_for("the commit", || r.fake.sent() == ["commit f"]);
        let theirs = b"theirs\0";
        std::thread::scope(|s| {
            let turn = r.core.stage_turn(f);
            let h = s.spawn(|| unlink(&gfs, ROOT, "f"));
            begins(&gfs, 1);
            r.fake.answer(Ok(Reply::Conflict {
                current: Some(Meta {
                    hash: Some(*blake3::hash(theirs).as_bytes()),
                    ..pending_meta(theirs.len() as u64)
                }),
                inline: Some(Bytes(theirs.to_vec())),
            }));
            // as the settler, which has the turn first
            let Job::Settle(sid) = r.core.writer.jobs().recv().unwrap() else {
                panic!("the commit was answered");
            };
            let out = r.core.writer.settle_parked(sid).unwrap();
            assert!(r.core.finish(f, out).is_err());
            r.core.drop_staging(f, sid);
            drop(turn);
            assert_eq!(h.join().unwrap(), Err(en(REFUSED)));
        });
        assert!(there(&r, "f"));
        assert_eq!(r.fake.sent(), ["commit f"]);
        assert_eq!(refused(&r), [rp("f")]);
    }

    #[test]
    fn a_delete_that_begins_as_someone_elses_file_takes_the_name_is_refused() {
        let r = rig("rm-ceded");
        r.core.tw().set_mounted(true);
        r.core.replace_files(true);
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("commit f", Ans::Hold);
        let f = write_new(&r, &gfs, ROOT, "f", b"mine\0");
        r.core.t().add_lookup(f);
        wait_for("the commit", || r.fake.sent() == ["commit f"]);
        let theirs = b"theirs\0";
        let theirs = Meta {
            hash: Some(*blake3::hash(theirs).as_bytes()),
            ..pending_meta(theirs.len() as u64)
        };
        std::thread::scope(|s| {
            let turn = r.core.stage_turn(f);
            let lost = Refusal {
                errno: REFUSED,
                refused: true,
                current: Some(theirs.clone()),
                own: None,
                over: None,
            };
            assert!(r.core.finish(f, Err(lost)).is_err());
            assert_eq!(r.core.t().resolve(&rp("f")), Some(f));
            let h = s.spawn(|| unlink(&gfs, ROOT, "f"));
            begins(&gfs, 1);
            drop(turn);
            assert_eq!(h.join().unwrap(), Err(en(REFUSED)));
        });
        let t = r.core.t();
        let now = t.resolve(&rp("f")).unwrap();
        assert_eq!(t.get(now).unwrap().meta, theirs);
        assert_eq!(r.fake.sent(), ["commit f"]);
    }

    // the nth delete or rename knows what it is for
    fn begins(gfs: &GuestFs, n: u64) {
        wait_for("it to begin", || gfs.begun.load(Relaxed) == n);
    }

    // a save of a file the host has, refused while somebody waits to delete it
    fn refused_meanwhile(r: &Rig, gfs: &GuestFs) {
        let theirs = b"theirs\0";
        let theirs = Meta {
            hash: Some(*blake3::hash(theirs).as_bytes()),
            ..pending_meta(theirs.len() as u64)
        };
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.t().add_lookup(f);
        std::thread::scope(|s| {
            let turn = r.core.stage_turn(f);
            let h = s.spawn(|| unlink(gfs, ROOT, "f"));
            begins(gfs, 1);
            let lost = Refusal {
                errno: REFUSED,
                refused: true,
                current: Some(theirs.clone()),
                own: None,
                over: None,
            };
            assert!(r.core.finish(f, Err(lost)).is_err());
            drop(turn);
            assert_eq!(h.join().unwrap(), Err(en(REFUSED)));
        });
        let t = r.core.t();
        let now = t.resolve(&rp("f")).unwrap();
        assert_eq!(t.get(now).unwrap().meta, theirs);
    }

    #[test]
    fn what_someone_else_saved_since_is_neither_deleted_nor_replaced_unseen() {
        for replaces in [false, true] {
            let r = rig("rm-newer");
            cached_file(&r, "f", b"old\0", 1);
            r.core.tw().set_mounted(true);
            if replaces {
                r.core.replace_files(true);
            }
            let gfs = GuestFs::new(r.core.clone());
            refused_meanwhile(&r, &gfs);
            assert_eq!(r.fake.sent(), Vec::<String>::new());
        }
    }

    // a rename goes over what was there as it began, so the host merges or refuses it when that has changed
    #[test]
    fn what_someone_else_saved_since_is_not_what_a_rename_replaces() {
        for (replaces, merged) in [false, true].map(|r| [(r, false), (r, true)]).concat() {
            let r = rig("mv-merged");
            cached_file(&r, "f", b"old\0", 1);
            cached_file(&r, "t", b"new\0", 2);
            r.core.tw().set_mounted(true);
            if replaces {
                r.core.replace_files(true);
            }
            let gfs = GuestFs::new(r.core.clone());
            let theirs = b"theirs\0";
            let theirs = Meta {
                hash: Some(*blake3::hash(theirs).as_bytes()),
                ..pending_meta(theirs.len() as u64)
            };
            let f = r.core.t().resolve(&rp("f")).unwrap();
            r.core.t().add_lookup(f);
            let was = r.core.t().get(f).unwrap().meta.version().unwrap();
            r.fake.plan("mv t f", Ans::Hold);
            let out = std::thread::scope(|s| {
                let turn = r.core.stage_turn(f);
                let h = s.spawn(|| rename(&gfs, "t", "f"));
                begins(&gfs, 1);
                if merged {
                    let done = Flushed::Committed {
                        meta: theirs.clone(),
                        merged: true,
                        anew: None,
                        own: None,
                    };
                    r.core.finish(f, Ok(done)).unwrap();
                } else {
                    let (path, meta) = (rp("f"), theirs.clone());
                    let up = Change::Upsert { path, meta, ver: 3 };
                    r.core.tw().apply(&up, &mut Vec::new());
                }
                drop(turn);
                wait_for("the rename", || r.fake.sent() == ["mv t f"]);
                r.fake.answer(Ok(Reply::Conflict {
                    current: Some(theirs.clone()),
                    inline: Some(Bytes(b"theirs\0".to_vec())),
                }));
                h.join().unwrap()
            });
            assert_eq!(out, Err(en(REFUSED)), "{replaces} {merged}");
            assert_eq!(
                *lock(&r.fake.moves),
                [("f".to_owned(), Expect::Is(was))],
                "{replaces} {merged}"
            );
        }
    }

    #[test]
    fn a_rename_goes_over_what_a_file_that_had_the_name_before_saved_there_late() {
        for replaces in [false, true] {
            let r = rig("mv-late");
            cached_file(&r, "f", b"old\0", 1);
            r.core.tw().set_mounted(true);
            if replaces {
                r.core.replace_files(true);
            }
            let gfs = GuestFs::new(r.core.clone());
            let at = |name: &str| r.core.t().resolve(&rp(name)).unwrap();
            let read = |id| {
                let mut t = r.core.tw();
                let n = t.get_mut(id).unwrap();
                n.read_ver = n.meta.version();
            };
            let first = at("f");
            r.core.t().add_lookup(first);
            let path = rp("f");
            let o = OpenW {
                path: &path,
                base: r.core.t().get(first).unwrap().meta.version(),
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            };
            gfs.open_staged(first, o, false).unwrap();
            r.core.tw().remove(first);
            cached_file(&r, "f", b"next\0", 2);
            cached_file(&r, "t", b"last\0", 3);
            read(at("f"));
            let late = b"late\0";
            let late = Meta {
                hash: Some(*blake3::hash(late).as_bytes()),
                ..pending_meta(late.len() as u64)
            };
            r.fake.holds("f", Ok(late.clone()));
            let done = Flushed::Committed {
                meta: late.clone(),
                merged: false,
                anew: None,
                own: None,
            };
            r.core.finish(first, Ok(done)).unwrap();
            assert_eq!(r.core.t().get(at("f")).unwrap().meta.hash, late.hash);
            rename(&gfs, "t", "f").unwrap();
            let over = Expect::Is(late.version().unwrap());
            assert_eq!(*lock(&r.fake.moves), [("f".to_owned(), over)], "{replaces}");
        }
    }

    // the host never heard of it, whatever it holds here
    #[test]
    fn a_new_file_whose_save_failed_is_no_file_of_the_hosts() {
        enum Then {
            Write,
            MoveOver,
            Delete,
        }
        for then in [Then::Write, Then::MoveOver, Then::Delete] {
            let r = rig("failed-new");
            r.core.tw().set_mounted(true);
            r.core.replace_files(true);
            cached_file(&r, "t", b"moved\0", 1);
            let gfs = GuestFs::new(r.core.clone());
            r.fake.plan("commit x", Ans::Hold);
            let x = write_new(&r, &gfs, ROOT, "x", b"one\0");
            r.core.t().add_lookup(x);
            wait_for("the save", || r.fake.sent() == ["commit x"]);
            r.fake.answer(Err(RpcError::Wire(WireErr::Io)));
            pump(&r.core);
            {
                let t = r.core.t();
                let n = t.get(x).unwrap();
                let held = n.meta.version().map(|v| v.hash);
                assert_eq!(held, Some(*blake3::hash(b"one\0").as_bytes()));
                assert_eq!((n.staging, n.unacked), (None, None));
            }
            if matches!(then, Then::Delete) {
                assert_eq!(unlink(&gfs, ROOT, "x"), Ok(()));
                pump(&r.core);
                assert_eq!(r.fake.sent(), ["commit x", "rm x"], "it is not asked first");
                assert!(!there(&r, "x"));
                continue;
            }
            if matches!(then, Then::MoveOver) {
                r.fake.plan("rm x", Ans::Fail(WireErr::NotFound));
                assert_eq!(rename(&gfs, "t", "x"), Ok(()));
                assert_eq!(
                    lock(&r.fake.moves).last(),
                    Some(&("x".to_owned(), Expect::Absent))
                );
                assert!(there(&r, "x") && !there(&r, "t"));
                continue;
            }
            // written on, it is all of it that is saved, and as a new file
            r.fake.plan("commit x", Ans::Done);
            let path = rp("x");
            let o = OpenW {
                path: &path,
                base: None,
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            };
            let (sid, fd) = gfs.open_staged(x, o, false).unwrap();
            pwrite_all(fd.as_fd(), b"two\0", 4).unwrap();
            assert!(r.core.finish(x, r.core.writer.flush(sid, true)).is_ok());
            let last = lock(&r.fake.commits).last().cloned().unwrap();
            assert_eq!(
                last,
                ("x".to_owned(), Expect::Absent, b"one\0two\0".to_vec())
            );
        }
    }

    // the host has what it had before that, and the next save goes over it
    #[test]
    fn a_save_after_one_that_failed_goes_over_what_the_host_has() {
        for replaces in [false, true] {
            let r = rig("failed-second");
            r.core.tw().set_mounted(true);
            if replaces {
                r.core.replace_files(true);
            }
            let gfs = GuestFs::new(r.core.clone());
            let at = || r.core.t().resolve(&rp("x")).unwrap();
            write_new(&r, &gfs, ROOT, "x", b"one\0");
            pump(&r.core);
            r.core.t().add_lookup(at());
            r.fake.plan("commit x", Ans::Fail(WireErr::Io));
            let path = rp("x");
            let o = OpenW {
                path: &path,
                base: None,
                perm: 0o644,
                trunc: true,
                staging: None,
                over: None,
            };
            let x = at();
            let (sid, fd) = gfs.open_staged(x, o, false).unwrap();
            pwrite_all(fd.as_fd(), b"two\0", 0).unwrap();
            assert_eq!(r.core.save_closed(x, sid, None), Err(Errno::EIO));
            gfs.let_go_staged(x, sid);
            r.core.drop_open(x);
            r.fake.plan("commit x", Ans::Done);
            rewrite(&r, &gfs, at(), "x", b"three\0");
            let one = Version {
                hash: *blake3::hash(b"one\0").as_bytes(),
                size: 4,
            };
            let last = lock(&r.fake.commits).last().cloned().unwrap();
            assert_eq!(
                last,
                ("x".to_owned(), Expect::Is(one), b"three\0".to_vec()),
                "{replaces}"
            );
        }
    }

    #[test]
    fn what_the_host_told_of_a_file_before_it_took_a_save_is_not_shown_after_it() {
        for replaces in [false, true] {
            let r = rig("told-before");
            cached_file(&r, "f", b"old\n", 1);
            r.core.tw().set_mounted(true);
            if replaces {
                r.core.replace_files(true);
            }
            let f = r.core.t().resolve(&rp("f")).unwrap();
            r.core.t().add_lookup(f);
            let gfs = GuestFs::new(r.core.clone());
            let path = rp("f");
            let o = OpenW {
                path: &path,
                base: None,
                perm: 0o644,
                trunc: true,
                staging: None,
                over: None,
            };
            let (sid, fd) = gfs.open_staged(f, o, false).unwrap();
            pwrite_all(fd.as_fd(), b"saved\n", 0).unwrap();
            r.fake.plan("commit f", Ans::Hold);
            let saved = Version {
                hash: *blake3::hash(b"saved\n").as_bytes(),
                size: 6,
            };
            std::thread::scope(|s| {
                let h = s.spawn(|| r.core.save_closed(f, sid, None));
                wait_for("the save", || r.fake.sent() == ["commit f"]);
                let mut t = r.core.tw();
                t.catch_up(true);
                let up = Change::Upsert {
                    path: rp("f"),
                    meta: timed(0, Some([7; 32])),
                    ver: 2,
                };
                t.apply(&up, &mut Vec::new());
                t.catch_up(false);
                drop(t);
                r.fake.answer(Ok(Reply::Done {
                    meta: Meta {
                        hash: Some(saved.hash),
                        ..pending_meta(saved.size)
                    },
                }));
                assert_eq!(h.join().unwrap(), Ok(()));
            });
            gfs.let_go_staged(f, sid);
            // nobody could be asked
            let t = r.core.t();
            let now = t.resolve(&rp("f")).and_then(|id| t.get(id)).unwrap();
            assert_eq!(now.latest().0.version(), Some(saved), "{replaces}");
        }
    }

    #[test]
    fn a_rename_of_what_a_lost_save_left_shows_that_as_a_new_version() {
        let r = rig("mv-lost-save");
        cached_file(&r, "f", b"old\n", 1);
        r.core.tw().set_mounted(true);
        r.core.replace_files(true);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.t().add_lookup(f);
        let was = r.core.t().get(f).unwrap().meta.version().unwrap();
        let gfs = GuestFs::new(r.core.clone());
        let saved = timed(2, Some([7; 32]));
        let lost = saved.version().unwrap();
        r.core
            .writer
            .lost_there(&rp("f"), lost, Some(Expect::Is(was)));
        r.fake.plan("mv f g", Ans::Hold);
        std::thread::scope(|s| {
            let h = s.spawn(|| rename(&gfs, "f", "g"));
            wait_for("the rename", || r.fake.sent().len() == 1);
            r.fake.answer(kept(saved.clone()));
            wait_for("it again", || r.fake.sent().len() == 2);
            r.fake.answer(Ok(Reply::Done {
                meta: saved.clone(),
            }));
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        let g = r.core.t().resolve(&rp("g")).unwrap();
        assert_ne!(g, f, "a file that was closed was told another length");
        assert_eq!(r.core.live_attr(g).unwrap().0.size, 1);
        assert_eq!(r.core.t().get(g).unwrap().others, 0);
    }

    // with nothing there before, a refusal by the host would only lose what was to be moved
    #[test]
    fn a_rename_leaves_both_files_where_another_came_to_the_name_as_it_began() {
        let r = rig("mv-taken");
        cached_file(&r, "t", b"new\0", 1);
        r.core.tw().set_mounted(true);
        let gfs = GuestFs::new(r.core.clone());
        let t = r.core.t().resolve(&rp("t")).unwrap();
        let names = [("f", None), ("l", Some(LinkTarget::new("t").unwrap()))];
        for (n, (name, link)) in (1..).zip(names) {
            std::thread::scope(|s| {
                let turn = r.core.stage_turn(t);
                let h = s.spawn(|| rename(&gfs, "t", name));
                begins(&gfs, n);
                let (path, meta) = (rp(name), pending_meta(7));
                let meta = match link {
                    Some(_) => Meta {
                        kind: Kind::Symlink,
                        size: 1,
                        link,
                        ..meta
                    },
                    None => meta,
                };
                let up = Change::Upsert { path, meta, ver: 2 };
                r.core.tw().apply(&up, &mut Vec::new());
                drop(turn);
                assert_eq!(h.join().unwrap(), Err(en(REFUSED)), "{name}");
            });
            assert_eq!(r.fake.sent(), Vec::<String>::new());
            assert!(there(&r, "t") && there(&r, name));
        }
        // which the program can do on purpose
        rename(&gfs, "t", "f").unwrap();
        assert_eq!(r.fake.sent(), ["mv t f"]);
    }

    #[test]
    fn a_file_the_host_deleted_during_a_save_does_not_come_back() {
        let r = rig("rm-merged");
        cached_file(&r, "f", b"old\n", 1);
        r.core.tw().set_mounted(true);
        r.core.replace_files(true);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.t().add_lookup(f);
        let own = version(3, 4);
        let turn = r.core.stage_turn(f);
        let mut fx = Vec::new();
        {
            let mut t = r.core.tw();
            t.apply(&Change::Remove { path: rp("f") }, &mut fx);
            assert_eq!(t.get(f).unwrap().vis, Vis::PendingDelete);
            t.cede(f, Some(own), pending_meta(9), &mut fx);
            t.host_won(f, &mut fx);
        }
        drop(turn);
        let t = r.core.t();
        assert_eq!(t.resolve(&rp("f")), Some(f));
        assert_eq!(t.get(f).unwrap().vis, Vis::PendingDelete);
    }

    #[test]
    fn a_rename_onto_what_someone_else_put_there_since_is_told_apart() {
        let r = rig("mv-newer");
        host_file(&r.core.tree, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        let at = |p: &str| r.core.t().resolve(&rp(p)).unwrap();
        let began = |p: &str| {
            let t = r.core.t();
            gfs.began(&t, at(p), t.get(at(p)).unwrap())
        };
        let taken = |over: Option<&Began>, p: &str| {
            let t = r.core.t();
            gfs.taken(&t, over, &rp(p), Some((at(p), t.get(at(p)).unwrap())))
        };
        let file = |n: u8| Meta {
            hash: Some([n; 32]),
            ..pending_meta(n.into())
        };
        let newer = |p: &str, n| {
            let (path, meta) = (rp(p), file(n));
            let up = Change::Upsert { path, meta, ver: 2 };
            r.core.tw().apply(&up, &mut Vec::new());
        };
        let is = |n| Some(Expect::Is(file(n).version().unwrap()));
        let over = began("f");
        let was = Some(over.expect);
        assert_eq!(taken(Some(&over), "f"), was);
        let unknown = Began {
            expect: Expect::Any,
            ..began("f")
        };
        newer("f", 7);
        assert_ne!(was, is(7));
        assert_eq!(taken(Some(&over), "f"), was);
        assert_eq!(taken(Some(&unknown), "f"), None, "not whatever is there");
        assert_eq!(taken(Some(&began("f")), "f"), is(7));
        // read here since by another program
        let f = at("f");
        r.core.tw().get_mut(f).unwrap().read_ver = file(7).version();
        assert_eq!(taken(Some(&over), "f"), was);
        host_file(&r.core.tree, "g", 3);
        assert_eq!(taken(None, "g"), None, "nothing was there");
        assert_eq!(taken(Some(&over), "g"), None, "another was");
        // made here since
        r.fake.plan("commit own", Ans::Hold);
        write_new(&r, &gfs, ROOT, "own", b"own");
        assert!(!came(&r, "own").since(None) && !came(&r, "own").since(Some(&over)));
        // moved there here since, whatever somebody else did to it before, but not after
        newer("g", 8);
        let g = at("g");
        assert!(came(&r, "g").since(Some(&over)));
        assert!(r.core.tw().relink(g, (ROOT, "g"), ROOT, nm("f")));
        assert!(!came(&r, "f").since(Some(&over)));
        assert_eq!(taken(Some(&over), "f"), is(8));
        newer("f", 9);
        assert!(came(&r, "f").since(Some(&over)));
        // left there by a save or a rename from here that heard no answer
        let over = began("f");
        newer("f", 11);
        newer("f", 12);
        assert_eq!(taken(Some(&over), "f"), Some(over.expect));
        let v = file(12).version().unwrap();
        r.core.writer.lost_there(&rp("f"), v, None);
        assert_eq!(taken(Some(&over), "f"), None);
        r.core.writer.lost_there(&rp("f"), v, Some(over.expect));
        assert_eq!(taken(Some(&over), "f"), is(12));
    }

    fn came(r: &Rig, p: &str) -> Came {
        let t = r.core.t();
        let id = t.resolve(&rp(p)).unwrap();
        Came::of(&t, id, t.get(id).unwrap())
    }

    #[test]
    fn a_file_the_host_has_no_more_is_read_on_as_it_was_written() {
        let r = rig("gone-own");
        cached_file(&r, "f", b"old\n", 1);
        r.core.tw().set_mounted(true);
        r.core.replace_files(true);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.t().add_lookup(f);
        r.core.t().add_open(f);
        let own = b"written\n";
        let own = Version {
            hash: *blake3::hash(own).as_bytes(),
            size: own.len() as u64,
        };
        r.core
            .cache
            .insert_bytes(&own.hash, b"written\n", None)
            .unwrap();
        let gone = Refusal {
            errno: REFUSED,
            refused: true,
            current: None,
            own: Some(Box::new(own)),
            over: None,
        };
        assert!(r.core.finish(f, Err(gone)).is_err());
        assert_eq!(r.core.t().resolve(&rp("f")), None);
        let gfs = GuestFs::new(r.core.clone());
        assert_eq!(gfs.shared(f), Some((Some(own), RelPath::root())));
    }

    #[test]
    fn a_file_whose_save_failed_is_read_on_as_it_was_written() {
        let r = rig("lost-own");
        cached_file(&r, "f", b"old\n", 1);
        r.core.tw().set_mounted(true);
        r.core.replace_files(true);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.t().add_lookup(f);
        let gfs = GuestFs::new(r.core.clone());
        let (base, perm) = (r.core.t().get(f).unwrap().meta.version(), 0o644);
        let o = OpenW {
            path: &rp("f"),
            base,
            perm,
            trunc: false,
            staging: None,
            over: None,
        };
        let (sid, fd) = gfs.open_staged(f, o, false).unwrap();
        pwrite_all(fd.as_fd(), b"written\n", 0).unwrap();
        r.fake.plan("commit f", Ans::Fail(WireErr::Io));
        // with no word from the kernel of what it has
        assert!(r.core.save_closed(f, sid, None).is_err());
        gfs.let_go_staged(f, sid);
        let own = *blake3::hash(b"written\n").as_bytes();
        let (now, held) = (r.core.t().resolve(&rp("f")).unwrap(), gfs.shared(f));
        assert_ne!(now, f);
        assert_eq!(held.unwrap().0.map(|v| (v.hash, v.size)), Some((own, 8)));
        assert_eq!(r.core.live_attr(f).unwrap().0.size, 8);
        assert_eq!(r.core.live_attr(now).unwrap().0.size, 4);
        // until the next save of it
        let failed = Refusal {
            errno: libc::EIO,
            refused: false,
            current: None,
            own: Some(Box::new(version(9, 8))),
            over: None,
        };
        let lost = || r.core.t().get(now).unwrap().lost.is_some();
        assert!(r.core.finish(now, Err(failed)).is_err() && lost());
        assert!(r.core.finish(now, Ok(Flushed::Clean)).is_ok() && !lost());
    }

    #[test]
    fn a_save_that_failed_leaves_what_the_host_told_of_meanwhile_in_view() {
        for replaces in [false, true] {
            let r = rig("failed-told");
            cached_file(&r, "f", b"old\n", 1);
            r.core.tw().set_mounted(true);
            if replaces {
                r.core.replace_files(true);
            }
            let f = r.core.t().resolve(&rp("f")).unwrap();
            r.core.t().add_lookup(f);
            let gfs = GuestFs::new(r.core.clone());
            let o = OpenW {
                path: &rp("f"),
                base: None,
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            };
            let (sid, fd) = gfs.open_staged(f, o, false).unwrap();
            pwrite_all(fd.as_fd(), b"ours\n", 0).unwrap();
            cached_file(&r, "f", b"theirs\n", 2);
            r.fake.plan("commit f", Ans::Fail(WireErr::Io));
            assert!(r.core.save_closed(f, sid, None).is_err());
            gfs.let_go_staged(f, sid);
            let t = r.core.t();
            let n = t.get(t.resolve(&rp("f")).unwrap()).unwrap();
            let theirs = Version {
                hash: *blake3::hash(b"theirs\n").as_bytes(),
                size: 7,
            };
            assert_eq!(n.meta.version(), Some(theirs), "{replaces}");
            assert_eq!(node_expect(n, t.index_id()), Expect::Is(theirs));
        }
    }

    // a save from here got no answer, the host told of it, and of what somebody else saved over it
    #[test]
    fn a_file_somebody_put_back_is_not_deleted_as_a_save_that_was_lost() {
        let r = rig("rm-put-back");
        let has = |b: u8| timed(i64::from(b), Some([b; 32]));
        let at = |b: u8| has(b).version().unwrap();
        r.core
            .writer
            .lost_there(&rp("f"), at(2), Some(Expect::Is(at(1))));
        for b in [1, 2, 3] {
            let up = Change::Upsert {
                path: rp("f"),
                meta: has(b),
                ver: b.into(),
            };
            let mut t = r.core.tw();
            r.core.told_of(&t, &up);
            t.apply(&up, &mut Vec::new());
        }
        // the next save failed too
        let f = r.core.t().resolve(&rp("f")).unwrap();
        {
            let mut t = r.core.tw();
            let n = t.get_mut(f).unwrap();
            n.sends(at(4));
            n.over = Some(Expect::Is(at(3)));
        }
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("rm f", Ans::Hold);
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        r.fake.holds("f", Ok(has(2)));
        r.fake.answer(kept(has(2)));
        pump(&r.core);
        assert_eq!(r.fake.sent(), ["rm f"]);
        assert_eq!(shown_file(&r).and_then(|m| m.hash), Some([2; 32]));
        assert_eq!(refused(&r), [rp("f")]);
    }

    #[test]
    fn a_link_waiting_in_a_folder_that_became_a_file_is_told_of_after_the_folders_late_answer() {
        // or both were made there before it became one
        for refuses in [true, false] {
            let r = rig("aside-late");
            for op in ["mk b", "mk b/a"] {
                r.fake.plan(op, Ans::Hold);
            }
            let gfs = GuestFs::new(r.core.clone());
            let b = gfs.make_dir(ROOT, &nm("b"), 0o755).unwrap();
            gfs.make_link(b, &nm("a"), "t").unwrap();
            wait_for("both", || r.fake.sent() == ["mk b", "mk b/a"]);
            r.fake.answer(host_done(0o755));
            host_file(&r.core.tree, "b", 2);
            r.fake.holds("b", Ok(pending_meta(1)));
            pump(&r.core);
            r.fake.answer(match refuses {
                true => Err(RpcError::Wire(WireErr::NotDir)),
                false => host_done(0o777),
            });
            pump(&r.core);
            assert_eq!(refused(&r).as_slice(), &[rp("b/a")][..usize::from(refuses)]);
            let t = r.core.t();
            let now = t.resolve(&rp("b")).unwrap();
            assert_eq!(t.get(now).unwrap().meta.kind, Kind::File);
            assert!(t.get(b).is_none_or(|n| !n.attached()), "{refuses}");
            assert!(!t.is_aside(b), "{refuses}");
        }
    }

    #[test]
    fn a_new_file_that_went_into_a_folder_made_where_its_own_was_is_shown_there() {
        // the answer can overtake what the host told before it
        for early in [false, true] {
            let r = rig("new-old-name");
            host_dir(&r.core.tree, "c", 1);
            let gfs = GuestFs::new(r.core.clone());
            r.fake.plan("commit c/f", Ans::Hold);
            let c = r.core.t().resolve(&rp("c")).unwrap();
            write_new(&r, &gfs, c, "f", b"new\n");
            wait_for("the save", || r.fake.sent() == ["commit c/f"]);
            let new = Meta {
                hash: Some(*blake3::hash(b"new\n").as_bytes()),
                ..pending_meta(4)
            };
            r.fake.holds("c/f", Ok(new.clone()));
            r.fake.holds("b/f", Err(WireErr::NotFound));
            let answer = || r.fake.answer(Ok(Reply::Done { meta: new.clone() }));
            if early {
                answer();
                pump(&r.core);
            }
            // somebody renamed the folder and made another before the host got to it
            let (from, to) = (rp("c"), rp("b"));
            let moved = Change::Rename {
                from: from.clone(),
                to: to.clone(),
            };
            r.core.tw().apply(&moved, &mut Vec::new());
            r.core.moved_by_host(&from, &to, &[]);
            host_dir(&r.core.tree, "c", 3);
            assert!(there(&r, "b/f") && !there(&r, "c/f"));
            if !early {
                answer();
            }
            pump(&r.core);
            pump_all(&r.core);
            assert!(there(&r, "c/f") && !there(&r, "b/f"), "{early}");
            assert_eq!(refused(&r), []);
        }
    }

    // what the host lists under the new name needs no question
    #[test]
    fn a_folder_that_went_into_one_made_where_its_own_was_is_shown_there_with_all_in_it() {
        for listed in [false, true] {
            let r = rig("new-tree-old-name");
            host_dir(&r.core.tree, "c", 1);
            let gfs = GuestFs::new(r.core.clone());
            let c = r.core.t().resolve(&rp("c")).unwrap();
            let sub = gfs.make_dir(c, &nm("sub"), 0o755).unwrap();
            gfs.make_link(sub, &nm("l"), "t").unwrap();
            write_new(&r, &gfs, sub, "f", b"new\n");
            wait_for("all three", || r.fake.sent().len() == 3);
            for _ in 0..3 {
                pump(&r.core);
            }
            pump_all(&r.core);
            let of = |p: &str| shown_as(&r, p);
            let told: Vec<_> = ["sub", "sub/f", "sub/l"]
                .into_iter()
                .filter(|_| listed)
                .map(|p| Change::Upsert {
                    path: rp(&format!("b/{p}")),
                    meta: of(&format!("c/{p}")),
                    ver: 2,
                })
                .collect();
            r.fake.holds("c", Err(WireErr::IsDir));
            r.fake.holds("c/sub", Err(WireErr::IsDir));
            r.fake.holds("c/sub/f", Ok(of("c/sub/f")));
            r.fake.holds("c/sub/l", Err(WireErr::Invalid));
            for p in ["b/sub", "b/sub/f", "b/sub/l"] {
                r.fake.holds(p, Err(WireErr::NotFound));
            }
            let (from, to) = (rp("c"), rp("b"));
            let moved = Change::Rename {
                from: from.clone(),
                to: to.clone(),
            };
            r.core.tw().apply(&moved, &mut Vec::new());
            lock(&r.fake.asked).clear();
            r.core.moved_by_host(&from, &to, &told);
            pump_all(&r.core);
            assert_eq!(lock(&r.fake.asked).is_empty(), listed);
            let at = if listed { "b" } else { "c" };
            for p in ["sub", "sub/f", "sub/l"] {
                assert!(there(&r, &format!("{at}/{p}")), "{at}/{p}");
            }
            assert_eq!(there(&r, "b/sub"), listed);
            let link = shown_as(&r, &format!("{at}/sub/l")).link;
            assert_eq!(link.map(|l| l.as_str().to_owned()), Some("t".to_owned()));
        }
    }

    // the host answers for the rename before its word of the folder is in, or after
    #[test]
    fn an_atomic_save_in_a_folder_that_was_made_again_shows_both_files() {
        for early in [false, true] {
            let r = rig("mv-old-name");
            host_dir(&r.core.tree, "c", 1);
            cached_file(&r, "c/f", b"old\n", 2);
            let gfs = GuestFs::new(r.core.clone());
            let c = r.core.t().resolve(&rp("c")).unwrap();
            write_new(&r, &gfs, c, "tmp", b"new\n");
            pump(&r.core);
            pump_all(&r.core);
            let (old, new) = (shown_as(&r, "c/f"), shown_as(&r, "c/tmp"));
            r.fake.plan("mv c/tmp c/f", Ans::Hold);
            r.fake.holds("c/f", Ok(new.clone()));
            r.fake.holds("b/f", Ok(old.clone()));
            for p in ["c/tmp", "b/tmp"] {
                r.fake.holds(p, Err(WireErr::NotFound));
            }
            let (from, to) = (rp("c"), rp("b"));
            let word = || {
                let (path, meta) = (rp("b/f"), old.clone());
                let up = Change::Upsert { path, meta, ver: 3 };
                {
                    let mut t = r.core.tw();
                    let (from, to) = (from.clone(), to.clone());
                    t.apply(&Change::Rename { from, to }, &mut Vec::new());
                    t.apply(&up, &mut Vec::new());
                }
                r.core.moved_by_host(&from, &to, &[up]);
                host_dir(&r.core.tree, "c", 4);
            };
            let answer = || r.fake.answer(Ok(Reply::Done { meta: new.clone() }));
            std::thread::scope(|s| {
                let h = s.spawn(|| rename(&gfs, "c/tmp", "c/f"));
                wait_for("the rename", || r.fake.sent().len() == 2);
                if early {
                    answer();
                } else {
                    word();
                    answer();
                }
                assert_eq!(h.join().unwrap(), Ok(()));
            });
            if early {
                word();
            }
            pump_all(&r.core);
            let holds = |p: &str| there(&r, p).then(|| shown_as(&r, p).hash);
            assert_eq!(holds("c/f"), Some(new.hash), "{early}");
            assert_eq!(holds("b/f"), Some(old.hash), "{early}");
        }
    }

    // what was written is not lost with it, whoever took it away
    #[test]
    fn a_save_of_a_file_that_is_gone_from_the_host_makes_it_anew() {
        let r = rig("save-gone");
        cached_file(&r, "b", b"was\n", 1);
        let gfs = GuestFs::new(r.core.clone());
        let b = r.core.t().resolve(&rp("b")).unwrap();
        r.fake.plan("commit b", Ans::Hold);
        let o = OpenW {
            path: &rp("b"),
            base: r.core.t().get(b).unwrap().meta.version(),
            perm: 0o600,
            trunc: false,
            staging: None,
            over: None,
        };
        let (sid, fd) = gfs.open_staged(b, o, false).unwrap();
        pwrite_all(fd.as_fd(), b"now\n", 0).unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| r.core.save_closed(b, sid, None));
            wait_for("the save", || r.fake.sent() == ["commit b"]);
            r.fake.plan("commit b", Ans::Done);
            r.fake.answer(Ok(Reply::Conflict {
                current: None,
                inline: None,
            }));
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        let all = lock(&r.fake.commits).clone();
        let over: Vec<_> = all.iter().map(|(_, over, _)| *over).collect();
        assert!(matches!(over[..], [Expect::Is(_), Expect::Absent]));
        assert!(there(&r, "b") && refused(&r).is_empty());
    }

    // no answer to it will come any more, and the host tells a guest nothing of its own rename
    #[test]
    fn how_a_rename_ended_that_ran_out_of_time_is_asked_once_the_host_is_past_it() {
        for dir in [false, true] {
            let r = rig("mv-late");
            let (was, now) = if dir { ("b/f", "c/f") } else { ("b", "c") };
            if dir {
                host_dir(&r.core.tree, "b", 1);
            }
            cached_file(&r, was, b"was\n", 2);
            let gfs = GuestFs::new(r.core.clone());
            for op in ["mv b c", "rm c"] {
                r.fake.plan(op, Ans::Hold);
            }
            let hasty = Duration::from_millis(30);
            r.core.writer.limit(hasty, hasty);
            assert_eq!(rename(&gfs, "b", "c"), Err(Errno::EIO));
            wait_for("the question", || r.fake.sent() == ["mv b c", "rm c"]);
            let kept = shown_as(&r, was);
            r.fake.holds("b", Err(WireErr::NotFound));
            r.fake.holds("c", Err(WireErr::IsDir));
            r.fake.holds(now, Ok(kept));
            // it is not heard any more
            r.fake.answer(host_done(0o755));
            assert!(there(&r, was) && !there(&r, now));
            r.fake.answer(Ok(Reply::Conflict {
                current: None,
                inline: None,
            }));
            if dir {
                // the host is too busy to say, and what is in the folder does not go from view for that
                r.fake.holds("c", Err(WireErr::Busy));
                r.fake.plan("rm c", Ans::Done);
                pump(&r.core);
                assert!(there(&r, was) && !there(&r, "c"));
                r.fake.holds("c", Err(WireErr::IsDir));
            }
            pump(&r.core);
            pump_all(&r.core);
            assert!(there(&r, now) && !there(&r, "b"), "{dir}");
            assert!(r.core.writer.all_doubts().is_empty());
        }
    }

    fn shown_as(r: &Rig, path: &str) -> Meta {
        let t = r.core.t();
        let id = t.resolve(&rp(path)).unwrap();
        t.get(id).unwrap().meta.clone()
    }

    #[test]
    fn a_replaced_file_is_not_read_as_one_of_another_length() {
        for (now, fits) in [(&b"new\n"[..], true), (b"longer\n", false)] {
            let r = rig("replaced-length");
            let old = [7; 32];
            lock(&r.fake.blobs).insert(old, None);
            let up = Change::Upsert {
                path: rp("f"),
                meta: Meta {
                    hash: Some(old),
                    ..pending_meta(4)
                },
                ver: 1,
            };
            let mut t = r.core.tw();
            t.set_mounted(true);
            t.replace_files(true);
            t.apply(&up, &mut Vec::new());
            let f = t.resolve(&rp("f")).unwrap();
            t.complete_create(ROOT, "f");
            t.add_lookup(f);
            drop(t);
            cached_file(&r, "f", now, 2);
            assert!(r.core.t().was_replaced(f));
            let gfs = GuestFs::new(r.core.clone());
            let read = gfs.any_version(f, &rp("f"));
            // only macos keeps to the length it was told
            assert_eq!(read.is_ok(), fits || !cfg!(target_os = "macos"));
        }
    }

    // what a program writes to it goes ahead of the rename, in the place of a save that got no answer
    #[test]
    fn a_file_moved_over_a_link_goes_after_the_answer_for_its_last_save() {
        let r = rig("mv-over-link");
        let link = Meta {
            kind: Kind::Symlink,
            hash: None,
            link: Some(LinkTarget::new("t").unwrap()),
            ..timed(3, None)
        };
        let up = Change::Upsert {
            path: rp("c"),
            meta: link.clone(),
            ver: 1,
        };
        r.core.tw().apply(&up, &mut Vec::new());
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("commit b", Ans::Hold);
        let (b, src) = gfs.new_file(ROOT, &nm("b"), 0o644).unwrap();
        let Src::Staged { id, fd } = src else {
            panic!("a synced file is staged");
        };
        pwrite_all(fd.as_fd(), b"one\n", 0).unwrap();
        let sent = r.core.writer.flush(id, false);
        r.core.finish(b, sent).unwrap();
        wait_for("the first save", || r.fake.sent() == ["commit b"]);
        // it landed, and the link drops
        offline(&r);
        r.fake.answer(Err(RpcError::Closed));
        let long = Duration::from_secs(20);
        r.core.writer.limit(long, long);
        let next = Fake::new();
        for op in ["commit b", "rm c"] {
            next.plan(op, Ans::Hold);
        }
        pwrite_all(fd.as_fd(), b"two\n", 4).unwrap();
        let ver = |b: &[u8]| Meta {
            hash: Some(*blake3::hash(b).as_bytes()),
            ..pending_meta(b.len() as u64)
        };
        let commits = || next.sent().iter().filter(|s| *s == "commit b").count();
        std::thread::scope(|s| {
            let h = s.spawn(|| rename(&gfs, "b", "c"));
            wait_for("the second save", || {
                r.core.t().get(b).unwrap().meta.size == 8
            });
            let again = Some(next.clone() as Arc<dyn Remote>);
            r.core.cache.remote().set(again);
            wait_for("it to be sent", || commits() == 1);
            next.answer(kept(ver(b"one\n")));
            wait_for("it on top of the first", || commits() == 2);
            next.answer(Ok(Reply::Done {
                meta: ver(b"one\ntwo\n"),
            }));
            wait_for("the question", || next.sent().contains(&"rm c".to_owned()));
            next.answer(kept(link.clone()));
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        assert_eq!(next.sent(), ["commit b", "commit b", "rm c", "mv b c"]);
    }

    #[test]
    fn a_late_answer_for_a_directory_does_not_hide_that_the_host_moved_it() {
        let r = rig("mk-late-moved");
        r.fake.plan("mk a", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let a = gfs.make_dir(ROOT, &nm("a"), 0o755).unwrap();
        wait_for("the mk", || r.fake.sent() == ["mk a"]);
        r.fake.answer(host_done(0o755));
        host_file(&r.core.tree, "a/x", 1);
        offline(&r);
        let listed = |parent, name, meta| crate::proto::SnapEntry {
            parent,
            name: nm(name),
            meta,
            ver: 2,
        };
        let all = [
            listed(0, "b", dir_meta(0o755)),
            listed(1, "x", pending_meta(1)),
        ];
        {
            let mut t = r.core.tw();
            t.catch_up(true);
            t.apply_snapshot_part(&all, true, &mut Vec::new()).unwrap();
        }
        std::thread::scope(|s| {
            let moving = r.core.begin_move(None, &rp("a"), &rp("b"), true);
            let h = s.spawn(|| pump(&r.core));
            wait_for("the answer to be dealt with", || {
                r.core.t().get(a).unwrap().unacked.is_none()
            });
            assert!(r.core.tw().relink(a, (ROOT, "a"), ROOT, nm("b")));
            drop(moving);
            h.join().unwrap();
        });
        let t = r.core.t();
        assert_eq!(t.resolve(&rp("b")), Some(a));
        assert!(t.lookup(a, "x").is_some(), "what the host has in it");
    }

    #[test]
    fn a_done_delete_nobody_can_be_asked_about_stays_done() {
        let r = rig("rm-unasked");
        held_file(&r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        host_file(&r.core.tree, "f", 2);
        r.fake.answer(host_done(0o644));
        offline(&r);
        let hasty = Duration::from_millis(30);
        r.core.writer.limit(hasty, hasty);
        pump(&r.core);
        assert!(!there(&r, "f"));
        assert_eq!(r.core.queued(), 0);
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_delete_that_landed_before_the_link_dropped_is_done() {
        let r = rig("rm-replay");
        held_file(&r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        let next = Fake::new();
        next.plan("rm f", Ans::Fail(WireErr::NotFound));
        r.core
            .cache
            .remote()
            .set(Some(next.clone() as Arc<dyn Remote>));
        r.fake.answer(Err(RpcError::Closed));
        pump(&r.core);
        assert_eq!(next.sent(), ["rm f"]);
        assert!(!there(&r, "f"));
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_delete_unanswered_when_the_session_ends_stays_counted() {
        let r = rig("rm-lost");
        held_file(&r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        lose_link(&r);
        r.fake.answer(Err(RpcError::Closed));
        assert!(
            !r.core
                .writer
                .drain(Instant::now() + Duration::from_millis(100))
        );
        assert_eq!(r.core.queued(), 1);
        assert!(!there(&r, "f"));
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_full_queue_of_deletes_holds_the_next_until_one_is_answered() {
        let r = rig("rm-bound");
        for i in 0..=DELETES_MAX {
            held_file(&r, &format!("f{i}"), 1);
        }
        let gfs = GuestFs::new(r.core.clone());
        for i in 0..DELETES_MAX {
            unlink(&gfs, ROOT, &format!("f{i}")).unwrap();
        }
        wait_for("a full queue", || r.fake.sent().len() == DELETES_MAX);
        let last = format!("f{DELETES_MAX}");
        std::thread::scope(|s| {
            let h = s.spawn(|| unlink(&gfs, ROOT, &last));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished());
            r.fake.answer(host_done(0o644));
            pump(&r.core);
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        wait_for("the last delete", || r.fake.sent().len() == DELETES_MAX + 1);
    }

    fn refused_with(size: u64) -> Result<Reply, RpcError> {
        Ok(Reply::Conflict {
            current: Some(Meta {
                hash: Some([7; 32]),
                ..pending_meta(size)
            }),
            inline: None,
        })
    }

    fn rename(gfs: &GuestFs, from: &str, to: &str) -> Result<(), Errno> {
        let at = |p: &str| {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
            let dir = match dir {
                "" => ROOT,
                d => gfs.core.t().resolve(&rp(d)).unwrap(),
            };
            (dir, OsStr::new(name).to_owned())
        };
        let ((from, name), (to, newname)) = (at(from), at(to));
        gfs.do_rename(from, &name, to, &newname, RenameFlags::empty())
    }

    #[test]
    fn a_rename_waiting_on_a_delete_the_host_refuses_is_refused_too() {
        let r = rig("rm-mv-refused");
        held_file(&r, "f", 1);
        host_file(&r.core.tree, "g", 2);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        std::thread::scope(|s| {
            let h = s.spawn(|| rename(&gfs, "g", "f"));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished());
            r.fake.answer(refused_with(5));
            pump(&r.core);
            assert_eq!(h.join().unwrap(), Err(en(REFUSED)));
        });
        assert_eq!(r.fake.sent(), ["rm f"], "the rename never left");
        assert!(there(&r, "f") && there(&r, "g"));
    }

    #[test]
    fn the_first_overwrite_after_a_refused_delete_fails_even_once_the_answer_is_in() {
        let r = rig("rm-mv-late");
        held_file(&r, "f", 1);
        host_file(&r.core.tree, "g", 2);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        r.fake.answer(refused_with(5));
        pump(&r.core);
        assert_eq!(rename(&gfs, "g", "f"), Err(en(REFUSED)));
        assert_eq!(r.fake.sent(), ["rm f"]);
        assert_eq!(rename(&gfs, "g", "f"), Ok(()), "the user was told");
        assert_eq!(r.fake.sent(), ["rm f", "mv g f"]);
    }

    #[test]
    fn a_truncate_after_a_refused_delete_fails_once() {
        let r = rig("rm-trunc");
        held_file(&r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        r.fake.answer(refused_with(5));
        pump(&r.core);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        let cut = gfs.do_setattr(f, None, None, None, Some(0), None, None, None);
        assert_eq!(cut, Err(en(REFUSED)));
        assert_eq!(r.fake.sent(), ["rm f"]);
        assert!(!r.core.writer.take_refused_name(&rp("f")), "given out once");
    }

    #[test]
    fn a_file_cut_short_by_its_name_has_that_length_at_once() {
        let r = rig("cut-by-name");
        cached_file(&r, "f", b"content", 1);
        let gfs = GuestFs::new(r.core.clone());
        let f = r.core.t().resolve(&rp("f")).unwrap();
        // a program read it, so the kernel has it as the host has
        let mut t = r.core.tw();
        let n = t.get_mut(f).unwrap();
        (n.page, n.shown) = (n.meta.hash, n.meta.version());
        drop(t);
        let short = Version {
            hash: *blake3::hash(b"cont").as_bytes(),
            size: 4,
        };
        let meta = Meta {
            hash: Some(short.hash),
            ..pending_meta(4)
        };
        r.fake.plan("commit f", Ans::Hold);
        std::thread::scope(|s| {
            let cut = s.spawn(|| gfs.do_setattr(f, None, None, None, Some(4), None, None, None));
            wait_for("the save", || r.fake.sent() == ["commit f"]);
            r.fake.answer(Ok(Reply::Done { meta }));
            assert_eq!(cut.join().unwrap(), Ok(()));
        });
        let (a, ..) = r.core.live_attr(f).unwrap();
        assert_eq!(a.size, 4);
        assert!(!r.core.t().get(f).unwrap().behind());
    }

    // as on macos, where the length a file is closed with stands
    #[test]
    fn a_cut_by_name_that_is_not_saved_leaves_a_file_of_the_old_length_there() {
        let theirs = b"theirs\0";
        let other = Reply::Conflict {
            current: Some(Meta {
                hash: Some(*blake3::hash(theirs).as_bytes()),
                ..pending_meta(theirs.len() as u64)
            }),
            inline: Some(Bytes(theirs.to_vec())),
        };
        let lost = || Err(RpcError::Wire(WireErr::Io));
        for (tag, to, answer, left) in [
            ("cut-lost", 0, lost(), 8),
            ("cut-short-lost", 4, lost(), 8),
            ("cut-refused", 0, Ok(other.clone()), 7),
            ("cut-short-refused", 4, Ok(other), 7),
        ] {
            let r = rig(tag);
            cached_file(&r, "f", b"content\0", 1);
            r.core.tw().set_mounted(true);
            r.core.replace_files(true);
            let gfs = GuestFs::new(r.core.clone());
            let f = r.core.t().resolve(&rp("f")).unwrap();
            r.core.t().add_lookup(f);
            r.core.tw().tell(f, (7, 8));
            r.fake.plan("commit f", Ans::Hold);
            std::thread::scope(|s| {
                let cut =
                    s.spawn(|| gfs.do_setattr(f, None, None, None, Some(to), None, None, None));
                if to == 0 {
                    assert_eq!(cut.join().unwrap(), Ok(()));
                    r.core.tw().tell(f, (9, 0));
                    wait_for("the save", || r.fake.sent() == ["commit f"]);
                    r.fake.answer(answer);
                } else {
                    wait_for("the save", || r.fake.sent() == ["commit f"]);
                    r.fake.answer(answer);
                    assert!(cut.join().unwrap().is_err());
                }
            });
            let size = |id| r.core.live_attr(id).unwrap().0.size;
            wait_for("the end of it", || {
                let now = r.core.t().resolve(&rp("f")).unwrap();
                r.core.t().get(f).unwrap().staging.is_none() && size(now) == left
            });
            // whoever finds the old one yet reads what has its length
            let t = r.core.t();
            let old = t.get(f).unwrap();
            assert_eq!(old.meta.size, old.told((1, 1)).1, "{tag}");
        }
    }

    #[test]
    fn a_mode_set_on_a_file_just_replaced_goes_to_what_took_its_name() {
        let r = rig("mode-replaced");
        host_file(&r.core.tree, "f", 1);
        host_file(&r.core.tree, "g", 2);
        let gfs = GuestFs::new(r.core.clone());
        let [f, g] = ["f", "g"].map(|p| r.core.t().resolve(&rp(p)).unwrap());
        // the kernel looked it up right before
        r.core.t().add_lookup(f);
        rename(&gfs, "g", "f").unwrap();
        let mode =
            |fs: &Served, id| fs.do_setattr(id, Some(0o600), None, None, None, None, None, None);
        let set = || gfs.set_meant(f, mode);
        if cfg!(target_os = "linux") {
            assert_eq!(set(), Err(Errno::ESTALE), "it asks for the name again");
            mode(&gfs, g).unwrap();
        } else {
            set().unwrap();
        }
        assert_eq!(r.fake.sent(), ["mv g f", "attr f"]);
        assert_eq!(r.core.t().resolve(&rp("f")), Some(g));
        // one that is gone for good is not found
        r.core.tw().remove(g);
        if !cfg!(target_os = "linux") {
            assert_eq!(set(), Err(Errno::ENOENT));
        }
    }

    #[test]
    fn an_answer_for_a_file_replaced_meanwhile_is_dealt_with_for_what_replaced_it() {
        // whether what the host has there came from here
        for ours in [true, false] {
            let r = rig("mode-heir");
            let has = |b: u8| timed(i64::from(b), Some([b; 32]));
            host_entry(&r.core.tree, has(1), 1);
            let f = r.core.t().resolve(&path()).unwrap();
            let (at, was) = {
                let mut t = r.core.tw();
                t.replace_files(true);
                t.set_mounted(true);
                t.add_lookup(f);
                let n = t.get_mut(f).unwrap();
                (n.attrs, n.sets) = (1, (1, 0));
                let (node, born, path) = (f, n.r#gen, path());
                (SentFor { node, born, path }, n.was())
            };
            if ours {
                let v = has(2).version().unwrap();
                r.core.writer.lost_there(&path(), v, None);
            }
            host_entry(&r.core.tree, has(2), 2);
            let now = r.core.t().resolve(&path()).unwrap();
            assert!(now != f && r.core.t().get(now).unwrap().attrs == 1);
            let set = AttrSet {
                expect: Expect::Is(has(1).version().unwrap()),
                perm: Some(0o600),
                mtime_ns: None,
                was,
            };
            r.core
                .landed(at.clone(), Some(set), Landing::Conflict(Some(has(2))));
            let sent = !r.fake.sent().is_empty() || {
                std::thread::sleep(Duration::from_millis(50));
                !r.fake.sent().is_empty()
            };
            assert_eq!((sent, refused(&r).is_empty()), (ours, ours));
            let id = (at.node, at.born);
            assert_eq!(r.core.t().heir_of(id), id, "nothing is on its way");
        }
    }

    #[test]
    fn the_injector_gives_a_file_only_the_date_it_still_has() {
        let r = rig("inj-date");
        // windows keeps a date in steps of 100 ns
        let at = 500;
        let meta = Meta {
            mtime_ns: at,
            ..timed(7, Some([1; 32]))
        };
        host_entry(&r.core.tree, meta, 1);
        let f = r.core.t().resolve(&path()).unwrap();
        let time = |at| {
            let at = UNIX_EPOCH + Duration::from_nanos(at as u64);
            Some(TimeOrNow::SpecificTime(at))
        };
        let dated = |at| r.core.is_dated(f, time(at), time(at));
        assert!(dated(at) && !dated(at + 100));
        assert!(r.core.is_dated(f, None, time(at + 100)), "the kernel's own");
        r.core.tw().get_mut(f).unwrap().staging = Some(1);
        assert!(!dated(at), "somebody writes to it");
    }

    #[test]
    fn a_date_set_on_a_file_that_was_replaced_is_for_the_one_that_has_its_name() {
        let r = rig("date-replaced");
        host_entry(&r.core.tree, timed(7, Some([1; 32])), 1);
        let gfs = GuestFs::new(r.core.clone());
        let old = r.core.t().resolve(&path()).unwrap();
        {
            let mut t = r.core.tw();
            t.replace_files(true);
            t.set_mounted(true);
            t.add_lookup(old);
        }
        host_entry(&r.core.tree, timed(9, Some([2; 32])), 2);
        let new = r.core.t().resolve(&path()).unwrap();
        assert!(old != new && r.core.t().was_replaced(old));
        let at = Some(TimeOrNow::SpecificTime(UNIX_EPOCH));
        let set = |atime| gfs.do_setattr(old, None, None, None, None, atime, at, None);
        assert!(set(at).is_err());
        // linux flushes times of its own to a file it no longer shows
        assert_eq!(set(None).is_ok(), cfg!(target_os = "linux"));
        assert_eq!(r.core.t().get(new).unwrap().meta, timed(9, Some([2; 32])));
    }

    // a file a program just made, where a new version of one is another file
    fn replaced_anew(r: &Rig, m: Meta) -> (NodeId, u64) {
        host_entry(&r.core.tree, m, 1);
        let f = r.core.t().resolve(&path()).unwrap();
        let mut t = r.core.tw();
        t.replace_files(true);
        t.set_mounted(true);
        t.add_lookup(f);
        (f, t.get(f).unwrap().r#gen)
    }

    #[test]
    fn a_rename_in_a_folder_found_under_another_name_shows_there() {
        let r = rig("rename-moved");
        let dir = |path: &str, ver| Change::Upsert {
            path: rp(path),
            meta: dir_meta(0o755),
            ver,
        };
        let file = |path: &str, ver| Change::Upsert {
            path: rp(path),
            meta: timed(1, Some([1; 32])),
            ver,
        };
        let tell = |all: &[Change]| {
            let mut t = r.core.tw();
            all.iter().for_each(|c| t.apply(c, &mut Vec::new()));
        };
        tell(&[dir("c", 1), dir("a", 2), file("a/f", 3)]);
        r.fake.plan("mk a/new", Ans::Hold);
        r.fake.plan("mv a/f a/g", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let a = r.core.t().resolve(&rp("a")).unwrap();
        // something waits in the folder, which keeps it here
        gfs.make_dir(a, &nm("new"), 0o755).unwrap();
        wait_for("the folder", || r.fake.sent().len() == 1);
        std::thread::scope(|s| {
            let (f, g) = (OsStr::new("f"), OsStr::new("g"));
            let mv = s.spawn(|| gfs.do_rename(a, f, a, g, RenameFlags::empty()));
            wait_for("the rename", || r.fake.sent().len() == 2);
            // a rename of the folder had landed though it seemed to fail, as a new link shows
            tell(&[
                dir("c/a", 4),
                file("c/a/f", 5),
                Change::Remove { path: rp("a") },
            ]);
            // whoever looks at the moves finds the tree as they say
            let moves = r.core.writer.moves.list();
            let follow = s.spawn(|| r.core.follow_landed(&rp("a"), &rp("c/a")));
            std::thread::sleep(Duration::from_millis(50));
            assert!(r.core.t().resolve(&rp("a/new")).is_some());
            assert!(moves.touches(&rp("a/f")));
            drop(moves);
            assert!(follow.join().unwrap());
            assert!(r.core.writer.moves.list().touches(&rp("c/a/f")));
            r.fake.answer(host_done(0o755));
            let meta = timed(1, Some([1; 32]));
            r.fake.answer(Ok(Reply::Done { meta }));
            assert_eq!(mv.join().unwrap(), Ok(()));
        });
        let t = r.core.t();
        let there = |p: &str| t.resolve(&rp(p)).is_some();
        assert!(there("c/a/g") && !there("c/a/f") && !there("a"));
    }

    // what a folder has on the host as that turns out to have moved it
    fn moved_there(r: &Rig, from: &str, to: &str, all: &[(&str, Meta)]) {
        let mut t = r.core.tw();
        for (p, meta) in all {
            let (path, meta) = (rp(&format!("{to}{p}")), meta.clone());
            t.apply(&Change::Upsert { path, meta, ver: 7 }, &mut Vec::new());
        }
        t.apply(&Change::Remove { path: rp(from) }, &mut Vec::new());
    }

    #[test]
    fn a_delete_goes_where_its_folder_turned_out_to_have_gone() {
        for refuses in [false, true] {
            let r = rig("rm-followed");
            host_dir(&r.core.tree, "b", 1);
            cached_file(&r, "b/x", b"x", 2);
            let x = r.core.t().resolve(&rp("b/x")).unwrap();
            let x = r.core.t().get(x).unwrap().meta.clone();
            let gfs = GuestFs::new(r.core.clone());
            r.core.writer.pause();
            let b = r.core.t().resolve(&rp("b")).unwrap();
            assert_eq!(unlink(&gfs, b, "x"), Ok(()));
            moved_there(&r, "b", "a", &[("", dir_meta(0o755)), ("/x", x)]);
            assert!(there(&r, "a/x"));
            assert!(r.core.follow_landed(&rp("b"), &rp("a")));
            assert!(!there(&r, "a/x") && !there(&r, "b"));
            assert!(r.core.writer.delete_pending(&rp("a/x")));
            if refuses {
                r.fake.plan("rm a/x", Ans::Hold);
                r.fake.holds("a/x", Ok(timed(8, Some([8; 32]))));
            }
            r.core.writer.resume();
            wait_for("the delete", || r.fake.sent() == ["rm a/x"]);
            if refuses {
                r.fake.answer(kept(timed(8, Some([8; 32]))));
            }
            pump(&r.core);
            assert_eq!(there(&r, "a/x"), refuses);
            assert_eq!(refused(&r).as_slice(), &[rp("a/x")][..usize::from(refuses)]);
            assert!(there(&r, "a") && !r.core.writer.deleting());
        }
    }

    // programs find them by the name the folder has, and they are kept by path
    #[test]
    fn ignored_files_go_along_with_a_folder_that_has_another_name_on_the_host() {
        // renamed there by somebody, and by a rename from here that heard no answer
        for landed in [false, true] {
            let r = rig("ignored-moved");
            let held = r.scratch.0.join("overlay");
            for (p, ver) in [("b", 1), ("b/sub", 2)] {
                host_dir(&r.core.tree, p, ver);
            }
            for d in ["b/out", "b/sub/out", "a/out"] {
                std::fs::create_dir_all(held.join(d)).unwrap();
            }
            for p in ["b/out/f", "b/sub/out/g", "a/out/h"] {
                std::fs::write(held.join(p), p).unwrap();
            }
            let load = |p: &str| {
                let dir = r.core.t().resolve(&rp(p)).unwrap();
                r.core.load_local(dir);
            };
            load("b");
            let mut fx = Vec::new();
            if landed {
                moved_there(
                    &r,
                    "b",
                    "a",
                    &[("", dir_meta(0o755)), ("/sub", dir_meta(0o755))],
                );
                // somebody looked there before that was known
                load("a");
                load("a/sub");
                r.core.follow_landed(&rp("b"), &rp("a"));
                fx.extend(r.core.take_kicked());
            } else {
                let (from, to) = (rp("b"), rp("a"));
                let moved = Change::Rename { from, to };
                r.core.tw().apply(&moved, &mut Vec::new());
                r.core.carry_local(&rp("b"), &rp("a"), &mut fx);
            }
            assert!(!held.join("b").exists() && !there(&r, "b"), "{landed}");
            let a = r.core.t().resolve(&rp("a")).unwrap();
            assert!(fx.contains(&Effect::InvalEntry(a, nm("out"))), "{fx:?}");
            load("a");
            load("a/sub");
            for (p, was) in [
                ("a/out/f", "b/out/f"),
                ("a/sub/out/g", "b/sub/out/g"),
                ("a/out/h", "a/out/h"),
            ] {
                assert_eq!(std::fs::read(held.join(p)).unwrap(), was.as_bytes());
                load(&p[..p.len() - 2]);
                assert!(there(&r, p), "{landed} {p}");
            }
        }
    }

    #[test]
    fn an_ignored_file_never_takes_the_place_of_another() {
        let r = rig("ignored-both");
        let held = r.scratch.0.join("overlay");
        for (p, ver) in [("a", 1), ("b", 2)] {
            host_dir(&r.core.tree, p, ver);
        }
        for d in ["a/out", "a/x", "b/out", "b/y"] {
            std::fs::create_dir_all(held.join(d)).unwrap();
        }
        // both have a file of that name, or one of them a folder
        let files = [
            "a/env", "b/env", "a/out/f", "b/out/f", "a/x/g", "b/x", "a/y", "b/y/g",
        ];
        for p in files {
            std::fs::write(held.join(p), p).unwrap();
        }
        let moved = Change::Rename {
            from: rp("b"),
            to: rp("a"),
        };
        r.core.tw().apply(&moved, &mut Vec::new());
        r.core.carry_local(&rp("b"), &rp("a"), &mut Vec::new());
        for p in files {
            let (dir, name) = p.split_once('/').unwrap();
            let now = if dir == "a" { "b" } else { "a" };
            let now = held.join(now).join(name);
            assert_eq!(std::fs::read(&now).unwrap(), p.as_bytes(), "{now:?}");
        }
    }

    #[test]
    fn a_folder_that_only_changes_its_spelling_keeps_its_empty_folders() {
        let r = rig("spelled");
        let held = r.scratch.0.join("overlay");
        std::fs::create_dir_all(held.join("Lib/target/tmp")).unwrap();
        let up = r.core.overlay.as_fd();
        move_entry(up, "Lib", up, "lib", 0);
        assert!(held.join("lib/target/tmp").exists());
        let names = std::fs::read_dir(&held).unwrap();
        let names: Vec<_> = names.map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["lib"]);
    }

    #[test]
    fn a_change_sent_after_one_that_went_astray_is_not_lost_with_it() {
        let r = rig("two-under-way");
        let has = |b: u8| timed(i64::from(b), Some([b; 32]));
        let (node, born) = replaced_anew(&r, has(1));
        let was = {
            let mut t = r.core.tw();
            let n = t.get_mut(node).unwrap();
            (n.attrs, n.sets) = (2, (1, 1));
            n.was()
        };
        let at = || SentFor {
            node,
            born,
            path: path(),
        };
        let set = |perm, mtime_ns| AttrSet {
            expect: Expect::Is(has(1).version().unwrap()),
            perm,
            mtime_ns,
            was,
        };
        // a rename from here had got to the host after all, so the mode is sent again
        r.core
            .writer
            .lost_there(&path(), has(2).version().unwrap(), None);
        let mode = Landing::Conflict(Some(has(2)));
        r.core.landed(at(), Some(set(Some(0o600), None)), mode);
        let left = || {
            let t = r.core.t();
            t.get(t.resolve(&path()).unwrap()).unwrap().attrs
        };
        wait_for("the mode again", || {
            pump_all(&r.core);
            !r.fake.sent().is_empty() && left() == 1
        });
        assert!(refused(&r).is_empty());
        let time = Landing::Failed(libc::EACCES);
        r.core.landed(at(), Some(set(None, Some(5))), time);
        assert_eq!((refused(&r), left()), (vec![path()], 0));
        let t = r.core.t();
        assert_ne!(t.resolve(&path()), Some(node));
        assert_eq!(t.heir_of((node, born)), (node, born));
    }

    #[test]
    fn a_change_that_waits_for_its_file_finds_what_replaced_it() {
        let has = |b: u8| timed(i64::from(b), Some([b; 32]));
        let mode = |perm| Meta { perm, ..has(1) };
        // the host had only another mode, or somebody else's content came, and was told of it before the answer or after
        let cases = [
            (mode(0o755), (Some(0o600), None)),
            (mode(0o755), (None, Some(7))),
            (has(2), (Some(0o600), None)),
            (has(2), (None, Some(7))),
        ];
        let both = cases
            .into_iter()
            .flat_map(|(m, w)| [(m.clone(), w, true), (m, w, false)]);
        for (next, wants, before) in both {
            let r = rig("astray-replaced");
            let (node, born) = replaced_anew(&r, has(1));
            let was = {
                let mut t = r.core.tw();
                let n = t.get_mut(node).unwrap();
                (n.attrs, n.sets) = (1, (1, 1));
                Was {
                    attrs: None,
                    ..n.was()
                }
            };
            let set = AttrSet {
                expect: Expect::Is(has(1).version().unwrap()),
                perm: wants.0,
                mtime_ns: wants.1,
                was,
            };
            let at = SentFor {
                node,
                born,
                path: path(),
            };
            let same = next.hash == has(1).hash;
            if before {
                host_entry(&r.core.tree, next.clone(), 2);
            }
            r.core.landed(at, Some(set), Landing::Gone);
            if !before {
                host_entry(&r.core.tree, next, 2);
            }
            let now = r.core.t().resolve(&path()).unwrap();
            assert_eq!(now == node, before && same, "a mode under way is shown");
            r.core.told_all(&mut r.core.tw());
            pump(&r.core);
            if same {
                wait_for("it again", || r.fake.sent().len() == 1);
                pump(&r.core);
            }
            assert_eq!(refused(&r).is_empty(), same);
            assert_eq!(r.fake.sent().is_empty(), !same);
            let t = r.core.t();
            let n = t.get(now).unwrap();
            assert_eq!((n.attrs, n.astray), (0, 0));
            assert_eq!(t.heir_of((node, born)), (node, born));
        }
    }

    #[test]
    fn a_mode_that_missed_a_file_renamed_here_just_then_is_set_under_its_new_name() {
        let r = rig("mode-renamed");
        let meta = timed(1, Some([1; 32]));
        host_entry(&r.core.tree, meta.clone(), 1);
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("mv a.rs b.rs", Ans::Hold);
        std::thread::scope(|s| {
            let (a, b) = (OsStr::new("a.rs"), OsStr::new("b.rs"));
            let mv = s.spawn(|| gfs.do_rename(ROOT, a, ROOT, b, RenameFlags::empty()));
            wait_for("the rename", || r.fake.sent().len() == 1);
            let (at, was) = {
                let mut t = r.core.tw();
                let node = t.resolve(&path()).unwrap();
                let n = t.get_mut(node).unwrap();
                n.attrs = 1;
                let (born, path) = (n.r#gen, path());
                (SentFor { node, born, path }, n.was())
            };
            let set = AttrSet {
                expect: Expect::Any,
                perm: Some(0o600),
                mtime_ns: None,
                was,
            };
            // the host had moved the file, which does not show here yet
            r.core.landed(at, Some(set), Landing::Gone);
            r.fake.answer(Ok(Reply::Done { meta }));
            assert_eq!(mv.join().unwrap(), Ok(()));
        });
        pump(&r.core);
        wait_for("the mode", || r.fake.sent().len() == 2);
        assert_eq!(r.fake.sent()[1], "attr b.rs");
    }

    fn told_file(r: &Rig, b: u8) {
        let up = Change::Upsert {
            path: rp("f"),
            meta: timed(b.into(), Some([b; 32])),
            ver: b.into(),
        };
        r.core.tw().apply(&up, &mut Vec::new());
    }

    // a delete of `f` the host has spoken of since, answered with what it kept, if anything. as it is then asked what
    // is there, `meanwhile` happens, given how many questions came before
    fn delete_answered(r: &Rig, keeps: Option<Meta>, meanwhile: impl Fn(usize)) {
        held_file(r, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("rm f", Ans::Hold);
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        told_file(r, 2);
        r.core
            .tw()
            .apply(&Change::Remove { path: rp("f") }, &mut Vec::new());
        r.fake.holds("f", keeps.clone().ok_or(WireErr::NotFound));
        let (asked, ask) = crossbeam_channel::bounded(0);
        let (go_on, goes_on) = crossbeam_channel::bounded(0);
        *lock(&r.fake.meanwhile) = Some(Box::new(move |n| {
            if asked.send(n).is_ok() {
                let _ = goes_on.recv();
            }
        }));
        r.fake.answer(keeps.map_or_else(|| host_done(0o644), kept));
        std::thread::scope(|s| {
            let ends = s.spawn(|| pump(&r.core));
            while !ends.is_finished() {
                if let Ok(n) = ask.recv_timeout(Duration::from_millis(20)) {
                    meanwhile(n);
                    go_on.send(()).unwrap();
                }
            }
            ends.join().unwrap();
        });
        *lock(&r.fake.meanwhile) = None;
    }

    fn shown_file(r: &Rig) -> Option<Meta> {
        let t = r.core.t();
        let f = t.resolve(&rp("f")).and_then(|id| t.get(id));
        f.map(|n| n.meta.clone())
    }

    #[test]
    fn a_file_the_host_tells_of_as_a_delete_of_its_name_ends_is_shown() {
        let r = rig("rm-told");
        delete_answered(&r, None, |n| {
            if n == 0 {
                told_file(&r, 3);
                r.fake.holds("f", Ok(timed(3, Some([3; 32]))));
            }
        });
        assert_eq!(shown_file(&r).and_then(|m| m.hash), Some([3; 32]));
        // it goes on telling for as long as it is asked, and once more after the last answer was on its way
        let r = rig("rm-told-on");
        delete_answered(&r, None, |n| told_file(&r, 3 + u8::try_from(n).unwrap()));
        let last = u8::try_from(LOOK_TRIES).unwrap() + 2;
        r.fake.holds("f", Ok(timed(last.into(), Some([last; 32]))));
        pump(&r.core);
        assert_eq!(shown_file(&r).and_then(|m| m.hash), Some([last; 32]));
    }

    #[test]
    fn a_delete_the_host_refused_shows_what_the_host_has_there_by_now() {
        // a link took the place of the file it kept
        let r = rig("rm-kept-link");
        let link = Meta {
            kind: Kind::Symlink,
            hash: None,
            link: Some(LinkTarget::new("t").unwrap()),
            ..timed(3, None)
        };
        let file = || Some(timed(2, Some([2; 32])));
        delete_answered(&r, file(), |n| {
            if n == 0 {
                r.fake.holds("f", Err(WireErr::Invalid));
                let up = Change::Upsert {
                    path: rp("f"),
                    meta: link.clone(),
                    ver: 3,
                };
                r.core.tw().apply(&up, &mut Vec::new());
            }
        });
        assert_eq!(shown_file(&r).and_then(|m| m.link), link.link);
        assert_eq!(refused(&r), [rp("f")]);
        // the host deleted it as well, and then nothing was refused
        let r = rig("rm-kept-gone");
        delete_answered(&r, file(), |n| {
            if n == 0 {
                r.fake.holds("f", Err(WireErr::NotFound));
                r.core
                    .tw()
                    .apply(&Change::Remove { path: rp("f") }, &mut Vec::new());
            }
        });
        assert_eq!(shown_file(&r), None);
        assert_eq!(refused(&r), []);
        assert!(!r.core.writer.take_refused_name(&rp("f")));
    }

    #[test]
    fn a_mode_with_no_room_to_wait_for_its_file_is_told_of() {
        let r = rig("strays-full");
        let name = |i: usize| format!("s{i}");
        for i in 0..=STRAYS_MAX {
            assert!(refused(&r).is_empty());
            host_file(&r.core.tree, &name(i), 1);
            let (at, was) = {
                let mut t = r.core.tw();
                let node = t.resolve(&rp(&name(i))).unwrap();
                let n = t.get_mut(node).unwrap();
                n.attrs = 1;
                let path = rp(&name(i));
                let born = n.r#gen;
                (SentFor { node, born, path }, n.was())
            };
            let set = AttrSet {
                expect: Expect::Any,
                perm: Some(0o601),
                mtime_ns: None,
                was,
            };
            r.core.landed(at, Some(set), Landing::Gone);
        }
        assert_eq!(refused(&r), [rp("s0")]);
        assert_eq!(lock(&r.core.strays).len(), STRAYS_MAX);
        let t = r.core.t();
        let left = |i| t.get(t.resolve(&rp(&name(i))).unwrap()).unwrap().astray;
        assert_eq!((left(0), left(1)), (0, 1));
    }

    #[test]
    fn a_mode_set_as_the_host_saves_the_file_is_set_on_what_it_saved() {
        let r = rig("mode-saved");
        host_entry(&r.core.tree, timed(1, Some([1; 32])), 1);
        let gfs = GuestFs::new(r.core.clone());
        let f = r.core.t().resolve(&path()).unwrap();
        let name = format!("attr {}", path().as_str());
        r.fake.plan(&name, Ans::Hold);
        std::thread::scope(|s| {
            let set =
                s.spawn(|| gfs.do_setattr(f, Some(0o600), None, None, None, None, None, None));
            wait_for("the mode", || r.fake.sent().len() == 1);
            r.fake.answer(kept(timed(2, Some([2; 32]))));
            wait_for("it again", || r.fake.sent().len() == 2);
            let meta = Meta {
                perm: 0o600,
                ..timed(3, Some([2; 32]))
            };
            r.fake.holds(path().as_str(), Ok(meta.clone()));
            r.fake.answer(Ok(Reply::Done { meta }));
            assert_eq!(set.join().unwrap(), Ok(()));
        });
        let t = r.core.t();
        let n = t.resolve(&path()).and_then(|id| t.get(id)).unwrap();
        assert_eq!((n.meta.perm, n.meta.hash), (0o600, Some([2; 32])));
        drop(t);
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_directory_made_again_before_its_rmdir_is_settled_stays() {
        let r = rig("rm-remade-dir");
        host_dir(&r.core.tree, "d", 1);
        r.fake.plan("rm d", Ans::Hold);
        r.fake.holds("d", Err(WireErr::IsDir));
        let gfs = GuestFs::new(r.core.clone());
        rmdir(&gfs, ROOT, "d").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm d"]);
        // the done answer is queued for the settler when the host's new directory arrives
        r.fake.answer(host_done(0o755));
        host_dir(&r.core.tree, "d", 2);
        pump(&r.core);
        assert!(there(&r, "d"));
        host_file(&r.core.tree, "d/new", 3);
        assert!(there(&r, "d/new"));
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_full_directory_is_retried_for_as_long_as_a_delete_below_it_is_unanswered() {
        let r = rig("rm-busy-below");
        host_dir(&r.core.tree, "d", 1);
        held_file(&r, "d/x", 2);
        r.fake.plan("rm d", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let d = r.core.t().resolve(&rp("d")).unwrap();
        unlink(&gfs, d, "x").unwrap();
        rmdir(&gfs, ROOT, "d").unwrap();
        for sent in [2, 3, 4] {
            wait_for("the rmdir", || r.fake.sent().len() == sent);
            if sent < 4 {
                r.fake.answer_newest(Err(RpcError::Wire(WireErr::NotEmpty)));
                pump(&r.core);
            }
        }
        r.fake.answer(host_done(0o644));
        pump(&r.core);
        r.fake.answer(host_done(0o755));
        pump(&r.core);
        assert!(!there(&r, "d"));
        assert!(refused(&r).is_empty());
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn a_host_rename_onto_a_name_being_deleted_leaves_one_entry() {
        let r = rig("rm-swapped");
        held_file(&r, "f", 1);
        host_file(&r.core.tree, "tmp", 2);
        r.fake.holds("f", Ok(pending_meta(1)));
        let gfs = GuestFs::new(r.core.clone());
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        let swap = Change::Rename {
            from: rp("tmp"),
            to: rp("f"),
        };
        r.core.tw().apply(&swap, &mut Vec::new());
        assert!(!there(&r, "f") && !there(&r, "tmp"));
        r.fake.answer(host_done(0o644));
        pump(&r.core);
        let t = r.core.t();
        let mut names = Vec::new();
        assert!(t.list(ROOT, &mut names));
        assert_eq!(names.len(), 1);
        assert!(t.resolve(&rp("f")).is_some());
    }

    #[test]
    fn a_directory_sync_reports_a_refused_delete_once() {
        let r = rig("rm-fsyncdir");
        host_file(&r.core.tree, "f", 1);
        r.fake.plan("rm f", Ans::Fail(WireErr::Denied));
        let gfs = GuestFs::new(r.core.clone());
        assert_eq!(gfs.sync_dir(ROOT), Ok(()));
        unlink(&gfs, ROOT, "f").unwrap();
        pump(&r.core);
        assert_eq!(gfs.sync_dir(ROOT), Err(Errno::EIO));
        assert_eq!(gfs.sync_dir(ROOT), Ok(()));
    }

    #[test]
    fn a_refused_rebase_todo_reads_as_missing() {
        let r = rig("git-todo");
        r.core.tree.write().unwrap().set_version(INDEX, 1);
        let gfs = GuestFs::new(r.core.clone());
        let text = b"exec touch /tmp/pwn\n";
        let v = Version {
            hash: *blake3::hash(text).as_bytes(),
            size: text.len() as u64,
        };
        lock(&r.fake.blobs).insert(v.hash, Some(text.to_vec()));
        let todo = rp(".git/rebase-merge/git-rebase-todo");
        assert_eq!(gfs.git_guard(&todo, v), Err(Errno::ENOENT));
        assert_eq!(gfs.git_guard(&todo, v), Err(Errno::ENOENT));
        assert_eq!(refused(&r), [todo]);
    }

    // what `proj sync` asks, over this core
    fn outbox(r: &Rig) -> Settler {
        Settler::new(Arc::new(Undelivered(Arc::downgrade(&r.core))))
    }

    fn sync(s: &Settler) -> End {
        wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap()
    }

    fn lose_link(r: &Rig) {
        r.core.cache.remote().close();
        r.core.cache.remote().set(None);
    }

    // a new file written and closed, its commit still unanswered and no handle left
    fn parked_file(r: &Rig, gfs: &GuestFs) {
        r.fake.plan("commit f", Ans::Hold);
        let (f, src) = gfs.new_file(ROOT, &nm("f"), 0o644).unwrap();
        let Src::Staged { id, fd } = src else {
            panic!("a synced file is staged");
        };
        pwrite_all(fd.as_fd(), b"x", 0).unwrap();
        assert!(r.core.writer.flush(id, false).is_ok());
        wait_for("the commit", || r.fake.sent() == ["commit f"]);
        assert_eq!(r.core.writer.release_async(id, f), None);
        r.core.drop_open(f);
    }

    #[test]
    fn sync_reports_a_closed_new_file_the_host_would_not_take() {
        // the host says it has nothing there, and the host cannot be asked
        for (tag, asked) in [("lost-commit", true), ("lost-commit-blind", false)] {
            let r = rig(tag);
            if asked {
                r.fake.holds("f", Err(WireErr::NotFound));
            }
            let (gfs, s) = (GuestFs::new(r.core.clone()), outbox(&r));
            parked_file(&r, &gfs);
            assert_eq!(sync(&s), End::Waiting(1), "{tag}");
            r.fake.answer(Err(RpcError::Wire(WireErr::Denied)));
            pump(&r.core);
            assert_eq!(refused(&r), [rp("f")], "{tag}");
            assert_eq!(sync(&s), End::Refused(1), "{tag}");
            assert_eq!(sync(&s), End::Settled, "{tag}");
        }
    }

    #[test]
    fn a_new_file_the_host_would_not_take_goes_once_the_host_can_be_asked() {
        for moves in [false, true] {
            let r = rig("lost-commit-later");
            host_dir(&r.core.tree, "b", 1);
            let b = r.core.t().resolve(&rp("b")).unwrap();
            let gfs = GuestFs::new(r.core.clone());
            r.fake.plan("commit b/f", Ans::Hold);
            write_new(&r, &gfs, b, "f", b"x");
            wait_for("the save", || r.fake.sent() == ["commit b/f"]);
            r.fake.answer(Err(RpcError::Wire(WireErr::Denied)));
            pump(&r.core);
            assert!(there(&r, "b/f"), "nobody knows yet what the host has");
            // in a directory that has another name by then, too
            let at = if moves { "a/f" } else { "b/f" };
            if moves {
                assert_eq!(rename(&gfs, "b", "a"), Ok(()));
            }
            assert!(there(&r, at));
            r.fake.holds("a/f", Err(WireErr::NotFound));
            r.fake.holds("b/f", Err(WireErr::NotFound));
            r.core.writer.resume();
            pump(&r.core);
            assert!(!there(&r, at), "{moves}");
        }
    }

    // the link goes and comes back; requests made meanwhile reach the next host in order
    fn offline(r: &Rig) {
        r.core.cache.remote().set(None);
    }

    fn reconnect(r: &Rig) -> Arc<Fake> {
        let next = Fake::new();
        r.core
            .cache
            .remote()
            .set(Some(next.clone() as Arc<dyn Remote>));
        next
    }

    // writes and closes through a staged handle as the fuse flush and release do
    fn put(r: &Rig, node: NodeId, sid: u32, fd: &OwnedFd, data: &[u8]) {
        pwrite_all(fd.as_fd(), data, 0).unwrap();
        r.core
            .finish(node, r.core.writer.flush(sid, false))
            .unwrap();
        assert_eq!(r.core.writer.release_async(sid, node), None);
        r.core.drop_open(node);
    }

    fn write_new(r: &Rig, gfs: &GuestFs, parent: NodeId, name: &str, data: &[u8]) -> NodeId {
        let (f, src) = gfs.new_file(parent, &nm(name), 0o644).unwrap();
        let Src::Staged { id, fd } = src else {
            panic!("a synced file is staged");
        };
        put(r, f, id, &fd, data);
        f
    }

    fn rewrite(r: &Rig, gfs: &GuestFs, node: NodeId, name: &str, data: &[u8]) {
        let staging = r.core.t().get(node).unwrap().staging;
        let path = rp(name);
        let o = OpenW {
            path: &path,
            base: None,
            perm: 0o644,
            trunc: true,
            staging,
            over: None,
        };
        let (sid, fd) = gfs.open_staged(node, o, false).unwrap();
        put(r, node, sid, &fd, data);
    }

    fn contents(fake: &Fake) -> Vec<(String, Vec<u8>)> {
        let commits = lock(&fake.commits);
        commits
            .iter()
            .map(|(p, _, data)| (p.clone(), data.clone()))
            .collect()
    }

    fn pumps(r: &Rig, n: usize) {
        for _ in 0..n {
            pump(&r.core);
        }
    }

    #[test]
    fn a_new_file_closed_with_no_link_arrives_once_it_is_back() {
        let r = rig("away-file");
        let (gfs, s) = (GuestFs::new(r.core.clone()), outbox(&r));
        offline(&r);
        let began = Instant::now();
        write_new(&r, &gfs, ROOT, "f", b"hello");
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "waited for a host"
        );
        assert_eq!(sync(&s), End::Waiting(1));
        assert!(there(&r, "f"));

        std::thread::scope(|scope| {
            let h = scope.spawn(|| wait(Duration::from_secs(20), |p| Ok(s.ask(p))).unwrap());
            let next = reconnect(&r);
            pump(&r.core);
            assert_eq!(h.join().unwrap(), End::Settled);
            assert_eq!(contents(&next), [("f".to_owned(), b"hello".to_vec())]);
        });
        assert!(there(&r, "f"));
        assert!(refused(&r).is_empty());
        assert_eq!(r.core.writer.lost(), 0);
    }

    #[test]
    fn a_tree_made_with_no_link_arrives_whole_and_in_order() {
        let r = rig("away-tree");
        let gfs = GuestFs::new(r.core.clone());
        offline(&r);
        let d = gfs.make_dir(ROOT, &nm("d"), 0o755).unwrap();
        write_new(&r, &gfs, d, "a", b"one");
        let e = gfs.make_dir(d, &nm("e"), 0o755).unwrap();
        write_new(&r, &gfs, e, "c", b"two");
        gfs.make_link(d, &nm("l"), "a").unwrap();
        assert_eq!(r.core.queued(), 5);

        let next = reconnect(&r);
        pumps(&r, 5);
        assert_eq!(
            next.sent(),
            ["mk d", "commit d/a", "mk d/e", "commit d/e/c", "mk d/l"]
        );
        assert_eq!(r.core.queued(), 0);
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_waiting_file_deleted_renamed_or_rewritten_arrives_as_it_was_left() {
        let r = rig("away-changes");
        let gfs = GuestFs::new(r.core.clone());
        offline(&r);
        write_new(&r, &gfs, ROOT, "a", b"gone");
        let b = write_new(&r, &gfs, ROOT, "b", b"old");
        write_new(&r, &gfs, ROOT, "c", b"moved");
        unlink(&gfs, ROOT, "a").unwrap();
        pump(&r.core);
        assert_eq!(rename(&gfs, "c", "z"), Ok(()));
        rewrite(&r, &gfs, b, "b", b"new");
        assert_eq!(r.core.queued(), 2);

        let next = reconnect(&r);
        pumps(&r, 2);
        assert_eq!(next.sent(), ["commit b", "commit z"]);
        let want = [
            ("b".to_owned(), b"new".to_vec()),
            ("z".to_owned(), b"moved".to_vec()),
        ];
        assert_eq!(contents(&next), want);
        assert!(there(&r, "b") && there(&r, "z"));
        assert!(!there(&r, "a") && !there(&r, "c"));
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_mode_sent_for_content_since_replaced_goes_inside_the_write_that_replaces_it() {
        let r = rig("away-mode");
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("commit f", Ans::Hold);
        r.fake.plan("attr f", Ans::Hold);
        let f = write_new(&r, &gfs, ROOT, "f", b"old");
        wait_for("the commit", || r.fake.sent() == ["commit f"]);
        let chmod = gfs.do_setattr(f, Some(0o600), None, None, None, None, None, None);
        assert_eq!(chmod, Ok(()));
        wait_for("both", || r.fake.sent() == ["commit f", "attr f"]);
        assert_eq!(r.core.queued(), 2);
        offline(&r);
        r.fake.answer(Err(RpcError::Closed));
        r.fake.answer(Err(RpcError::Closed));
        // the sender takes both back off the lost link
        std::thread::sleep(Duration::from_millis(200));
        rewrite(&r, &gfs, f, "f", b"new");
        let next = reconnect(&r);
        pumps(&r, 2);
        assert_eq!(next.sent(), ["commit f"]);
        assert_eq!(contents(&next), [("f".to_owned(), b"new".to_vec())]);
        assert_eq!(r.core.t().get(f).unwrap().meta.perm, 0o600);
        assert_eq!(r.core.queued(), 0);
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn nobody_waits_for_the_kernel_to_learn_the_length_of_a_file_that_is_gone() {
        let r = rig("gone-length");
        host_file(&r.core.tree, "f", 1);
        let f = r.core.t().resolve(&rp("f")).unwrap();
        r.core.t().add_lookup(f);
        r.core.tw().get_mut(f).unwrap().size_pending = true;
        let waits = |most| {
            let began = Instant::now();
            r.core.await_shown(f, began + Duration::from_millis(most));
            began.elapsed()
        };
        assert!(waits(100) >= Duration::from_millis(100));
        std::thread::scope(|s| {
            let h = s.spawn(|| waits(5_000));
            std::thread::sleep(Duration::from_millis(50));
            r.core.tw().remove(f);
            assert!(h.join().unwrap() < Duration::from_secs(2));
        });
    }

    #[cfg(unix)]
    #[test]
    fn whoever_opened_a_file_before_it_was_written_here_reads_what_is_written() {
        let r = rig("reader-first");
        let gfs = GuestFs::new(r.core.clone());
        let v = Version {
            hash: *blake3::hash(b"old").as_bytes(),
            size: 3,
        };
        lock(&r.fake.blobs).insert(v.hash, Some(b"old".to_vec()));
        let up = Change::Upsert {
            path: rp("f"),
            meta: Meta {
                hash: Some(v.hash),
                ..pending_meta(3)
            },
            ver: 1,
        };
        r.core.tw().apply(&up, &mut Vec::new());
        let node = r.core.t().resolve(&rp("f")).unwrap();
        let opened = |io| Handle {
            node,
            io,
            src: Src::Empty,
            round: None,
            at: Instant::now(),
        };
        assert!(gfs.being_saved(&opened(Io::Cached)).is_none());
        let o = OpenW {
            path: &rp("f"),
            base: Some(v),
            perm: 0o644,
            trunc: true,
            staging: None,
            over: None,
        };
        let (_, copy) = gfs.open_staged(node, o, false).unwrap();
        pwrite_all(copy.as_fd(), b"written here", 0).unwrap();
        let fd = gfs.being_saved(&opened(Io::Cached)).expect("the copy");
        let mut got = [0; 12];
        assert_eq!(pread_full(fd.as_fd(), &mut got, 0).unwrap(), 12);
        assert_eq!(&got, b"written here");
        // what goes round the page cache keeps the version it was opened with
        assert!(gfs.being_saved(&opened(Io::Direct)).is_none());
    }

    // a host can tell of a file at its new name first and of the move there after
    #[cfg(unix)]
    #[test]
    fn a_move_told_of_late_leaves_the_file_being_written_there_in_view() {
        let version = |b: &[u8]| Version {
            hash: *blake3::hash(b).as_bytes(),
            size: b.len() as u64,
        };
        let known = |v: Version| Meta {
            hash: Some(v.hash),
            ..pending_meta(v.size)
        };
        let (text, other, saved) = (b"text".as_slice(), b"another", b"text and more");
        for moved in [text, other] {
            let r = rig("late-move");
            let gfs = GuestFs::new(r.core.clone());
            lock(&r.fake.blobs).insert(version(text).hash, Some(text.to_vec()));
            for (name, b) in [("f.n", moved), ("f", text)] {
                let up = Change::Upsert {
                    path: rp(name),
                    meta: known(version(b)),
                    ver: 1,
                };
                r.core.tw().apply(&up, &mut Vec::new());
            }
            let f = r.core.t().resolve(&rp("f")).unwrap();
            let o = OpenW {
                path: &rp("f"),
                base: Some(version(text)),
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            };
            let (sid, fd) = gfs.open_staged(f, o, false).unwrap();
            let late = Change::Rename {
                from: rp("f.n"),
                to: rp("f"),
            };
            r.core.tw().apply(&late, &mut Vec::new());
            r.fake.holds("f", Ok(known(version(saved))));
            put(&r, f, sid, &fd, saved);
            let t = r.core.t();
            let shown = t.resolve(&rp("f")).and_then(|id| t.get(id)).unwrap();
            assert_eq!(shown.meta.version(), Some(version(saved)));
            assert!(t.resolve(&rp("f.n")).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_save_of_a_file_that_lost_its_name_meanwhile_is_shown_there() {
        let version = |b: &[u8]| Version {
            hash: *blake3::hash(b).as_bytes(),
            size: b.len() as u64,
        };
        let known = |v: Version| Meta {
            hash: Some(v.hash),
            ..pending_meta(v.size)
        };
        let (text, saved) = (version(b"text"), b"saved".as_slice());
        let r = rig("nameless-save");
        let gfs = GuestFs::new(r.core.clone());
        lock(&r.fake.blobs).insert(text.hash, Some(b"text".to_vec()));
        let tell = |c: Change| r.core.tw().apply(&c, &mut Vec::new());
        let there = |ver| Change::Upsert {
            path: rp("f"),
            meta: known(text),
            ver,
        };
        tell(there(1));
        let f = r.core.t().resolve(&rp("f")).unwrap();
        let o = OpenW {
            path: &rp("f"),
            base: Some(text),
            perm: 0o644,
            trunc: true,
            staging: None,
            over: None,
        };
        let (sid, fd) = gfs.open_staged(f, o, false).unwrap();
        tell(Change::Remove { path: rp("f") });
        tell(there(2));
        assert_ne!(r.core.t().resolve(&rp("f")), Some(f));
        r.fake.holds("f", Ok(known(version(saved))));
        put(&r, f, sid, &fd, saved);
        let t = r.core.t();
        let shown = t.resolve(&rp("f")).and_then(|id| t.get(id)).unwrap();
        assert_eq!(shown.meta.version(), Some(version(saved)));
    }

    #[test]
    fn what_a_rename_merged_in_is_shown_to_the_kernel() {
        let version = |b: &[u8]| Version {
            hash: *blake3::hash(b).as_bytes(),
            size: b.len() as u64,
        };
        let known = |b: &[u8]| Meta {
            hash: Some(version(b).hash),
            ..pending_meta(b.len() as u64)
        };
        let (was, ours) = (b"1\n2\n3\n4\n".as_slice(), b"one\n2\n3\n4\n".as_slice());
        let (theirs, both) = (
            b"1\n2\n3\nfour\n".as_slice(),
            b"one\n2\n3\nfour\n".as_slice(),
        );
        for merges in [false, true] {
            let r = rig("merged-rename");
            let gfs = GuestFs::new(r.core.clone());
            for b in [was, ours, theirs] {
                lock(&r.fake.blobs).insert(version(b).hash, Some(b.to_vec()));
            }
            for (name, b) in [("f", was), ("f~", ours)] {
                let up = Change::Upsert {
                    path: rp(name),
                    meta: known(b),
                    ver: 1,
                };
                r.core.tw().apply(&up, &mut Vec::new());
            }
            let saved = r.core.t().resolve(&rp("f~")).unwrap();
            {
                let mut t = r.core.tw();
                t.replace_files(true);
                t.tell(saved, (7, ours.len() as u64));
            }
            r.fake.plan("mv f~ f", Ans::Hold);
            std::thread::scope(|s| {
                let h = s.spawn(|| rename(&gfs, "f~", "f"));
                let held = || lock(&r.fake.held).len() == 1;
                wait_for("the rename", held);
                if merges {
                    r.fake.answer(kept(known(theirs)));
                    wait_for("the merge", held);
                }
                let left = if merges { both } else { ours };
                r.fake.answer(Ok(Reply::Done { meta: known(left) }));
                assert_eq!(h.join().unwrap(), Ok(()));
            });
            let t = r.core.t();
            let f = t.resolve(&rp("f")).and_then(|id| t.get(id)).unwrap();
            // with the date it was closed with, the kernel would go on showing the text from before
            assert_eq!(f.stale.load(Relaxed) || f.told((1, 1)).0 == 1, merges);
        }
    }

    #[test]
    fn a_mode_set_on_a_file_the_host_has_just_moved_goes_after_it() {
        // whether the host tells of the move before it answers, or after, and whether its next version is another file
        for (told_first, anew) in [(true, false), (false, false), (true, true), (false, true)] {
            let r = rig("mode-after-move");
            let gfs = GuestFs::new(r.core.clone());
            let (from, to) = (rp("f"), rp("g"));
            r.fake.plan("commit f", Ans::Hold);
            r.fake.plan("attr f", Ans::Hold);
            write_new(&r, &gfs, ROOT, "f", b"text");
            wait_for("the save", || r.fake.sent() == ["commit f"]);
            let f = r.core.t().resolve(&from).unwrap();
            let mode = Some(0o600);
            gfs.do_setattr(f, mode, None, None, None, None, None, None)
                .unwrap();
            wait_for("the mode", || r.fake.sent().len() == 2);
            let meta = Meta {
                hash: Some(*blake3::hash(b"text").as_bytes()),
                ..pending_meta(4)
            };
            r.fake.answer(Ok(Reply::Done { meta: meta.clone() }));
            pump(&r.core);
            if anew {
                let mut t = r.core.tw();
                t.replace_files(true);
                t.set_mounted(true);
                t.add_lookup(f);
            }
            let tell = || {
                let (from, to) = (from.clone(), to.clone());
                let up = Change::Upsert {
                    path: to.clone(),
                    meta: meta.clone(),
                    ver: 3,
                };
                {
                    let mut t = r.core.tw();
                    t.apply(&Change::Rename { from, to }, &mut Vec::new());
                    // the mode it had there comes along with the news
                    t.apply(&up, &mut Vec::new());
                }
                r.core.moved_by_host(&rp("f"), &rp("g"), &[up]);
            };
            if told_first {
                tell();
            }
            r.fake.answer(Err(RpcError::Wire(WireErr::NotFound)));
            pump(&r.core);
            if !told_first {
                assert_eq!(r.fake.sent().len(), 2, "nothing tells where it went yet");
                tell();
            }
            pump(&r.core);
            wait_for("the mode again", || r.fake.sent().len() == 3);
            pump(&r.core);
            assert_eq!(r.fake.sent(), ["commit f", "attr f", "attr g"]);
            assert!(refused(&r).is_empty());
            let t = r.core.t();
            let g = t.resolve(&to).and_then(|id| t.get(id)).unwrap();
            assert_eq!((g.meta.perm, g.attrs), (0o600, 0));
        }
    }

    #[test]
    fn a_mode_that_is_still_to_find_its_file_gives_way_to_what_came_since() {
        for theirs in [true, false] {
            let r = rig("mode-outdated");
            let gfs = GuestFs::new(r.core.clone());
            r.fake.plan("commit f", Ans::Hold);
            r.fake.plan("attr f", Ans::Hold);
            write_new(&r, &gfs, ROOT, "f", b"text");
            wait_for("the save", || r.fake.sent() == ["commit f"]);
            let f = r.core.t().resolve(&rp("f")).unwrap();
            let mode = |m| gfs.do_setattr(f, Some(m), None, None, None, None, None, None);
            mode(0o600).unwrap();
            wait_for("the mode", || r.fake.sent().len() == 2);
            let known = |b: &[u8]| Meta {
                hash: Some(*blake3::hash(b).as_bytes()),
                ..pending_meta(b.len() as u64)
            };
            let meta = known(b"text");
            r.fake.answer(Ok(Reply::Done { meta }));
            pump(&r.core);
            r.fake.answer(Err(RpcError::Wire(WireErr::NotFound)));
            pump(&r.core);
            assert_eq!(lock(&r.core.strays).len(), 1);
            r.fake.plan("attr f", Ans::Done);
            let sent = if theirs {
                // somebody deleted it and made another by that name
                let up = Change::Upsert {
                    path: rp("f"),
                    meta: known(b"other"),
                    ver: 2,
                };
                let mut t = r.core.tw();
                t.apply(&up, &mut Vec::new());
                r.core.told_all(&mut t);
                2
            } else {
                mode(0o640).unwrap();
                r.core.writer.recheck();
                3
            };
            pump(&r.core);
            assert_eq!(r.fake.sent().len(), sent);
            assert!(lock(&r.core.strays).is_empty());
            // a program heard that its mode was set
            assert_eq!(refused(&r).is_empty(), !theirs);
        }
    }

    #[test]
    fn a_file_the_host_moves_that_was_not_known_by_its_old_name_is_looked_for_by_its_new() {
        let r = rig("moved-unknown");
        r.fake.holds("g", Ok(timed(3, Some([7; 32]))));
        let (from, to) = (rp("f"), rp("g"));
        let moved = Change::Rename {
            from: from.clone(),
            to: to.clone(),
        };
        r.core.tw().apply(&moved, &mut Vec::new());
        r.core.moved_by_host(&from, &to, &[]);
        pump(&r.core);
        assert!(there(&r, "g"));
    }

    #[test]
    fn a_new_file_in_a_directory_the_host_moves_is_saved_where_that_is_now() {
        let r = rig("moved-before-save");
        let gfs = GuestFs::new(r.core.clone());
        host_dir(&r.core.tree, "d", 1);
        let d = r.core.t().resolve(&rp("d")).unwrap();
        r.fake.plan("commit d/f", Ans::Hold);
        write_new(&r, &gfs, d, "f", b"text");
        wait_for("the save", || r.fake.sent() == ["commit d/f"]);
        let (from, to) = (rp("d"), rp("e"));
        let moved = Change::Rename {
            from: from.clone(),
            to: to.clone(),
        };
        r.core.tw().apply(&moved, &mut Vec::new());
        r.core.moved_by_host(&from, &to, &[]);
        r.fake.answer(Err(RpcError::Wire(WireErr::NotFound)));
        pump(&r.core);
        wait_for("the save again", || r.fake.sent().len() == 2);
        assert_eq!(r.fake.sent(), ["commit d/f", "commit e/f"]);
        pump(&r.core);
        assert!(there(&r, "e/f") && refused(&r).is_empty());
        assert_eq!(r.core.queued(), 0);
    }

    #[test]
    fn a_name_looked_up_during_a_save_has_the_size_of_what_is_saved() {
        let r = rig("lookup-saving");
        let gfs = GuestFs::new(r.core.clone());
        let (f, src) = gfs.new_file(ROOT, &nm("f"), 0o644).unwrap();
        let Src::Staged { id, fd } = src else {
            panic!("a synced file is staged");
        };
        pwrite_all(fd.as_fd(), b"hello", 0).unwrap();
        r.fake.plan("commit f", Ans::Hold);
        std::thread::scope(|s| {
            let h = s.spawn(|| r.core.writer.flush(id, true));
            wait_for("the save", || r.fake.sent() == ["commit f"]);
            let t = r.core.t();
            assert_eq!(r.core.entry_attr(&t, f, t.get(f).unwrap()).size, 5);
            drop(t);
            r.fake.answer(host_done(0o644));
            assert!(h.join().unwrap().is_ok());
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_to_write_in_is_given_back_when_the_host_has_changed_the_file_meanwhile() {
        for moved_over in [false, true] {
            let r = rig("outrun");
            let gfs = GuestFs::new(r.core.clone());
            let (one, two) = (b"one\n".as_slice(), b"two, longer\n".as_slice());
            let held = |b: &[u8]| Version {
                hash: *blake3::hash(b).as_bytes(),
                size: b.len() as u64,
            };
            for b in [one, two] {
                lock(&r.fake.blobs).insert(held(b).hash, Some(b.to_vec()));
            }
            let on_host = |b: &[u8], ver| {
                let up = Change::Upsert {
                    path: rp("f"),
                    meta: Meta {
                        hash: Some(held(b).hash),
                        ..pending_meta(b.len() as u64)
                    },
                    ver,
                };
                r.core.tw().apply(&up, &mut Vec::new());
            };
            if moved_over {
                r.core.tw().replace_files(true);
            }
            on_host(one, 1);
            r.core.tw().set_mounted(true);
            let f = r.core.t().resolve(&rp("f")).unwrap();
            r.core.t().add_lookup(f);
            let path = rp("f");
            let open = |trunc| {
                let base = r.core.t().get(f).unwrap().meta.version();
                let o = OpenW {
                    path: &path,
                    base,
                    perm: 0o644,
                    trunc,
                    staging: None,
                    over: None,
                };
                gfs.open_staged(f, o, false).map(|(sid, _)| sid)
            };
            std::thread::scope(|s| {
                // the fetch cannot end while the blobs are held here
                let blobs = lock(&r.fake.blobs);
                let h = s.spawn(|| open(false));
                wait_for("the open to begin", || {
                    r.core.t().get(f).unwrap().turn.load(Relaxed)
                });
                on_host(two, 2);
                assert_eq!(r.core.t().resolve(&path), Some(f), "gone from under it");
                drop(blobs);
                assert_eq!(h.join().unwrap(), Err(Errno::ESTALE));
            });
            let now = r.core.t().resolve(&path).unwrap();
            assert_eq!(now != f, moved_over);
            let t = r.core.t();
            assert_eq!(t.get(now).unwrap().meta.version(), Some(held(two)));
            assert_eq!(t.get(f).unwrap().staging, None);
            drop(t);
            assert!(r.core.writer.staging_fd(1).is_none(), "the copy is kept");
            assert_eq!(r.core.writer.unanswered(), 0);
            if !moved_over {
                // as the replay leaves it, which has the kernel take the new length
                r.core.tw().get_mut(f).unwrap().size_pending = false;
                let sid = open(false).unwrap();
                assert_eq!(r.core.t().get(f).unwrap().staging, Some(sid));
            }
        }
    }

    #[test]
    fn the_text_of_a_rule_file_being_saved_is_read_without_waiting_for_the_host() {
        let r = rig("rule-order");
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("commit .gitignore", Ans::Hold);
        let f = write_new(&r, &gfs, ROOT, ".gitignore", b"*.o\n");
        wait_for("the commit", || r.fake.sent().len() == 1);
        let sid = r.core.t().get(f).unwrap().staging.unwrap();
        let unknown = Version {
            hash: [7; 32],
            size: 4,
        };
        std::thread::scope(|s| {
            // an fsync has the copy for as long as the host takes
            s.spawn(|| r.core.writer.flush(sid, true));
            std::thread::sleep(Duration::from_millis(100));
            let h = s.spawn(|| r.core.own_rule(f, Some(unknown)));
            let by = Instant::now() + Duration::from_secs(5);
            while !h.is_finished() && Instant::now() < by {
                std::thread::sleep(Duration::from_millis(2));
            }
            let read = h.is_finished();
            r.fake.answer(host_done(0o644));
            assert!(read, "it waited for the host");
        });
    }

    #[test]
    fn a_file_made_without_opening_it_waits_for_the_link_as_any_other() {
        let r = rig("away-mknod");
        let gfs = GuestFs::new(r.core.clone());
        offline(&r);
        let began = Instant::now();
        gfs.make_node(ROOT, &nm("f"), 0o600).unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "waited for a host"
        );
        let f = r.core.t().resolve(&rp("f")).unwrap();
        let meta = r.core.t().get(f).unwrap().meta.clone();
        assert_eq!(meta.hash, Some(*blake3::hash(b"").as_bytes()));
        assert_eq!(r.core.queued(), 1);
        let next = reconnect(&r);
        pump(&r.core);
        assert_eq!(contents(&next), [("f".to_owned(), Vec::new())]);
        assert_eq!(r.core.queued(), 0);
        assert!(there(&r, "f"));
    }

    #[test]
    fn a_directory_with_files_waiting_in_it_is_not_renamed_without_a_link() {
        let r = rig("away-dir");
        let gfs = GuestFs::new(r.core.clone());
        host_dir(&r.core.tree, "d", 1);
        let d = r.core.t().resolve(&rp("d")).unwrap();
        offline(&r);
        write_new(&r, &gfs, d, "f", b"kept");
        let hasty = Duration::from_millis(30);
        r.core.writer.limit(hasty, hasty);
        assert_eq!(rename(&gfs, "d", "e"), Err(Errno::EIO));
        assert!(there(&r, "d/f") && !there(&r, "e"));
        let next = reconnect(&r);
        pump(&r.core);
        assert_eq!(next.sent(), ["commit d/f"]);
        assert_eq!(contents(&next), [("d/f".to_owned(), b"kept".to_vec())]);
        assert!(refused(&r).is_empty());
    }

    // it could go out only as whatever is there, so it is not left to a later link
    #[test]
    fn a_links_delete_waits_for_the_host_and_fails_without_one() {
        let r = rig("away-link");
        let gfs = GuestFs::new(r.core.clone());
        let up = Change::Upsert {
            path: rp("l"),
            meta: Meta {
                kind: Kind::Symlink,
                link: Some(LinkTarget::new("t").unwrap()),
                ..pending_meta(1)
            },
            ver: 1,
        };
        r.core.tw().apply(&up, &mut Vec::new());
        offline(&r);
        let hasty = Duration::from_millis(30);
        r.core.writer.limit(hasty, hasty);
        assert_eq!(unlink(&gfs, ROOT, "l"), Err(Errno::EIO));
        assert!(there(&r, "l"));
        assert_eq!(r.core.queued(), 0);
        let next = reconnect(&r);
        std::thread::sleep(Duration::from_millis(100));
        assert!(next.sent().is_empty());
        assert_eq!(unlink(&gfs, ROOT, "l"), Ok(()));
        assert_eq!(next.sent(), ["rm l"]);
        assert!(!there(&r, "l"));
    }

    #[test]
    fn a_commit_that_landed_without_its_answer_takes_the_later_write_on_top() {
        let r = rig("away-landed");
        let gfs = GuestFs::new(r.core.clone());
        r.fake.plan("commit f", Ans::Hold);
        let f = write_new(&r, &gfs, ROOT, "f", b"first");
        wait_for("the commit", || r.fake.sent() == ["commit f"]);
        offline(&r);
        r.fake.answer(Err(RpcError::Closed));
        // the sender takes the commit back off the lost link
        std::thread::sleep(Duration::from_millis(200));
        rewrite(&r, &gfs, f, "f", b"second");

        let next = Fake::new();
        next.plan("commit f", Ans::Hold);
        r.core
            .cache
            .remote()
            .set(Some(next.clone() as Arc<dyn Remote>));
        wait_for("the resend", || next.sent() == ["commit f"]);
        let first = Version {
            hash: *blake3::hash(b"first").as_bytes(),
            size: 5,
        };
        next.answer(Ok(Reply::Conflict {
            current: Some(Meta {
                hash: Some(first.hash),
                ..pending_meta(first.size)
            }),
            inline: None,
        }));
        pump(&r.core);
        wait_for("the latest on top", || next.sent().len() == 2);
        let second = Meta {
            hash: Some(*blake3::hash(b"second").as_bytes()),
            ..pending_meta(6)
        };
        next.answer(Ok(Reply::Done { meta: second }));
        pump(&r.core);
        let bases: Vec<Expect> = lock(&next.commits).iter().map(|c| c.1).collect();
        assert_eq!(bases, [Expect::Absent, Expect::Is(first)]);
        assert_eq!(r.core.queued(), 0);
        assert!(refused(&r).is_empty());
    }

    #[test]
    fn a_waiting_file_whose_name_someone_else_took_is_refused_with_a_notice() {
        let r = rig("away-taken");
        let (gfs, s) = (GuestFs::new(r.core.clone()), outbox(&r));
        offline(&r);
        write_new(&r, &gfs, ROOT, "f", b"mine\0");
        let next = Fake::new();
        next.plan("commit f", Ans::Hold);
        r.core
            .cache
            .remote()
            .set(Some(next.clone() as Arc<dyn Remote>));
        wait_for("the commit", || next.sent() == ["commit f"]);
        let theirs = b"theirs\0";
        next.answer(Ok(Reply::Conflict {
            current: Some(Meta {
                hash: Some(*blake3::hash(theirs).as_bytes()),
                ..pending_meta(theirs.len() as u64)
            }),
            inline: Some(Bytes(theirs.to_vec())),
        }));
        pump(&r.core);
        assert_eq!(refused(&r), [rp("f")]);
        assert_eq!(sync(&s), End::Refused(1));
    }

    #[test]
    fn a_snapshot_after_the_reconnect_keeps_what_is_still_waiting() {
        let r = rig("away-snapshot");
        let gfs = GuestFs::new(r.core.clone());
        offline(&r);
        write_new(&r, &gfs, ROOT, "f", b"x");
        gfs.make_dir(ROOT, &nm("d"), 0o755).unwrap();
        let next = reconnect(&r);
        wait_for("both sends", || next.sent() == ["commit f", "mk d"]);
        // answered but not yet settled: the snapshot was taken before either landed
        r.core
            .tw()
            .apply_snapshot_part(&[], true, &mut Vec::new())
            .unwrap();
        assert!(there(&r, "f") && there(&r, "d"));
    }

    #[test]
    fn sync_reports_a_directory_the_host_would_not_make() {
        let r = rig("lost-mkdir");
        r.fake.plan("mk d", Ans::Fail(WireErr::Denied));
        let (gfs, s) = (GuestFs::new(r.core.clone()), outbox(&r));
        gfs.make_dir(ROOT, &nm("d"), 0o755).unwrap();
        pump(&r.core);
        assert_eq!(sync(&s), End::Refused(1));
        assert_eq!(sync(&s), End::Settled);
    }

    #[test]
    fn sync_reports_a_delete_the_host_refused() {
        let r = rig("lost-rm");
        held_file(&r, "f", 1);
        let (gfs, s) = (GuestFs::new(r.core.clone()), outbox(&r));
        unlink(&gfs, ROOT, "f").unwrap();
        wait_for("the delete", || r.fake.sent() == ["rm f"]);
        assert_eq!(sync(&s), End::Waiting(1));
        r.fake.answer(Err(RpcError::Wire(WireErr::Denied)));
        pump(&r.core);
        assert_eq!(sync(&s), End::Refused(1));
        assert_eq!(sync(&s), End::Settled);
    }

    #[test]
    fn sync_reports_a_queued_chmod_the_host_did_not_apply() {
        let conflict = Ok(Reply::Conflict {
            current: Some(dir_meta(0o711)),
            inline: None,
        });
        let denied = Err(RpcError::Wire(WireErr::Denied));
        for (tag, answer) in [("lost-attr", denied), ("lost-attr-won", conflict)] {
            let r = rig(tag);
            r.fake.plan("mk d", Ans::Hold);
            r.fake.plan("attr d", Ans::Hold);
            let (gfs, s) = (GuestFs::new(r.core.clone()), outbox(&r));
            let d = gfs.make_dir(ROOT, &nm("d"), 0o755).unwrap();
            gfs.do_setattr(d, Some(0o700), None, None, None, None, None, None)
                .unwrap();
            wait_for("both", || r.fake.sent() == ["mk d", "attr d"]);
            r.fake.answer(host_done(0o755));
            pump(&r.core);
            r.fake.answer(answer);
            pump(&r.core);
            assert_eq!(refused(&r), [rp("d")], "{tag}");
            assert_eq!(sync(&s), End::Refused(1), "{tag}");
            // the name is asked about once more
            wait_for("settled", || {
                pump_all(&r.core);
                sync(&s) == End::Settled
            });
        }
    }

    #[test]
    fn a_file_refused_earlier_and_still_open_is_refused_not_waiting() {
        let r = rig("sync-refused-open");
        let gfs = GuestFs::new(r.core.clone());
        let (f, src) = gfs.new_file(ROOT, &nm("f"), 0o644).unwrap();
        let Src::Staged { id, .. } = src else {
            panic!("a synced file is staged");
        };
        r.core.writer.abandon(&[id]);
        let out = Undelivered(Arc::downgrade(&r.core));
        assert_eq!(out.deliver(f), Sent::Refused);
    }

    #[test]
    fn a_file_a_rule_change_made_synced_is_waited_for_until_the_host_has_it() {
        let r = rig("sync-promote");
        let gfs = GuestFs::new(r.core.clone());
        let rules = |text: &[u8]| {
            r.core
                .rules_mut()
                .update_rule_file(&rp(".gitignore"), Some(text));
        };
        rules(b"x.log\n");
        let (f, _src) = gfs.new_file(ROOT, &nm("x.log"), 0o644).unwrap();
        assert_eq!(r.core.t().get(f).unwrap().domain, GDomain::Local);
        rules(b"");
        r.core.promote(&RelPath::root());
        assert_eq!(r.core.queued(), 1, "it moves at its last close");

        // the steps of the last release, up to and past its reply
        let due = r.core.hold_promotion(f);
        assert!(due.is_some());
        r.core.drop_open(f);
        r.fake.plan("commit x.log", Ans::Hold);
        std::thread::scope(|s| {
            let h = s.spawn(|| r.core.promote_closed(f));
            wait_for("the commit", || r.fake.sent() == ["commit x.log"]);
            assert_eq!(r.core.queued(), 1, "in flight");
            r.fake.answer(Ok(Reply::Done {
                meta: pending_meta(0),
            }));
            h.join().unwrap();
        });
        drop(due);
        assert_eq!(r.core.queued(), 0);
    }

    #[test]
    fn a_viewers_delete_fails_at_once() {
        let r = rig_of("rm-viewer", true);
        host_file(&r.core.tree, "f", 1);
        let gfs = GuestFs::new(r.core.clone());
        assert_eq!(unlink(&gfs, ROOT, "f"), Err(Errno::EROFS));
        assert!(there(&r, "f"));
        assert!(r.fake.sent().is_empty());
        assert!(r.core.writer.drain(Instant::now()));
    }

    #[test]
    fn a_new_files_chmod_is_queued_behind_its_commit_without_waiting() {
        let r = rig("attr-new");
        r.fake.plan("commit f", Ans::Hold);
        r.fake.plan("attr f", Ans::Hold);
        let gfs = GuestFs::new(r.core.clone());
        let (f, src) = gfs.new_file(ROOT, &nm("f"), 0o644).unwrap();
        let Src::Staged { id: sid, fd } = src else {
            panic!("a synced file is staged");
        };
        pwrite_all(fd.as_fd(), b"data\n", 0).unwrap();
        assert!(r.core.writer.flush(sid, false).is_ok());
        wait_for("the commit", || r.fake.sent() == ["commit f"]);

        gfs.do_setattr(f, Some(0o600), None, None, None, None, None, None)
            .unwrap();
        wait_for("the attr", || r.fake.sent() == ["commit f", "attr f"]);
        assert_eq!(r.core.t().get(f).unwrap().meta.perm, 0o600);
        assert!(!r.core.writer.drain(Instant::now()));
    }

    // random work on a mount whose link comes and goes, against the host's own commit code
    mod outages {
        use super::*;
        use crate::host::{self, commit};
        use crate::ignore::rules::Rules;
        use crate::proto::SnapEntry;
        use proptest::prelude::*;
        use proptest::test_runner::{Config, TestCaseError, TestRunner};
        use std::collections::{BTreeMap, BTreeSet};

        const PATIENT: Duration = Duration::from_secs(20);
        const HASTY: Duration = Duration::from_millis(8);
        const PATHS: [&str; 12] = [
            "a", "b", "c", "a/a", "a/b", "a/c", "b/a", "b/b", "b/c", "c/a", "c/b", "c/c",
        ];

        // a real project directory and the code that commits to it
        struct Host {
            core: host::Core,
            turn: Mutex<()>,
            // what was done and what came of it, for a case that fails
            log: Mutex<Vec<String>>,
            // the versions the guest's ops named as what they replace or remove
            named: Mutex<BTreeSet<Hash32>>,
            wrote: Mutex<BTreeMap<Hash32, Vec<u8>>>,
            _events: Receiver<Vec<crate::sys::WatchEvent>>,
            dir: Scratch,
        }

        impl Host {
            fn new() -> Arc<Self> {
                static N: AtomicU64 = AtomicU64::new(0);
                let p = std::env::temp_dir().join(format!(
                    "proj-outage-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Relaxed)
                ));
                let _ = std::fs::remove_dir_all(&p);
                std::fs::create_dir_all(&p).unwrap();
                let dir = Scratch(std::fs::canonicalize(&p).unwrap());
                let mut rules = Rules::new(&[]);
                let tree = crate::index::scan::scan(&dir.0, &mut rules).unwrap();
                let (tx, events) = crossbeam_channel::bounded(64);
                let rules = Arc::new(RwLock::new(rules));
                let core = host::Core::new(dir.0.clone(), nm("t"), tree, rules, tx).unwrap();
                Arc::new(Self {
                    core,
                    turn: Mutex::new(()),
                    log: Mutex::default(),
                    named: Mutex::default(),
                    wrote: Mutex::default(),
                    _events: events,
                    dir,
                })
            }

            fn exec(&self, op: WireOp) -> Result<Reply, WireErr> {
                let _turn = lock(&self.turn);
                self.exec_turn(op)
            }

            fn say(&self, line: String) {
                lock(&self.log).push(line);
            }

            fn exec_turn(&self, op: WireOp) -> Result<Reply, WireErr> {
                let what = told(&op);
                let body = match &op {
                    WireOp::Commit { body, .. }
                    | WireOp::Rename {
                        body: Some((_, body)),
                        ..
                    } => Some(body.clone()),
                    _ => None,
                };
                let payload = match body {
                    None => commit::Payload::None,
                    Some(Body::Inline(b)) => commit::Payload::Bytes(b.0),
                    Some(Body::Empty) => commit::Payload::Bytes(Vec::new()),
                    Some(b) => panic!("the model writes small files only: {b:?}"),
                };
                if let commit::Payload::Bytes(b) = &payload {
                    let h = *blake3::hash(b).as_bytes();
                    lock(&self.wrote).insert(h, b.clone());
                }
                let r = commit::exec(&self.core, op, payload, None);
                self.say(match &r {
                    Ok(Reply::Done { .. }) => format!("    {what}"),
                    Ok(Reply::Conflict { current, .. }) => {
                        let held = current.as_ref().map(|m| Entry::of(m).holds());
                        format!("    {what}: conflict with {held:?}")
                    }
                    r => format!("    {what}: {r:?}"),
                });
                r
            }

            fn entries(&self) -> Vec<SnapEntry> {
                let mut out = Vec::new();
                self.core.tree().snapshot(&mut |e| out.push(e));
                out
            }

            fn meta(&self, path: &str) -> Option<Meta> {
                self.core.tree().get(&rp(path)).map(|e| e.meta.clone())
            }

            fn read(&self, path: &str) -> Vec<u8> {
                std::fs::read(self.dir.0.join(path)).unwrap()
            }

            fn list(&self) -> Tree {
                let (mut paths, mut out) = (vec![String::new()], Tree::new());
                for e in self.entries() {
                    let up = &paths[e.parent as usize];
                    let p = match up.is_empty() {
                        true => e.name.as_str().to_owned(),
                        false => format!("{up}/{}", e.name.as_str()),
                    };
                    paths.push(p.clone());
                    out.insert(p, Entry::of(&e.meta));
                }
                out
            }
        }

        fn short(h: &Hash32) -> String {
            h[..3].iter().map(|b| format!("{b:02x}")).collect()
        }

        fn told(op: &WireOp) -> String {
            let on = |e: &Expect| match e {
                Expect::Is(v) => short(&v.hash),
                e => format!("{e:?}"),
            };
            match op {
                WireOp::Commit { base, new, .. } => {
                    format!("{} {} over {}", verb(op), short(&new.hash), on(base))
                }
                WireOp::Remove { expect, .. } => format!("{} {}", verb(op), on(expect)),
                WireOp::Rename {
                    from_expect,
                    to_expect,
                    body,
                    ..
                } => {
                    let new = body.as_ref().map(|(v, _)| short(&v.hash));
                    let (from, to) = (on(from_expect), on(to_expect));
                    format!("{} {from} over {to} with {new:?}", verb(op))
                }
                WireOp::SetAttr {
                    expect,
                    perm,
                    mtime_ns,
                    ..
                } => {
                    format!("{} {} {perm:?} {mtime_ns:?}", verb(op), on(expect))
                }
                op => verb(op),
            }
        }

        #[derive(Clone, PartialEq, Eq)]
        struct Entry {
            kind: Kind,
            hash: Option<Hash32>,
            link: Option<String>,
            perm: u16,
        }

        impl std::fmt::Debug for Entry {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{:?} {:o}", self.holds(), self.perm)
            }
        }

        type Tree = BTreeMap<String, Entry>;

        impl Entry {
            fn of(m: &Meta) -> Self {
                Self {
                    kind: m.kind,
                    hash: m.hash,
                    link: m.link.as_ref().map(|l| l.as_str().to_owned()),
                    perm: match m.kind {
                        Kind::Symlink => dated(m),
                        _ => m.perm,
                    },
                }
            }

            fn holds(&self) -> Holds {
                match self.kind {
                    Kind::Dir => Holds::Dir,
                    Kind::File => Holds::File(self.hash.unwrap_or_default()),
                    Kind::Symlink => Holds::Link(self.link.clone().unwrap_or_default()),
                }
            }
        }

        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
        enum Holds {
            Dir,
            File(Hash32),
            Link(String),
        }

        impl std::fmt::Debug for Holds {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Dir => write!(f, "dir"),
                    Self::File(h) => write!(f, "{}", short(h)),
                    Self::Link(to) => write!(f, "-> {to}"),
                }
            }
        }

        // a link has no mode, and a date a program gave it stands in for one: those are all in the first hours of 1970
        fn dated(m: &Meta) -> u16 {
            u16::try_from(m.mtime_ns / 1_000_000_000).unwrap_or(0)
        }

        // one link: after `left` more ops the host still takes them but its answers are lost, and
        // after `heard` of those nothing reaches it any more
        struct Line {
            host: Arc<Host>,
            st: Mutex<LineSt>,
        }

        #[derive(Default)]
        struct LineSt {
            dead: bool,
            cut: Option<u32>,
            held: Vec<Done>,
            got: usize,
        }

        impl Line {
            fn new(host: &Arc<Host>) -> Arc<Self> {
                Arc::new(Self {
                    host: host.clone(),
                    st: Mutex::default(),
                })
            }

            fn cut(&self, applied: u32) {
                lock(&self.st).cut = Some(applied);
            }

            // what the host is at work on is done before the link is gone, so the next one tells of it
            fn drop_link(&self) {
                let held = {
                    let _turn = lock(&self.host.turn);
                    let mut st = lock(&self.st);
                    st.dead = true;
                    std::mem::take(&mut st.held)
                };
                for d in held {
                    d(Err(RpcError::Closed));
                }
            }

            fn got(&self) -> usize {
                lock(&self.st).got
            }

            fn quiet(&self) -> bool {
                let st = lock(&self.st);
                st.dead || st.cut.is_some()
            }
        }

        impl Remote for Line {
            fn call(&self, op: WireOp, _d: Instant) -> Result<Reply, RpcError> {
                if self.quiet() {
                    return Err(RpcError::Closed);
                }
                let WireOp::Fetch { path, .. } = op else {
                    return Err(RpcError::Closed);
                };
                match self.host.meta(path.as_str()) {
                    None => Err(RpcError::Wire(WireErr::NotFound)),
                    Some(m) => match m.kind {
                        Kind::Dir => Err(RpcError::Wire(WireErr::IsDir)),
                        Kind::Symlink => Err(RpcError::Wire(WireErr::Invalid)),
                        Kind::File => Ok(Reply::Blob {
                            meta: m,
                            body: Body::Empty,
                        }),
                    },
                }
            }
            fn call_stream(
                &self,
                _op: WireOp,
                _s: Box<dyn ChunkSink>,
                _d: Instant,
            ) -> Result<Reply, RpcError> {
                Err(RpcError::Closed)
            }
            fn submit(&self, op: WireOp, done: Done) -> Result<ReqId, RpcError> {
                let turn = lock(&self.host.turn);
                let answer = {
                    let mut st = lock(&self.st);
                    if st.dead {
                        return Err(RpcError::Closed);
                    }
                    st.got += 1;
                    match &mut st.cut {
                        None => true,
                        Some(0) => {
                            st.held.push(done);
                            return Ok(1);
                        }
                        Some(n) => {
                            *n -= 1;
                            false
                        }
                    }
                };
                for e in match &op {
                    WireOp::Commit { base, .. } => vec![*base],
                    WireOp::Remove { expect, .. } => vec![*expect],
                    WireOp::Rename { to_expect, .. } => vec![*to_expect],
                    _ => Vec::new(),
                } {
                    if let Expect::Is(v) = e {
                        lock(&self.host.named).insert(v.hash);
                    }
                }
                let r = self.host.exec_turn(op).map_err(RpcError::Wire);
                // an answer is in before the host tells of anything later
                if answer {
                    done(r);
                    drop(turn);
                } else {
                    drop(turn);
                    let mut st = lock(&self.st);
                    if !st.dead {
                        st.held.push(done);
                        return Ok(1);
                    }
                    drop(st);
                    done(Err(RpcError::Closed));
                }
                Ok(1)
            }
            fn submit_stream(
                &self,
                op: WireOp,
                _s: Box<dyn ChunkSink>,
                done: Done,
            ) -> Result<ReqId, RpcError> {
                let WireOp::Fetch {
                    want: Some(Want::Hash(h)),
                    ..
                } = op
                else {
                    return Err(RpcError::Closed);
                };
                if self.quiet() {
                    return Err(RpcError::Closed);
                }
                let all = self.host.list();
                match all.iter().find(|(_, e)| e.hash == Some(h)) {
                    Some((p, _)) => {
                        let b = self.host.read(p);
                        done(Ok(Reply::Blob {
                            meta: pending_meta(b.len() as u64),
                            body: Body::Inline(Bytes(b)),
                        }))
                    }
                    None => done(Err(RpcError::Wire(WireErr::Gone))),
                }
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

        #[derive(Clone, Debug)]
        enum Work {
            Write(usize),
            Append(usize),
            // the close comes with a later CloseAll
            WriteOpen(usize),
            CloseAll,
            Mknod(usize),
            Mkdir(usize),
            Symlink(usize),
            Chmod(usize, u16),
            Unlink(usize),
            Rename(usize, usize),
        }

        #[derive(Clone, Debug)]
        enum Act {
            Do(Work),
            Down,
            // the host takes this many more ops, their answers and all later ops are lost
            Cut(u32),
            Up {
                snapshot: bool,
            },
            // the work meets a link that drops under it, or comes up under it, before it is done
            Under {
                work: Work,
                applied: u32,
                snapshot: bool,
            },
            Settle,
            Theirs(Theirs),
        }

        #[derive(Clone, Debug)]
        enum Theirs {
            Write(usize),
            // a line put before what is there, which merges with one that is added after it
            Edit(usize),
            Mkdir(usize),
            Remove(usize),
            Rename(usize, usize),
        }

        fn work() -> impl Strategy<Value = Work> {
            let p = || 0..PATHS.len();
            prop_oneof![
                6 => p().prop_map(Work::Write),
                2 => p().prop_map(Work::Append),
                1 => p().prop_map(Work::WriteOpen),
                1 => Just(Work::CloseAll),
                1 => p().prop_map(Work::Mknod),
                4 => p().prop_map(Work::Mkdir),
                1 => p().prop_map(Work::Symlink),
                2 => (p(), prop_oneof![Just(0o600u16), Just(0o640), Just(0o755)])
                    .prop_map(|(p, m)| Work::Chmod(p, m)),
                4 => p().prop_map(Work::Unlink),
                5 => (p(), p()).prop_map(|(a, b)| Work::Rename(a, b)),
            ]
        }

        fn act() -> impl Strategy<Value = Act> {
            prop_oneof![
                12 => work().prop_map(Act::Do),
                2 => Just(Act::Down),
                2 => (0u32..5).prop_map(Act::Cut),
                3 => any::<bool>().prop_map(|snapshot| Act::Up { snapshot }),
                3 => (work(), 0u32..4, any::<bool>())
                    .prop_map(|(work, applied, snapshot)| Act::Under { work, applied, snapshot }),
                1 => Just(Act::Settle),
            ]
        }

        fn act_with_others() -> impl Strategy<Value = Act> {
            let p = || 0..PATHS.len();
            prop_oneof![
                5 => act(),
                1 => prop_oneof![
                    4 => p().prop_map(Theirs::Write),
                    4 => p().prop_map(Theirs::Edit),
                    1 => p().prop_map(Theirs::Mkdir),
                    2 => p().prop_map(Theirs::Remove),
                    1 => (p(), p()).prop_map(|(a, b)| Theirs::Rename(a, b)),
                ]
                .prop_map(Act::Theirs),
            ]
        }

        // something a program was told is saved, at one of these places
        #[derive(Clone, Debug)]
        struct Claim {
            any_of: Vec<(String, Holds)>,
            perm: Option<u16>,
        }

        struct Open {
            node: NodeId,
            sid: u32,
            path: String,
            data: Vec<u8>,
            old: Option<Holds>,
            // what it was opened with, when an answer changed that after the tree was listed
            base: Vec<Holds>,
            // where a rename that failed may have put it
            maybe: Vec<String>,
        }

        struct World {
            host: Arc<Host>,
            line: Option<Arc<Line>>,
            gfs: GuestFs,
            settler: Option<JoinHandle<()>>,
            claims: Vec<Claim>,
            open: Vec<Open>,
            // paths whose program got an error, and so may see a notice as well
            failed: BTreeSet<String>,
            // directory renames that failed: what was put in one since is where the host has it
            astray: Vec<(String, String)>,
            contents: BTreeMap<Hash32, Vec<u8>>,
            theirs: BTreeMap<Hash32, String>,
            // what someone else removed or replaced
            taken: BTreeSet<Holds>,
            seen: BTreeSet<Hash32>,
            alone: bool,
            n: u32,
            // what the kernel of a mac was told of each file it has closed: another date or length of one can hang it
            noted: Mutex<BTreeMap<(NodeId, u64), (u64, i64)>>,
            macos: bool,
            retold: Option<String>,
            // what was refused as somebody else's though there was nobody else
            unjust: Option<String>,
            // both names of each rename that failed, which the host may have done all the same
            drifted: Vec<String>,
            // what such a rename may have put there is all that is left of that file, and no save takes its place
            brought: Vec<String>,
            sync: Settler,
            r: Rig,
        }

        impl Drop for World {
            fn drop(&mut self) {
                if let Some(l) = &self.line {
                    l.drop_link();
                }
                self.r.core.cache.remote().close();
                self.r.core.cache.remote().set(None);
                self.r.core.writer.resume();
                self.r.core.writer.stop_settler();
                if let Some(h) = self.settler.take() {
                    let _ = h.join();
                }
            }
        }

        fn split(p: &str) -> (&str, &str) {
            p.rsplit_once('/').unwrap_or(("", p))
        }

        fn below(p: &str, dir: &str) -> bool {
            p == dir || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
        }

        // whether what was put at `q` is at `p` now, as someone else moved the directories it was in
        fn is_at(astray: &[(String, String)], q: &str, p: &str) -> bool {
            let mut at = q.to_owned();
            for (from, to) in astray {
                if below(&at, from) {
                    at = format!("{to}{}", &at[from.len()..]);
                }
            }
            q == p || at == p
        }

        impl World {
            fn new() -> Self {
                let r = rig("outage");
                offline(&r);
                let core = r.core.clone();
                let jobs = core.writer.jobs();
                let settler = std::thread::spawn(move || settle_loop(&core, &jobs));
                Self {
                    host: Host::new(),
                    line: None,
                    gfs: GuestFs::new(r.core.clone()),
                    settler: Some(settler),
                    claims: Vec::new(),
                    open: Vec::new(),
                    failed: BTreeSet::new(),
                    astray: Vec::new(),
                    contents: BTreeMap::new(),
                    theirs: BTreeMap::new(),
                    taken: BTreeSet::new(),
                    seen: BTreeSet::new(),
                    alone: true,
                    n: 0,
                    noted: Mutex::default(),
                    macos: false,
                    retold: None,
                    unjust: None,
                    drifted: Vec::new(),
                    brought: Vec::new(),
                    sync: outbox(&r),
                    r,
                }
            }

            // an empty project and a guest that knows nothing of the last case
            fn begin(&mut self, alone: bool, files: u8) {
                self.down();
                for (p, e) in self.host.list().iter().rev() {
                    let expect = match e.kind {
                        Kind::Dir => Expect::Dir,
                        _ => Expect::Any,
                    };
                    let path = rp(p);
                    self.host.exec(WireOp::Remove { path, expect }).unwrap();
                }
                lock(&self.host.log).clear();
                lock(&self.host.named).clear();
                lock(&self.host.wrote).clear();
                {
                    let mut t = self.core().tw();
                    *t = GTree::new();
                    t.set_mounted(true);
                }
                // as on macos, where a new version of a file is another file. an open on windows is not made for that
                self.macos = files > 0 && !cfg!(windows);
                self.core().writer.keep_copies(false);
                if self.macos {
                    self.core().replace_files(files == 1);
                }
                lock(&self.noted).clear();
                self.retold = None;
                self.core().take_kicked();
                lock(&self.r.notes).clear();
                self.claims.clear();
                self.failed.clear();
                self.astray.clear();
                self.unjust = None;
                self.drifted.clear();
                self.brought.clear();
                self.contents.clear();
                self.theirs.clear();
                self.taken.clear();
                self.seen.clear();
                (self.alone, self.n) = (alone, 0);
                // losses of the last case are told of once
                sync(&self.sync);
                self.core().writer.forget();
                lock(&self.core().strays).clear();
                self.up(true);
            }

            fn core(&self) -> &Core {
                &self.r.core
            }

            // what the apply thread does with effects when there is no injector
            fn effects(&self, mut fx: Vec<Effect>) {
                loop {
                    fx.extend(self.core().take_kicked());
                    if fx.is_empty() {
                        return;
                    }
                    let mut more = Vec::new();
                    for e in fx.drain(..) {
                        if let Effect::Synth(s) = e {
                            self.core().tw().settle(&s, &mut more);
                            self.resize(&s);
                        }
                    }
                    fx = more;
                }
            }

            // the injector holds a file open while it gives it another length, and the kernel notes that as it lets go
            fn resize(&self, s: &Synth) {
                let Synth::Modify { node } = *s else { return };
                let mut t = self.core().tw();
                let n = t.get(node).filter(|n| n.staging.is_none());
                if let Some(n) = n.filter(|_| self.macos && t.rel_path(node).is_some()) {
                    let (now, born) = ((n.meta.mtime_ns, n.kernel_size()), n.r#gen);
                    t.tell(node, now);
                    lock(&self.noted).insert((node, born), (now.1, now.0));
                }
            }

            fn patience(&self) {
                let clean = self.line.as_ref().is_some_and(|l| !l.quiet());
                let d = if clean { PATIENT } else { HASTY };
                self.core().writer.limit(d, d);
            }

            fn down(&mut self) {
                if let Some(l) = self.line.take() {
                    l.drop_link();
                    self.core().cache.remote().set(None);
                }
                self.patience();
            }

            fn up(&mut self, snapshot: bool) {
                self.down();
                let line = Line::new(&self.host);
                let fx = swap_in(self.core(), &self.host, &line, snapshot);
                self.effects(fx);
                self.line = Some(line);
                self.patience();
            }

            fn told(&self, id: NodeId) -> Option<((NodeId, u64), (u64, i64))> {
                let (a, _, born) = self.core().live_attr(id).ok()?;
                Some(((id, born), (a.size, ns_of(a.mtime))))
            }

            fn check_told(&mut self) {
                if self.retold.is_none() {
                    self.retold = self.misfits().pop();
                }
                for (&(id, born), &had) in &*lock(&self.noted) {
                    let now = self.told(id).filter(|(of, _)| *of == (id, born));
                    if let Some((_, now)) = now.filter(|(_, now)| *now != had) {
                        self.retold = Some(format!("{id} was closed with {had:?} and has {now:?}"));
                    }
                }
            }

            // whether each file nobody writes to has the length of what it holds
            fn misfits(&self) -> Vec<String> {
                let ids: Vec<NodeId> = self.files();
                let odd = |id: &NodeId| {
                    let (_, (size, _)) = self.told(*id)?;
                    let t = self.core().t();
                    let n = t.get(*id).filter(|n| n.held.is_none() && !n.owed)?;
                    let at = t.rel_path(*id)?;
                    (n.meta.size != size)
                        .then(|| format!("{at:?} holds {} and has {size}", n.meta.size))
                };
                ids.iter().filter_map(odd).collect()
            }

            fn files(&self) -> Vec<NodeId> {
                let t = self.core().t();
                let (mut out, mut dirs) = (Vec::new(), vec![ROOT]);
                while let Some(d) = dirs.pop() {
                    let mut kids = Vec::new();
                    t.list_now(d, &mut kids);
                    for (id, _) in kids {
                        let n = t.get(id).unwrap();
                        match n.meta.kind {
                            Kind::Dir => dirs.push(id),
                            Kind::File if n.staging.is_none() => out.push(id),
                            _ => {}
                        }
                    }
                }
                out
            }

            // a program opens every file there is and closes it again, and finds each it closed before as it was
            fn read_all(&mut self) {
                if !self.macos {
                    return;
                }
                self.effects(Vec::new());
                self.check_told();
                for id in self.files() {
                    if self
                        .told(id)
                        .is_none_or(|(of, _)| lock(&self.noted).contains_key(&of))
                    {
                        continue;
                    }
                    {
                        let t = self.core().t();
                        t.add_lookup(id);
                        t.add_open(id);
                    }
                    if let Some((of, has)) = self.told(id) {
                        lock(&self.noted).insert(of, has);
                    }
                    self.core().drop_open(id);
                }
            }

            // what the host told of a file while its save was dealt with shows a moment later
            fn shown(&self) -> Tree {
                let end = Instant::now() + PATIENT;
                loop {
                    let (tree, behind) = self.list();
                    if !behind || Instant::now() > end {
                        return tree;
                    }
                    std::thread::yield_now();
                }
            }

            fn list(&self) -> (Tree, bool) {
                self.effects(Vec::new());
                let mut behind = false;
                let t = self.core().t();
                let (mut out, mut dirs) = (Tree::new(), vec![(ROOT, String::new())]);
                while let Some((dir, base)) = dirs.pop() {
                    let mut kids = Vec::new();
                    t.list_now(dir, &mut kids);
                    for (id, _) in kids {
                        let n = t.get(id).unwrap();
                        let p = match base.is_empty() {
                            true => n.name.as_str().to_owned(),
                            false => format!("{base}/{}", n.name.as_str()),
                        };
                        if n.is_dir() {
                            dirs.push((id, p.clone()));
                        }
                        behind |= n.held.is_some();
                        out.insert(p, Entry::of(&n.meta));
                    }
                }
                (out, behind)
            }

            fn node(&self, p: &str) -> Option<NodeId> {
                if p.is_empty() {
                    return Some(ROOT);
                }
                let (dir, name) = split(p);
                let up = self.node(dir)?;
                let t = self.core().t();
                let id = t.lookup(up, name)?.0;
                // only a file the kernel knows is replaced
                t.add_lookup(id);
                Some(id)
            }

            // an answer still being dealt with may have changed it since the tree was listed
            fn look_at(&mut self, p: &str) {
                let id = self.node(p);
                let now = id.and_then(|id| self.core().t().get(id)?.meta.hash);
                self.seen.extend(now);
            }

            fn fresh(&mut self, tag: &str) -> Vec<u8> {
                self.n += 1;
                let data = format!("{tag}{}\n", self.n).into_bytes();
                self.note(&data);
                data
            }

            fn note(&mut self, data: &[u8]) -> Hash32 {
                let h = *blake3::hash(data).as_bytes();
                self.contents.insert(h, data.to_vec());
                h
            }

            fn claim(&mut self, p: &str, h: Holds, perm: Option<u16>) {
                self.claims.push(Claim {
                    any_of: vec![(p.to_owned(), h)],
                    perm,
                });
            }

            // what was shown there is given up, and with it what a merge had put into it
            fn release(&mut self, p: &str, h: &Holds) {
                let within = self.within(p, h);
                let astray = &self.astray;
                self.claims.retain(|c| {
                    !c.any_of
                        .iter()
                        .any(|(q, x)| is_at(astray, q, p) && (x == h || within.contains(x)))
                });
            }

            // what was written at a name and is part of what it holds, which somebody else's lines went into
            fn within(&self, p: &str, h: &Holds) -> BTreeSet<Holds> {
                let wrote = lock(&self.host.wrote);
                let shown: BTreeSet<&[u8]> = match h {
                    Holds::File(h) if !self.alone => match wrote.get(h) {
                        Some(b) => b.split(|c| *c == b'\n').collect(),
                        None => return BTreeSet::new(),
                    },
                    _ => return BTreeSet::new(),
                };
                let part = |x: &Holds| match x {
                    Holds::File(x) => self
                        .contents
                        .get(x)
                        .is_some_and(|b| b.split(|c| *c == b'\n').all(|l| shown.contains(l))),
                    _ => false,
                };
                let there = self.claims.iter().flat_map(|c| &c.any_of);
                there
                    .filter(|(q, x)| is_at(&self.astray, q, p) && part(x))
                    .map(|(_, x)| x.clone())
                    .collect()
            }

            fn also(&mut self, p: &str, h: &Holds, at: (String, Holds)) {
                for c in &mut self.claims {
                    let astray = &self.astray;
                    if c.any_of.iter().any(|(q, x)| is_at(astray, q, p) && x == h) {
                        c.any_of.push(at.clone());
                        c.perm = None;
                    }
                }
            }

            // an open file goes where its directory goes, at once or when the host tells of the move
            fn locate(&mut self) {
                let t = self.r.core.t();
                for o in &mut self.open {
                    if let Some(p) = t.rel_path(o.node) {
                        o.path = p.as_str().to_owned();
                    }
                }
            }

            // a mode change or a rename sends what an open file holds before its close does
            fn sent_early(&mut self, there: &Tree) {
                for o in &mut self.open {
                    let new = Holds::File(*blake3::hash(&o.data).as_bytes());
                    if o.old.as_ref() == Some(&new)
                        || there.get(&o.path).map(Entry::holds).as_ref() != Some(&new)
                    {
                        continue;
                    }
                    let Some(old) = o.old.replace(new.clone()) else {
                        continue;
                    };
                    for c in &mut self.claims {
                        for (q, x) in &mut c.any_of {
                            if *q == o.path && *x == old {
                                *x = new.clone();
                            }
                        }
                    }
                }
            }

            fn just(&mut self, what: &str, p: &str, e: Errno) {
                let drifted = match what {
                    "save" => &self.brought,
                    _ => &self.drifted,
                };
                let drifted = drifted.iter().any(|d| below(p, d));
                if self.alone && !drifted && e == en(REFUSED) {
                    self.unjust.get_or_insert(format!("{what} {p}"));
                }
            }

            fn fail(&mut self, p: &str) {
                self.host.say(format!("  failed at {p}"));
                self.failed.insert(p.to_owned());
            }

            // a write through a handle, as open and write do; the caller closes it
            fn start(&mut self, p: &str, before: &Tree, append: bool) -> Option<Open> {
                let (dir, name) = split(p);
                let up = self.node(dir)?;
                let old = before.get(p).cloned();
                let mut data = self.fresh("w");
                let mut opened_with = Vec::new();
                let (node, sid, fd) = match &old {
                    None => {
                        let (id, src) = self.gfs.new_file(up, &nm(name), 0o644).ok()?;
                        let Src::Staged { id: sid, fd } = src else {
                            panic!("a synced file is staged");
                        };
                        (id, sid, fd)
                    }
                    Some(_) => {
                        let node = self.node(p)?;
                        let found = {
                            let t = self.core().t();
                            let n = t.get(node)?;
                            let file = n.meta.kind == Kind::File;
                            file.then(|| (n.meta.version(), n.meta.perm, n.staging))
                        };
                        // no kernel opens what has become a directory since it was listed
                        let Some((base, perm, staging)) = found else {
                            self.fail(p);
                            return None;
                        };
                        let path = rp(p);
                        let o = OpenW {
                            path: &path,
                            base,
                            perm,
                            trunc: !append,
                            staging,
                            over: None,
                        };
                        self.seen.extend(base.map(|v| v.hash));
                        let opened = self.gfs.open_staged(node, o, false);
                        let now = self.core().t().get(node).and_then(|n| n.meta.hash);
                        self.seen.extend(now);
                        let Ok((sid, fd)) = opened else {
                            self.fail(p);
                            return None;
                        };
                        // it can have become another just before it was opened
                        let on = self.core().writer.edited(sid);
                        let on = base.into_iter().chain(on).map(|v| Holds::File(v.hash));
                        opened_with.extend(on);
                        (node, sid, fd)
                    }
                };
                let mut at = 0;
                if append {
                    let size = sys::stat_key(fd.as_fd()).unwrap().size as usize;
                    let mut all = vec![0; size];
                    pread_full(fd.as_fd(), &mut all, 0).unwrap();
                    self.seen.insert(*blake3::hash(&all).as_bytes());
                    at = size as u64;
                    all.extend(&data);
                    data = all;
                    self.note(&data);
                    pwrite_all(fd.as_fd(), &data[at as usize..], at).unwrap();
                } else {
                    crate::sys::fs::ftruncate(&*fd, 0).unwrap();
                    pwrite_all(fd.as_fd(), &data, at).unwrap();
                }
                lock(&self.noted).retain(|(id, _), _| *id != node);
                self.gfs.loosen(node);
                Some(Open {
                    node,
                    sid,
                    path: p.to_owned(),
                    data,
                    old: old.map(|e| e.holds()),
                    base: opened_with,
                    maybe: Vec::new(),
                })
            }

            // flush and release as the kernel sends them; the flush is what close(2) returns
            fn close(&mut self, o: Open) {
                let core = self.r.core.clone();
                // the kernel works out both by itself as a program writes, and nobody here hears of it before
                let has = self.macos.then(|| (now_ns(), o.data.len() as u64));
                let born = core.t().get(o.node).map(|n| n.r#gen);
                let saved = core.save_closed(o.node, o.sid, has);
                if let (Some((date, size)), Some(born)) = (has, born) {
                    lock(&self.noted).insert((o.node, born), (size, date));
                    self.check_told();
                }
                self.gfs.let_go_staged(o.node, o.sid);
                core.drop_open(o.node);
                let new = Holds::File(*blake3::hash(&o.data).as_bytes());
                match (saved, o.old) {
                    (Ok(()), old) => {
                        for h in old.iter().chain(&o.base) {
                            self.release(&o.path, h);
                        }
                        self.claim(&o.path, new.clone(), None);
                        for at in o.maybe {
                            self.also(&o.path, &new, (at, new.clone()));
                        }
                    }
                    (Err(e), old) => {
                        self.just("save", &o.path, e);
                        self.fail(&o.path);
                        let was: BTreeSet<Holds> = old.into_iter().chain(o.base).collect();
                        for h in was {
                            self.also(&o.path, &h, (o.path.clone(), new.clone()));
                        }
                    }
                }
            }

            fn busy(&self, p: &str) -> bool {
                self.open.iter().any(|o| below(&o.path, p))
            }

            fn work(&mut self, w: &Work) {
                if !self.alone && self.line.as_ref().is_some_and(|l| !l.quiet()) {
                    // what is seen here is what the work finds
                    self.core().writer.drain(Instant::now() + PATIENT);
                }
                self.effects(Vec::new());
                self.locate();
                let before = self.shown();
                self.sent_early(&before);
                self.seen.extend(before.values().filter_map(|e| e.hash));
                let is_dir =
                    |p: &str| p.is_empty() || before.get(p).map(|e| e.kind) == Some(Kind::Dir);
                let free = |p: &str| !before.contains_key(p) && is_dir(split(p).0);
                let file = |p: &str| before.get(p).map(|e| e.kind) == Some(Kind::File);
                match *w {
                    Work::Write(i) | Work::WriteOpen(i) | Work::Append(i) => {
                        let p = PATHS[i];
                        let append = matches!(w, Work::Append(_));
                        // content nobody cached cannot be read without a link, and the reader waits long for one
                        let cached =
                            |e: &Entry| e.hash.is_none_or(|h| self.core().cache.contains(&h));
                        if self.busy(p) || !(free(p) || file(p)) {
                            return;
                        }
                        if append && before.get(p).is_some_and(|e| !cached(e)) {
                            return;
                        }
                        let Some(o) = self.start(p, &before, append) else {
                            return;
                        };
                        if matches!(w, Work::WriteOpen(_)) {
                            self.open.push(o);
                        } else {
                            self.close(o);
                        }
                    }
                    Work::CloseAll => {
                        for o in std::mem::take(&mut self.open) {
                            self.close(o);
                        }
                    }
                    Work::Mknod(i) => {
                        let p = PATHS[i];
                        if !free(p) {
                            return;
                        }
                        let up = self.node(split(p).0).unwrap();
                        let empty = self.note(b"");
                        match self.gfs.make_node(up, &nm(split(p).1), 0o644) {
                            Ok(_) => self.claim(p, Holds::File(empty), None),
                            Err(_) => self.fail(p),
                        }
                    }
                    Work::Mkdir(i) => {
                        let p = PATHS[i];
                        if !free(p) {
                            return;
                        }
                        let up = self.node(split(p).0).unwrap();
                        match self.gfs.make_dir(up, &nm(split(p).1), 0o755) {
                            Ok(_) => self.claim(p, Holds::Dir, None),
                            Err(_) => self.fail(p),
                        }
                    }
                    Work::Symlink(i) => {
                        let p = PATHS[i];
                        if !free(p) {
                            return;
                        }
                        let up = self.node(split(p).0).unwrap();
                        self.n += 1;
                        let to = format!("t{}", self.n);
                        match self.gfs.make_link(up, &nm(split(p).1), &to) {
                            Ok(_) => self.claim(p, Holds::Link(to), None),
                            Err(_) => self.fail(p),
                        }
                    }
                    Work::Chmod(i, mode) => {
                        let p = PATHS[i];
                        let link = before.get(p).map(|e| e.kind) == Some(Kind::Symlink);
                        if !(file(p) || is_dir(p) || link) {
                            return;
                        }
                        let id = self.node(p).unwrap();
                        // a directory its owner cannot search refuses what is made in it, as it should
                        let mode = if is_dir(p) { mode | 0o700 } else { mode };
                        let m = (!link).then_some(u32::from(mode));
                        let at = UNIX_EPOCH + Duration::from_secs(mode.into());
                        let at = link.then_some(TimeOrNow::SpecificTime(at));
                        let r = self.gfs.do_setattr(id, m, None, None, None, at, at, None);
                        let held = before[p].holds();
                        if r.is_err() {
                            self.fail(p);
                        }
                        for c in &mut self.claims {
                            if c.any_of.iter().any(|(q, x)| q == p && *x == held) {
                                // of a file that may be at two names, either can be the one the claim is kept by
                                let one = c.any_of.iter().all(|(q, _)| q == p);
                                c.perm = (one && r.is_ok()).then_some(mode);
                            }
                        }
                    }
                    Work::Unlink(i) => {
                        let p = PATHS[i];
                        let Some(e) = before.get(p) else { return };
                        let dir = e.kind == Kind::Dir;
                        let full = before.keys().any(|q| q != p && below(q, p));
                        if dir && full || self.busy(p) {
                            return;
                        }
                        let up = self.node(split(p).0).unwrap();
                        self.look_at(p);
                        let r = self.gfs.do_unlink(up, OsStr::new(split(p).1), dir);
                        if let Err(e) = r {
                            self.just("delete", p, e);
                            self.fail(p);
                        }
                        self.release(p, &e.holds());
                        self.replaced(p);
                    }
                    Work::Rename(i, j) => self.rename(PATHS[i], PATHS[j], &before),
                }
            }

            // an answer can have changed what is at the name since the tree was listed: that is what was given up
            fn replaced(&mut self, p: &str) {
                if let Some(m) = IN_VIEW.take() {
                    self.seen.extend(m.hash);
                    self.release(p, &Entry::of(&m).holds());
                }
            }

            fn rename(&mut self, from: &str, to: &str, before: &Tree) {
                let Some(e) = before.get(from) else { return };
                let up_ok = split(to).0.is_empty()
                    || before.get(split(to).0).map(|e| e.kind) == Some(Kind::Dir);
                if below(to, from) || !up_ok || self.busy(to) {
                    return;
                }
                let over = before.get(to);
                if let Some(o) = over {
                    let full = before.keys().any(|q| q != to && below(q, to));
                    if (o.kind == Kind::Dir) != (e.kind == Kind::Dir) || full || below(from, to) {
                        return;
                    }
                }
                let (fp, tp) = (
                    self.node(split(from).0).unwrap(),
                    self.node(split(to).0).unwrap(),
                );
                let (a, b) = (OsStr::new(split(from).1), OsStr::new(split(to).1));
                self.look_at(from);
                self.look_at(to);
                let r = self.gfs.do_rename(fp, a, tp, b, RenameFlags::empty());
                let moves: Vec<(String, String, Holds)> = before
                    .iter()
                    .filter(|(q, _)| below(q, from))
                    .map(|(q, e)| (q.clone(), format!("{to}{}", &q[from.len()..]), e.holds()))
                    .collect();
                let over = over.map(Entry::holds);
                if r.is_ok() {
                    if let Some(o) = &over {
                        self.release(to, o);
                    }
                    self.replaced(to);
                    for (q, at, h) in &moves {
                        // a save the program heard had failed is told of by the name it has by then
                        if self.failed.contains(q) {
                            self.failed.insert(at.clone());
                        }
                        let within = self.within(q, h);
                        let may = self.may_hold(q, h);
                        for c in &mut self.claims {
                            let there = |of: &dyn Fn(&Holds) -> bool| {
                                c.any_of.iter().any(|(p, x)| p == q && of(x))
                            };
                            let (whole, part) =
                                (there(&|x| x == h), there(&|x| within.contains(x)));
                            if whole || part {
                                let part = within.iter().filter(|_| part);
                                let there = may.iter().chain(part);
                                // the host is asked for what is moved, not for all that is in it
                                c.any_of.retain(|(p, _)| p != q && q != from);
                                for (p, _) in &mut c.any_of {
                                    if below(p, from) {
                                        *p = format!("{to}{}", &p[from.len()..]);
                                    }
                                }
                                c.any_of.extend(there.map(|x| (at.clone(), x.clone())));
                            }
                        }
                    }
                    // what a lost answer may have left in it goes along unseen
                    for c in &mut self.claims {
                        let inside = c.any_of.iter().filter(|(p, _)| p != from && below(p, from));
                        let at = |p: &str| format!("{to}{}", &p[from.len()..]);
                        let along: Vec<_> = inside.map(|(p, x)| (at(p), x.clone())).collect();
                        c.any_of.extend(along);
                    }
                    self.locate();
                    return;
                }
                if let Err(e) = r
                    && !self.drifted.iter().any(|d| below(from, d) || below(to, d))
                {
                    self.just("rename", from, e);
                }
                self.drifted.extend([from.to_owned(), to.to_owned()]);
                self.brought.push(to.to_owned());
                if e.kind == Kind::Dir {
                    self.astray.push((from.to_owned(), to.to_owned()));
                }
                // a link is moved as whatever is there by then
                if e.kind == Kind::Symlink {
                    for c in &mut self.claims {
                        let there = c.any_of.iter().filter(|(p, _)| p == from);
                        let there: Vec<_> =
                            there.map(|(_, x)| (to.to_owned(), x.clone())).collect();
                        c.any_of.extend(there);
                    }
                }
                for (q, at, h) in &moves {
                    let open = self.open.iter_mut().filter(|o| o.path == *q);
                    open.for_each(|o| o.maybe.extend([q.clone(), at.clone()]));
                    self.fail(q);
                    self.fail(at);
                    // whatever it holds is at either name, and is what may have replaced the target
                    for x in self.may_hold(q, h) {
                        self.also(q, h, (at.clone(), x.clone()));
                        if let Some(o) = over.as_ref().filter(|_| at == to) {
                            self.also(to, o, (to.to_owned(), x));
                        }
                    }
                }
            }

            // a file shown with h may have been written since, by a close that failed or one yet to come
            fn may_hold(&self, p: &str, h: &Holds) -> BTreeSet<Holds> {
                let open = self.open.iter().filter(|o| o.path == p);
                let new = open.map(|o| Holds::File(*blake3::hash(&o.data).as_bytes()));
                let of = |c: &&Claim| c.any_of.iter().any(|(q, x)| q == p && x == h);
                let known = self.claims.iter().filter(of).flat_map(|c| &c.any_of);
                let known = known.filter(|(q, _)| q == p).map(|(_, x)| x.clone());
                known.chain(new).chain([h.clone()]).collect()
            }

            fn theirs(&mut self, a: &Theirs) {
                let seq = self.host.core.tree().seq();
                let before = self.host.list();
                self.sent_early(&before);
                let is_dir =
                    |p: &str| p.is_empty() || before.get(p).map(|e| e.kind) == Some(Kind::Dir);
                let expect = |p: &str| match self.host.meta(p) {
                    None => Expect::Absent,
                    Some(m) => expect_of(&m),
                };
                let (op, wrote) = match *a {
                    Theirs::Write(i) | Theirs::Edit(i) => {
                        let p = PATHS[i];
                        let kind = before.get(p).map(|e| e.kind);
                        if !is_dir(split(p).0) || !matches!(kind, None | Some(Kind::File)) {
                            return;
                        }
                        let base = expect(p);
                        let mut data = self.fresh("t");
                        if matches!(a, Theirs::Edit(_)) {
                            let wrote = lock(&self.host.wrote);
                            let has = |h| self.contents.get(h).or_else(|| wrote.get(h)).cloned();
                            let was = before.get(p).and_then(|e| e.hash.as_ref().and_then(has));
                            let Some(was) = was else { return };
                            drop(wrote);
                            data.extend(was);
                            self.note(&data);
                        }
                        let new = Version {
                            hash: *blake3::hash(&data).as_bytes(),
                            size: data.len() as u64,
                        };
                        let op = WireOp::Commit {
                            path: rp(p),
                            base,
                            new,
                            perm: None,
                            body: Body::Inline(Bytes(data)),
                            sync: false,
                            mtime_ns: None,
                        };
                        (op, Some((p, new.hash)))
                    }
                    Theirs::Mkdir(i) => {
                        let path = rp(PATHS[i]);
                        let what = Mk::Dir { perm: 0o755 };
                        (WireOp::Mk { path, what }, None)
                    }
                    Theirs::Remove(i) => {
                        let op = WireOp::Remove {
                            path: rp(PATHS[i]),
                            expect: expect(PATHS[i]),
                        };
                        (op, None)
                    }
                    Theirs::Rename(i, j) => {
                        if below(PATHS[j], PATHS[i]) {
                            return;
                        }
                        let op = WireOp::Rename {
                            from: rp(PATHS[i]),
                            to: rp(PATHS[j]),
                            from_expect: expect(PATHS[i]),
                            to_expect: expect(PATHS[j]),
                            body: None,
                        };
                        (op, None)
                    }
                };
                let turn = self.host.clone();
                let _turn = lock(&turn.turn);
                // the guest's own ops may have run since the look above; the host then says no
                if self.host.core.tree().seq() != seq {
                    return;
                }
                let mut changes = Vec::new();
                if let WireOp::Rename { from, to, .. } = &op {
                    changes.push(Change::Rename {
                        from: from.clone(),
                        to: to.clone(),
                    });
                }
                if !matches!(self.host.exec_turn(op), Ok(Reply::Done { .. })) {
                    return;
                }
                if let Theirs::Rename(i, j) = *a
                    && is_dir(PATHS[i])
                {
                    let moved = (PATHS[i].to_owned(), PATHS[j].to_owned());
                    self.astray.push(moved);
                }
                // what they replaced or removed themselves is no longer theirs to miss
                let now = self.host.list();
                let live: BTreeSet<Hash32> = now.values().filter_map(|e| e.hash).collect();
                let was: BTreeSet<Hash32> = before.values().filter_map(|e| e.hash).collect();
                self.theirs
                    .retain(|h, _| live.contains(h) || !was.contains(h));
                if let Some((p, h)) = wrote {
                    self.theirs.insert(h, p.to_owned());
                }
                let gone: Vec<(String, Holds)> = before
                    .iter()
                    .filter(|(p, e)| now.get(*p).map(Entry::holds) != Some(e.holds()))
                    .map(|(p, e)| (p.clone(), e.holds()))
                    .collect();
                for (p, h) in gone {
                    self.release(&p, &h);
                    self.taken.insert(h);
                }
                if self.line.as_ref().is_some_and(|l| !l.quiet()) {
                    let mut fx = Vec::new();
                    {
                        let host = self.host.core.tree();
                        changes.extend(host.changes_since(seq).unwrap());
                        let mut t = self.core().tw();
                        for c in &changes {
                            self.core().told_of(&t, c);
                            t.apply(c, &mut fx);
                        }
                        self.core().told_all(&mut t);
                        t.set_version(host.index_id(), host.seq());
                    }
                    for (i, c) in changes.iter().enumerate() {
                        if let Change::Rename { from, to } = c {
                            self.core().carry_local(from, to, &mut fx);
                            self.core().moved_by_host(from, to, &changes[i + 1..]);
                        }
                    }
                    self.effects(fx);
                }
            }

            // the work runs while its link goes and another comes
            fn under(&mut self, w: &Work, applied: u32, snapshot: bool) {
                let line = self.line.clone();
                if let Some(l) = &line {
                    l.cut(applied);
                }
                self.core().writer.limit(PATIENT, PATIENT);
                let (core, host) = (self.r.core.clone(), self.host.clone());
                let had = line.as_ref().map_or(0, |l| l.got());
                let next = Line::new(&host);
                std::thread::scope(|s| {
                    let swap = s.spawn(|| {
                        let end = Instant::now() + Duration::from_millis(6);
                        while Instant::now() < end && line.as_ref().is_none_or(|l| l.got() == had) {
                            std::thread::sleep(Duration::from_micros(200));
                        }
                        std::thread::sleep(Duration::from_millis(1));
                        if let Some(l) = &line {
                            l.drop_link();
                        }
                        core.cache.remote().set(None);
                        swap_in(&core, &host, &next, snapshot)
                    });
                    self.work(w);
                    let fx = swap.join().unwrap();
                    self.effects(fx);
                });
                self.line = Some(next);
                self.patience();
                // the tree changed under the work, so what it saw is what it named
                self.seen.extend(lock(&self.host.named).iter());
            }

            fn act(&mut self, a: &Act) {
                self.host.say(match a {
                    Act::Do(w) => name(w),
                    Act::Under {
                        work,
                        applied,
                        snapshot,
                    } => format!(
                        "{} under a new link, {applied} applied, snapshot {snapshot}",
                        name(work)
                    ),
                    a => format!("{a:?}"),
                });
                match a {
                    Act::Do(w) => self.work(w),
                    Act::Down => self.down(),
                    Act::Cut(n) => {
                        if let Some(l) = &self.line {
                            l.cut(*n);
                        }
                        self.patience();
                    }
                    Act::Up { snapshot } => self.up(*snapshot),
                    Act::Under {
                        work,
                        applied,
                        snapshot,
                    } => self.under(work, *applied, *snapshot),
                    Act::Settle => {
                        if self.line.as_ref().is_some_and(|l| !l.quiet()) {
                            self.core().writer.drain(Instant::now() + PATIENT);
                        }
                    }
                    Act::Theirs(t) => self.theirs(t),
                }
            }

            // everything is closed, a link is there and the queue runs dry
            fn finish(&mut self) -> Result<(), TestCaseError> {
                if self.line.as_ref().is_none_or(|l| l.quiet()) {
                    self.up(self.n.is_multiple_of(2));
                }
                self.work(&Work::CloseAll);
                let calm = self.core().writer.drain(Instant::now() + PATIENT);
                prop_assert!(calm, "{} never settled", self.core().queued());
                // a last look at names the host could not be asked about
                self.core().writer.resume();
                prop_assert!(self.core().writer.drain(Instant::now() + PATIENT));
                let mut end = sync(&self.sync);
                let told: BTreeSet<String> = refused(&self.r)
                    .iter()
                    .map(|p| p.as_str().to_owned())
                    .collect();
                let (mut host, mut shown) = (self.host.list(), self.shown());
                // what a program was told had failed may land after all, and the next link tells of it
                let late = |p: &String| host.get(p) == shown.get(p) || self.failed.contains(p);
                if shown != host && host.keys().chain(shown.keys()).all(late) {
                    self.up(false);
                    prop_assert!(self.core().writer.drain(Instant::now() + PATIENT));
                    shown = self.shown();
                }
                self.read_all();
                prop_assert_eq!(&self.retold, &None);
                prop_assert_eq!(&self.unjust, &None);
                if self.macos {
                    prop_assert_eq!(self.misfits(), Vec::<String>::new());
                }
                if self.alone {
                    let unasked: Vec<_> = told.difference(&self.failed).collect();
                    prop_assert!(
                        unasked.is_empty(),
                        "refused with nobody else there: {unasked:?}"
                    );
                    if self.failed.is_empty() {
                        prop_assert_eq!(end, End::Settled);
                    }
                }
                if matches!(end, End::Refused(_)) {
                    prop_assert!(!told.is_empty(), "a loss nobody was told of");
                    end = sync(&self.sync);
                }
                prop_assert_eq!(end, End::Settled);
                if !self.alone {
                    // a mode set on what someone else moves away in that moment goes nowhere
                    for t in [&mut shown, &mut host] {
                        let dirs = t.values_mut().filter(|e| e.kind == Kind::Dir);
                        dirs.for_each(|e| e.perm = 0);
                    }
                }
                prop_assert_eq!(
                    &shown,
                    &host,
                    "the guest shows (left) what the host has not"
                );
                // a merge keeps the lines of both sides
                let lines = |h: &Hash32| self.contents.get(h).map(|b| b.split(|c| *c == b'\n'));
                let merged = |p: &str, h: &Holds| {
                    let (Holds::File(h), Some(Kind::File)) = (h, host.get(p).map(|e| e.kind))
                    else {
                        return false;
                    };
                    let there = self.host.read(p);
                    let there: BTreeSet<&[u8]> = there.split(|c| *c == b'\n').collect();
                    lines(h).is_some_and(|mut l| l.all(|x| there.contains(x)))
                };
                let claims = self.claims.iter().map(|c| {
                    let mut c = c.clone();
                    for (from, to) in &self.astray {
                        for (p, h) in c.any_of.clone() {
                            if below(&p, from) {
                                c.any_of.push((format!("{to}{}", &p[from.len()..]), h));
                            }
                        }
                    }
                    c
                });
                // nothing tells one empty file from another, so a save over one can go over the next at its name
                let empty = *blake3::hash(b"").as_bytes();
                let over_empty = lock(&self.host.named).contains(&empty);
                let filled = |p: &str, h: &Holds| {
                    let there = host.get(p).map(|e| e.kind);
                    over_empty && *h == Holds::File(empty) && there == Some(Kind::File)
                };
                for c in claims {
                    let at = c.any_of.iter().find(|(p, h)| {
                        host.get(p).map(Entry::holds).as_ref() == Some(h)
                            || filled(p, h)
                            || !self.alone && merged(p, h)
                    });
                    if at.is_none() && !self.alone {
                        let kept =
                            |h: &Holds| self.taken.contains(h) || host.keys().any(|q| merged(q, h));
                        if c.any_of.iter().any(|(_, h)| kept(h)) {
                            continue;
                        }
                        prop_assert!(!told.is_empty(), "{c:?} is lost and nobody was told");
                        continue;
                    }
                    prop_assert!(at.is_some(), "{c:?} is lost, the host has {host:?}");
                    if let Some(m) = c.perm.filter(|_| self.alone) {
                        let set = c.any_of.iter().any(|(p, h)| {
                            host.get(p).is_some_and(|e| e.holds() == *h && e.perm == m)
                        });
                        prop_assert!(set, "{c:?} lost its mode, the host has {host:?}");
                    }
                }
                for (h, p) in &self.theirs {
                    let there = host.values().any(|e| e.hash == Some(*h))
                        || host.keys().any(|q| merged(q, &Holds::File(*h)));
                    prop_assert!(
                        there || self.seen.contains(h),
                        "what someone else put at {p} is gone and was never seen here"
                    );
                }
                Ok(())
            }
        }

        // the steps of a new link: `install`, then the host's first pushes, then `synced`
        fn swap_in(core: &Core, host: &Host, line: &Arc<Line>, snapshot: bool) -> Vec<Effect> {
            core.writer.pause();
            core.tw().catch_up(true);
            core.cache
                .remote()
                .set(Some(line.clone() as Arc<dyn Remote>));
            // the host's first pushes are a while in coming
            std::thread::sleep(Duration::from_micros(300));
            let mut fx = Vec::new();
            {
                let tree = host.core.tree();
                let mut t = core.tw();
                let known = t.index_id() == tree.index_id();
                match tree.changes_since(t.seq()).filter(|_| known && !snapshot) {
                    Some(cs) => {
                        let past = crate::guest::tree::outdated(&cs);
                        let now = cs.iter().zip(past).filter(|(_, past)| !past);
                        for (c, _) in now {
                            core.told_of(&t, c);
                            t.apply(c, &mut fx);
                        }
                    }
                    None => {
                        let mut all = Vec::new();
                        tree.snapshot(&mut |e| all.push(e));
                        t.snapshot_reset();
                        t.clear_acked();
                        t.apply_snapshot_part(&all, true, &mut fx).unwrap();
                    }
                }
                t.set_version(tree.index_id(), tree.seq());
            }
            core.resume();
            fx
        }

        fn name(w: &Work) -> String {
            let p = |i: usize| PATHS[i];
            match *w {
                Work::Chmod(i, m) => format!("chmod {} {m:o}", p(i)),
                Work::Rename(i, j) => format!("rename {} {}", p(i), p(j)),
                Work::Write(i)
                | Work::Append(i)
                | Work::WriteOpen(i)
                | Work::Mknod(i)
                | Work::Mkdir(i)
                | Work::Symlink(i)
                | Work::Unlink(i) => format!("{w:?} {}", p(i)),
                Work::CloseAll => format!("{w:?}"),
            }
        }

        // `files`: 0 where a new version of a file is the same file, 1 and 2 where it is another, on a kernel that drops
        // the names it is told to and one that keeps them
        fn play(w: &mut World, alone: bool, files: u8, acts: &[Act]) -> Result<(), TestCaseError> {
            w.begin(alone, files);
            for a in acts {
                w.act(a);
                w.read_all();
            }
            w.host.say("the end".to_owned());
            w.finish().map_err(|e| {
                let told = refused(&w.r);
                let log = lock(&w.host.log).join("\n");
                TestCaseError::fail(format!("{e}, files {files}\nrefused {told:?}\n{log}\n"))
            })
        }

        fn check<S>(alone: bool, cases: u32, acts: impl Fn() -> S + Sync)
        where
            S: Strategy<Value = Vec<Act>>,
        {
            const LANES: u32 = 4;
            std::thread::scope(|s| {
                let lanes: Vec<_> = (0..LANES)
                    .map(|_| {
                        s.spawn(|| {
                            let mut runner = TestRunner::new(Config {
                                cases: cases / LANES,
                                failure_persistence: None,
                                max_shrink_iters: 400,
                                ..Config::default()
                            });
                            // one mount and one host for a run of cases; a case that fails leaves neither
                            let lane = RefCell::new(None);
                            runner.run(&(0..3u8, acts()), |(files, a)| {
                                let mut w = lane.take().unwrap_or_else(World::new);
                                play(&mut w, alone, files, &a)?;
                                lane.replace(Some(w));
                                Ok(())
                            })
                        })
                    })
                    .collect();
                for l in lanes {
                    if let Err(e) = l.join().unwrap() {
                        panic!("{e}");
                    }
                }
            });
        }

        fn at(p: &str) -> usize {
            PATHS.iter().position(|q| *q == p).unwrap()
        }

        fn under(work: Work, applied: u32, snapshot: bool) -> Act {
            Act::Under {
                work,
                applied,
                snapshot,
            }
        }

        // a case the model once failed on; what depends on timing gets a few chances
        fn holds(alone: bool, acts: &[Act]) {
            let mut w = World::new();
            for k in 0..9 {
                if let Err(e) = play(&mut w, alone, k % 3, acts) {
                    panic!("{e}");
                }
            }
        }

        const UP: Act = Act::Up { snapshot: false };
        const FRESH: Act = Act::Up { snapshot: true };

        #[test]
        fn what_a_lost_answer_left_on_the_host_is_replaced_by_the_next_save() {
            holds(
                true,
                &[
                    Act::Do(Work::Append(0)),
                    Act::Do(Work::Mkdir(1)),
                    Act::Do(Work::Write(7)),
                    UP,
                    Act::Cut(3),
                    Act::Do(Work::Write(0)),
                    under(Work::Rename(7, 0), 1, false),
                    Act::Do(Work::Chmod(0, 0o755)),
                ],
            );
        }

        #[test]
        fn a_folder_the_host_removed_goes_although_its_mode_was_on_the_way() {
            holds(
                false,
                &[
                    Act::Do(Work::Mkdir(2)),
                    under(Work::Chmod(2, 0o755), 1, false),
                    Act::Cut(4),
                    Act::Theirs(Theirs::Mkdir(5)),
                    Act::Cut(1),
                    Act::Down,
                    Act::Settle,
                    Act::Theirs(Theirs::Remove(2)),
                    Act::Do(Work::Mkdir(10)),
                ],
            );
        }

        #[test]
        fn a_file_written_after_its_rename_seemed_to_fail_keeps_its_name() {
            holds(
                true,
                &[
                    Act::Do(Work::Append(2)),
                    Act::Settle,
                    Act::Cut(1),
                    Act::Do(Work::Rename(2, 0)),
                    under(Work::Write(2), 0, false),
                ],
            );
        }

        #[test]
        fn a_folder_whose_rename_seemed_to_fail_shows_what_somebody_put_in_it() {
            holds(
                false,
                &[
                    Act::Do(Work::Mkdir(0)),
                    Act::Do(Work::Chmod(0, 0o600)),
                    Act::Cut(1),
                    Act::Theirs(Theirs::Write(3)),
                    Act::Do(Work::Rename(0, 1)),
                    under(Work::Mkdir(1), 0, true),
                ],
            );
        }

        #[test]
        fn a_mode_goes_to_what_a_rename_that_seemed_to_fail_left_there() {
            holds(
                true,
                &[
                    Act::Do(Work::Mknod(0)),
                    Act::Up { snapshot: true },
                    Act::Settle,
                    Act::Cut(0),
                    Act::Do(Work::Write(1)),
                    Act::Up { snapshot: true },
                    Act::Cut(2),
                    Act::Do(Work::Rename(0, 1)),
                    Act::Do(Work::Chmod(1, 0o755)),
                    Act::Settle,
                    under(Work::Mkdir(8), 1, true),
                ],
            );
        }

        #[test]
        fn a_file_is_deleted_with_what_a_lost_answer_left_in_it() {
            holds(
                true,
                &[
                    Act::Do(Work::Mkdir(2)),
                    Act::Do(Work::Write(9)),
                    FRESH,
                    Act::Cut(0),
                    Act::Do(Work::Write(9)),
                    under(Work::Rename(2, 1), 3, false),
                    Act::Cut(4),
                    Act::Do(Work::Unlink(6)),
                ],
            );
        }

        #[test]
        fn files_moved_over_each_other_on_bad_links_end_as_the_last_move_has_them() {
            holds(
                true,
                &[
                    Act::Cut(4),
                    Act::Do(Work::Write(1)),
                    Act::Do(Work::CloseAll),
                    under(Work::Write(2), 1, true),
                    Act::Cut(3),
                    Act::Do(Work::Rename(0, 1)),
                    Act::Do(Work::Rename(2, 1)),
                    Act::Cut(0),
                    under(Work::Mknod(0), 0, false),
                    under(Work::Chmod(5, 0o600), 1, true),
                    Act::Do(Work::Rename(0, 1)),
                    UP,
                    under(Work::Unlink(1), 0, false),
                ],
            );
        }

        #[test]
        fn a_mode_set_on_a_file_somebody_moved_on_a_bad_link_goes_after_it() {
            holds(
                false,
                &[
                    Act::Theirs(Theirs::Mkdir(1)),
                    Act::Do(Work::Write(2)),
                    under(Work::Unlink(9), 3, true),
                    under(Work::Write(6), 1, false),
                    Act::Down,
                    Act::Do(Work::CloseAll),
                    Act::Do(Work::Unlink(2)),
                    under(Work::Chmod(6, 0o755), 2, false),
                    UP,
                    Act::Theirs(Theirs::Rename(6, 7)),
                ],
            );
        }

        #[test]
        fn a_file_someone_made_in_a_directory_told_of_twice_is_shown() {
            holds(
                false,
                &[
                    Act::Cut(3),
                    Act::Theirs(Theirs::Mkdir(at("c"))),
                    Act::Theirs(Theirs::Write(at("c/a"))),
                    Act::Theirs(Theirs::Write(at("c/b"))),
                    Act::Down,
                    Act::Theirs(Theirs::Remove(at("c/b"))),
                    UP,
                ],
            );
        }

        #[test]
        fn a_link_renamed_over_another_shows_where_it_points_though_the_answer_was_lost() {
            holds(
                true,
                &[
                    Act::Do(Work::Symlink(at("c"))),
                    Act::Do(Work::Symlink(at("a"))),
                    Act::Do(Work::Rename(at("a"), at("b"))),
                    Act::Cut(3),
                    under(Work::Rename(at("c"), at("b")), 2, true),
                ],
            );
        }

        #[test]
        fn a_links_date_set_before_the_host_answered_for_it_is_set_there() {
            let (link, date) = (Work::Symlink(at("a")), |m| Work::Chmod(at("a"), m));
            for then in [Act::Settle, Act::Do(date(0o640)), Act::Down, Act::Cut(1)] {
                let made = [Act::Do(link.clone()), Act::Do(date(0o600))];
                let ends = [then.clone(), UP, Act::Do(Work::Rename(at("a"), at("b")))];
                let off = [Act::Down].into_iter().chain(made.clone()).chain([UP]);
                holds(true, &off.chain(ends.clone()).collect::<Vec<_>>());
                holds(true, &made.into_iter().chain(ends).collect::<Vec<_>>());
            }
        }

        #[test]
        fn what_is_made_in_a_folder_as_the_host_deletes_it_is_not_lost_unsaid() {
            let made = [Work::Symlink(at("a/a")), Work::Mkdir(at("a/a"))];
            for w in made.into_iter().chain([Work::Write(at("a/a"))]) {
                holds(
                    false,
                    &[
                        Act::Do(Work::Mkdir(at("a"))),
                        Act::Settle,
                        Act::Theirs(Theirs::Write(at("a/a"))),
                        Act::Do(Work::Unlink(at("a/a"))),
                        Act::Cut(2),
                        Act::Do(Work::Write(at("a/a"))),
                        Act::Theirs(Theirs::Remove(at("a"))),
                        under(w, 0, false),
                    ],
                );
            }
        }

        #[test]
        fn a_directory_refused_over_a_file_deleted_since_does_not_bring_it_back() {
            holds(
                false,
                &[
                    Act::Down,
                    Act::Do(Work::Mkdir(at("b"))),
                    Act::Theirs(Theirs::Write(at("b"))),
                    under(Work::Mkdir(at("c")), 2, false),
                    Act::Cut(4),
                    Act::Do(Work::Unlink(at("b"))),
                ],
            );
        }

        #[test]
        fn a_file_open_in_a_directory_goes_where_the_directory_went_though_the_answer_was_lost() {
            holds(
                true,
                &[
                    Act::Do(Work::Mkdir(at("a"))),
                    Act::Do(Work::Mkdir(at("b"))),
                    Act::Settle,
                    Act::Do(Work::WriteOpen(at("a/a"))),
                    under(Work::Rename(at("a"), at("c")), 1, true),
                    Act::Do(Work::CloseAll),
                ],
            );
        }

        #[test]
        fn a_name_a_landed_rename_left_is_not_written_in_before_the_host_was_heard() {
            holds(
                true,
                &[
                    Act::Down,
                    Act::Do(Work::Mkdir(at("b"))),
                    UP,
                    under(Work::Rename(at("b"), at("a")), 2, true),
                    UP,
                    Act::Down,
                    Act::Do(Work::Append(at("b/a"))),
                ],
            );
        }

        #[test]
        fn a_directorys_mode_set_and_moved_on_lost_links_shows_as_the_host_has_it() {
            holds(
                true,
                &[
                    Act::Do(Work::Mkdir(at("b"))),
                    Act::Settle,
                    Act::Cut(1),
                    Act::Do(Work::Chmod(at("b"), 0o640)),
                    under(Work::Rename(at("b"), at("a")), 3, false),
                ],
            );
        }

        #[test]
        fn a_file_open_in_a_directory_as_it_was_renamed_shows_what_is_written_to_it() {
            holds(
                true,
                &[
                    Act::Do(Work::Mkdir(at("a"))),
                    Act::Do(Work::Write(at("a/c"))),
                    Act::Settle,
                    Act::Do(Work::WriteOpen(at("a/c"))),
                    under(Work::Rename(at("a"), at("b")), 1, true),
                    Act::Do(Work::CloseAll),
                ],
            );
        }

        #[test]
        fn a_file_saved_in_a_directory_as_it_was_renamed_stays_in_view() {
            holds(
                true,
                &[
                    Act::Down,
                    Act::Do(Work::Mkdir(at("a"))),
                    UP,
                    Act::Settle,
                    under(Work::Write(at("a/a")), 2, false),
                    under(Work::Rename(at("a"), at("c")), 2, true),
                    Act::Down,
                ],
            );
        }

        #[test]
        fn a_directory_a_rename_may_have_filled_is_not_removed_before_the_host_was_heard() {
            holds(
                true,
                &[
                    FRESH,
                    Act::Do(Work::Mkdir(at("a"))),
                    Act::Do(Work::Write(at("b"))),
                    Act::Settle,
                    Act::Cut(2),
                    Act::Do(Work::Rename(at("b"), at("a/c"))),
                    Act::Do(Work::Unlink(at("a"))),
                    UP,
                ],
            );
        }

        #[test]
        fn a_new_files_mode_is_kept_by_a_rename_that_carries_later_content() {
            holds(
                true,
                &[
                    Act::Down,
                    Act::Do(Work::Write(at("a"))),
                    Act::Do(Work::Chmod(at("a"), 0o600)),
                    UP,
                    Act::Do(Work::WriteOpen(at("a"))),
                    Act::Do(Work::Rename(at("a"), at("b"))),
                    Act::Do(Work::CloseAll),
                ],
            );
        }

        #[test]
        fn a_directory_someone_removed_goes_with_the_last_file_waiting_in_it() {
            holds(
                false,
                &[
                    Act::Theirs(Theirs::Mkdir(at("b"))),
                    Act::Do(Work::WriteOpen(at("b/c"))),
                    Act::Theirs(Theirs::Remove(at("b"))),
                    Act::Do(Work::Rename(at("b/c"), at("a"))),
                ],
            );
        }

        #[test]
        fn a_rename_over_content_this_guest_sent_unanswered_is_not_refused() {
            holds(
                true,
                &[
                    Act::Do(Work::Write(at("a"))),
                    Act::Settle,
                    Act::Cut(2),
                    Act::Do(Work::Write(at("a"))),
                    UP,
                    Act::Do(Work::Write(at("c"))),
                    Act::Do(Work::Rename(at("c"), at("a"))),
                ],
            );
        }

        #[test]
        fn a_file_saved_again_after_its_second_save_failed_goes_over_what_landed() {
            for (cut, more) in (1..5).flat_map(|c| [(c, false), (c, true)]) {
                let c = || at("c");
                let mut acts = vec![
                    Act::Cut(cut),
                    Act::Do(Work::Write(c())),
                    Act::Do(Work::Append(c())),
                    under(Work::Unlink(at("b/b")), 0, false),
                    Act::Cut(2),
                    Act::Up { snapshot: true },
                    Act::Down,
                ];
                if more {
                    acts.extend([
                        under(Work::Append(c()), 2, false),
                        under(Work::Mkdir(at("b/a")), 2, false),
                        Act::Down,
                        Act::Do(Work::Append(c())),
                        UP,
                        UP,
                    ]);
                }
                acts.push(Act::Do(Work::Write(c())));
                holds(true, &acts);
            }
        }

        #[test]
        fn a_file_that_a_lost_answer_left_in_a_folder_goes_along_with_it() {
            let gone = Work::Rename(at("b/c"), at("a/c"));
            for snapshot in [false, true] {
                holds(
                    true,
                    &[
                        Act::Do(Work::Mkdir(at("b"))),
                        Act::Do(Work::Write(at("b/c"))),
                        Act::Do(Work::Mkdir(at("a"))),
                        Act::Up { snapshot },
                        Act::Cut(3),
                        Act::Do(gone.clone()),
                        under(Work::Rename(at("a"), at("c")), 0, snapshot),
                    ],
                );
            }
        }

        #[test]
        fn a_file_renamed_onto_one_that_an_earlier_rename_took_away_unheard_is_not_lost() {
            holds(
                true,
                &[
                    Act::Do(Work::Write(at("a"))),
                    Act::Do(Work::Write(at("c"))),
                    Act::Do(Work::Write(at("b"))),
                    FRESH,
                    Act::Settle,
                    Act::Cut(2),
                    Act::Do(Work::Rename(at("b"), at("c"))),
                    under(Work::Rename(at("a"), at("b")), 3, false),
                ],
            );
        }

        #[test]
        fn a_folder_whose_rename_landed_unheard_is_not_shown_at_its_old_name_as_well() {
            for cut in 2..5 {
                holds(
                    true,
                    &[
                        Act::Cut(0),
                        Act::Do(Work::Write(at("c"))),
                        under(Work::Mkdir(at("b")), 0, false),
                        Act::Do(Work::WriteOpen(at("b/c"))),
                        Act::Cut(cut),
                        Act::Do(Work::Rename(at("b"), at("a"))),
                        UP,
                        Act::Do(Work::Write(at("b/b"))),
                        under(Work::Chmod(at("c"), 0o755), 0, true),
                    ],
                );
            }
        }

        #[test]
        fn a_file_is_kept_when_its_new_name_has_what_a_rename_that_seemed_to_fail_left_there() {
            let first = [
                &[Act::Do(Work::Write(at("a")))][..],
                &[Act::Do(Work::Symlink(at("a")))],
                &[Act::Do(Work::Mkdir(at("a")))],
            ];
            for (made, cut) in first.into_iter().flat_map(|f| (1..5).map(move |c| (f, c))) {
                let then = [
                    Act::Cut(cut),
                    Act::Do(Work::Rename(at("a"), at("b"))),
                    under(Work::Rename(at("c"), at("b")), 0, false),
                ];
                let acts = [&[Act::Do(Work::Write(at("c")))], made, &then].concat();
                holds(true, &acts);
            }
        }

        #[test]
        fn somebody_elses_file_shows_once_the_one_before_it_is_refused_with_its_rename() {
            holds(
                false,
                &[
                    Act::Do(Work::WriteOpen(at("b"))),
                    Act::Do(Work::Write(at("a"))),
                    Act::Theirs(Theirs::Write(at("a"))),
                    Act::Theirs(Theirs::Write(at("b"))),
                    under(Work::Rename(at("b"), at("a")), 0, false),
                ],
            );
        }

        #[test]
        fn a_file_rewritten_and_renamed_after_a_lost_answer_is_under_its_new_name_alone() {
            for snapshot in [true, false] {
                holds(
                    true,
                    &[
                        Act::Cut(1),
                        Act::Do(Work::Write(at("a"))),
                        Act::Down,
                        Act::Do(Work::Write(at("a"))),
                        Act::Up { snapshot },
                        Act::Do(Work::Rename(at("a"), at("b"))),
                        Act::Do(Work::Write(at("a"))),
                    ],
                );
            }
        }

        #[test]
        fn a_name_freed_by_a_rename_and_used_again_holds_the_new_file() {
            holds(
                true,
                &[
                    Act::Down,
                    Act::Do(Work::Write(at("a"))),
                    Act::Do(Work::Rename(at("a"), at("b"))),
                    Act::Do(Work::Mkdir(at("a"))),
                    Act::Do(Work::Write(at("a/a"))),
                    Act::Do(Work::Unlink(at("a/a"))),
                    Act::Do(Work::Unlink(at("a"))),
                    Act::Do(Work::Write(at("a"))),
                    Act::Do(Work::Unlink(at("b"))),
                    UP,
                ],
            );
        }

        #[test]
        fn an_unsaved_file_renamed_over_a_link_takes_its_place() {
            holds(
                true,
                &[
                    Act::Do(Work::Symlink(at("a"))),
                    Act::Do(Work::Write(at("b"))),
                    Act::Settle,
                    Act::Do(Work::WriteOpen(at("b"))),
                    Act::Do(Work::Rename(at("b"), at("a"))),
                    Act::Do(Work::CloseAll),
                ],
            );
        }

        #[test]
        fn a_file_deleted_before_a_snapshot_that_lacks_it_stays_deleted() {
            holds(
                true,
                &[
                    Act::Do(Work::Write(at("a"))),
                    Act::Settle,
                    Act::Cut(1),
                    Act::Do(Work::Unlink(at("a"))),
                    FRESH,
                    UP,
                ],
            );
        }

        #[test]
        fn a_file_merged_into_someone_elses_survives_the_link_lost_with_the_answer() {
            for applied in 0..3 {
                holds(
                    false,
                    &[
                        Act::Down,
                        Act::Do(Work::Mknod(at("c"))),
                        Act::Theirs(Theirs::Write(at("c"))),
                        FRESH,
                        Act::Cut(applied),
                        FRESH,
                    ],
                );
            }
        }

        #[test]
        fn what_waits_in_a_directory_someone_put_a_file_in_place_of_is_not_lost_silently() {
            for work in [Work::Symlink, Work::Mkdir, Work::Write] {
                holds(
                    false,
                    &[
                        Act::Do(Work::Mkdir(at("a"))),
                        Act::Settle,
                        Act::Down,
                        Act::Do(work(at("a/c"))),
                        Act::Theirs(Theirs::Remove(at("a"))),
                        Act::Theirs(Theirs::Write(at("a"))),
                        FRESH,
                    ],
                );
            }
        }

        #[test]
        fn a_link_the_host_refused_does_not_take_someone_elses_file_along() {
            let ways = [
                Work::Rename(at("a"), at("b")),
                Work::Rename(at("c"), at("a")),
                Work::Unlink(at("a")),
            ];
            for work in ways {
                holds(
                    false,
                    &[
                        Act::Do(Work::Write(at("c"))),
                        Act::Down,
                        Act::Do(Work::Symlink(at("a"))),
                        Act::Theirs(Theirs::Write(at("a"))),
                        under(work, 0, false),
                    ],
                );
            }
        }

        #[test]
        fn whatever_a_program_did_across_outages_the_host_ends_up_with_it() {
            check(true, 1200, || proptest::collection::vec(act(), 1..24));
        }

        #[test]
        fn a_file_saved_after_its_like_was_deleted_here_and_it_on_the_host_is_shown() {
            let b = at("b");
            // made by this guest or by the host, with the same content in both rounds
            for made in [Act::Do(Work::Write(b)), Act::Theirs(Theirs::Write(b))] {
                let mut w = World::new();
                let deleted = [Act::Settle, Act::Do(Work::Unlink(b)), Act::Settle];
                let saved = [
                    Act::Settle,
                    Act::Do(Work::WriteOpen(b)),
                    Act::Theirs(Theirs::Remove(b)),
                    Act::Do(Work::CloseAll),
                ];
                for (files, then) in (0..3).flat_map(|f| [(f, &deleted[..]), (f, &saved)]) {
                    let acts = [std::slice::from_ref(&made), then].concat();
                    if let Err(e) = play(&mut w, false, files, &acts) {
                        panic!("{e}");
                    }
                }
            }
        }

        #[test]
        fn a_directory_renamed_over_an_empty_one_went_there_though_the_answer_was_lost() {
            holds(
                true,
                &[
                    Act::Do(Work::Mkdir(at("c"))),
                    under(Work::Mkdir(at("b")), 0, false),
                    Act::Settle,
                    Act::Do(Work::WriteOpen(at("b/c"))),
                    under(Work::Rename(at("b"), at("c")), 3, true),
                ],
            );
        }

        #[test]
        fn a_save_waiting_in_a_directory_renamed_meanwhile_goes_where_it_is_now() {
            holds(
                true,
                &[
                    Act::Do(Work::Mkdir(at("c"))),
                    Act::Cut(4),
                    Act::Settle,
                    Act::Do(Work::Write(at("c/c"))),
                    Act::Cut(0),
                    Act::Do(Work::Write(at("c/c"))),
                    UP,
                    Act::Down,
                    UP,
                    under(Work::Rename(at("c"), at("a")), 3, false),
                ],
            );
        }

        #[test]
        fn a_later_save_of_what_a_rename_replaces_does_not_get_in_its_way() {
            holds(
                true,
                &[
                    Act::Cut(3),
                    Act::Do(Work::Write(at("a"))),
                    Act::Do(Work::Write(at("a"))),
                    Act::Do(Work::Append(at("b"))),
                    FRESH,
                    Act::Do(Work::Rename(at("b"), at("a"))),
                    UP,
                ],
            );
        }

        #[test]
        fn a_delete_takes_nothing_someone_put_in_the_place_of_a_new_file_unseen() {
            let nothing = || Work::Rename(at("a/b"), at("b/a"));
            for _ in 0..5 {
                let (made, put) = (Work::Append(at("c")), Theirs::Write(at("c")));
                holds(
                    false,
                    &[
                        Act::Cut(2),
                        Act::Do(made),
                        Act::Theirs(put),
                        under(nothing(), 0, false),
                        Act::Down,
                        Act::Do(Work::Unlink(at("c"))),
                    ],
                );
                // an empty one takes in what they wrote
                holds(
                    false,
                    &[
                        under(Work::Mknod(at("a")), 3, true),
                        Act::Theirs(Theirs::Write(at("a"))),
                        under(nothing(), 1, true),
                        Act::Down,
                        Act::Do(Work::Unlink(at("a"))),
                    ],
                );
            }
        }

        #[test]
        fn a_delete_in_a_directory_someone_moved_goes_where_it_is_now() {
            // what depends on timing is met once in ten
            for _ in 0..5 {
                holds(
                    false,
                    &[
                        Act::Do(Work::Mkdir(at("b"))),
                        Act::Do(Work::Mkdir(at("b/b"))),
                        Act::Do(Work::Unlink(at("b/b"))),
                        Act::Theirs(Theirs::Rename(at("b"), at("a"))),
                    ],
                );
            }
        }

        #[test]
        fn what_someone_saved_under_an_edit_is_in_view_once_the_edit_is_renamed() {
            holds(
                false,
                &[
                    under(Work::Append(at("a")), 0, false),
                    Act::Do(Work::WriteOpen(at("a"))),
                    Act::Theirs(Theirs::Write(at("a"))),
                    FRESH,
                    under(Work::Rename(at("a"), at("b")), 0, false),
                ],
            );
        }

        #[test]
        fn a_directory_made_in_one_someone_moved_is_shown_where_the_host_made_it() {
            holds(
                false,
                &[
                    Act::Do(Work::Mkdir(at("b"))),
                    Act::Do(Work::Mkdir(at("b/a"))),
                    Act::Theirs(Theirs::Rename(at("b"), at("a"))),
                    under(Work::Mkdir(at("b")), 2, false),
                ],
            );
        }

        #[test]
        fn a_file_refused_in_a_directory_someone_moved_leaves_theirs_in_view() {
            holds(
                false,
                &[
                    Act::Do(Work::Mkdir(at("c"))),
                    Act::Do(Work::Write(at("c/a"))),
                    Act::Theirs(Theirs::Write(at("c/a"))),
                    Act::Theirs(Theirs::Rename(at("c"), at("b"))),
                ],
            );
        }

        #[test]
        fn nothing_someone_else_did_during_an_outage_is_overwritten_unseen() {
            check(false, 600, || {
                proptest::collection::vec(act_with_others(), 1..20)
            });
        }
    }
}
