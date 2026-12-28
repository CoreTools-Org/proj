#[cfg(target_os = "macos")]
use super::coherence::Ident;
#[cfg(target_os = "macos")]
use super::mount_mac;
use super::tree::NodeId;
#[cfg(unix)]
use super::tree::{Effect, GTree, ROOT, Synth, Vis};
#[cfg(target_os = "macos")]
use super::tree::{GNode, NEW_PREFIX};
#[cfg(target_os = "linux")]
use crate::proto::RelPath;
#[cfg(unix)]
use crate::proto::{Kind, Name};
#[cfg(unix)]
use crate::sys::fd::OwnedFd;
#[cfg(unix)]
use crate::sys::fs::Errno;
#[cfg(unix)]
use crate::sys::fs::{AtFlags, Mode, OFlags};
#[cfg(target_os = "macos")]
use crate::sys::{fd::AsFd, fs_unix::resize_nofollow};
#[cfg(target_os = "macos")]
use crossbeam_channel::RecvTimeoutError;
#[cfg(unix)]
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, select_biased};
#[cfg(unix)]
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU8;
#[cfg(target_os = "macos")]
use std::time::Instant;
#[cfg(unix)]
use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

// set when the kernel takes sizes from attribute replies: a truncate would hold back every size until its reply
pub static SIZES_FROM_ATTRS: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
pub const QUEUE_MAX: usize = 4_096;
#[cfg(unix)]
const BACK_MAX: usize = 1_024;
#[cfg(unix)]
const OFFER_WAIT: Duration = Duration::from_secs(1);

// fskit takes about a millisecond per injected create, nearly all of it waiting, so independent creates run side by side
#[cfg(target_os = "macos")]
const LANES: usize = 8;
// linux recognises the injector by its one thread id
#[cfg(target_os = "linux")]
const LANES: usize = 1;
#[cfg(unix)]
const BATCH_MAX: usize = 64;
#[cfg(unix)]
const RENAMED: Duration = Duration::from_millis(5);
#[cfg(unix)]
const RETRIES: u32 = 4;
#[cfg(unix)]
// fskit cannot drop the root's cached names, so only a create through the mount clears a negative entry there
const FAST_ROOT: bool = cfg!(target_os = "macos");
#[cfg(unix)]
const FAST_MAX: usize = 1_024;
#[cfg(unix)]
// priority batches in a row before an older normal event is served
const FAST_STREAK: usize = 4;

#[cfg(unix)]
// an event with its place in offer order
type Queued = (u64, Synth);

#[cfg(target_os = "linux")]
const ROOT_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
#[cfg(target_os = "macos")]
const ROOT_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

#[cfg(target_os = "macos")]
const REPLACE_WAITS: [Duration; 3] = [
    Duration::from_millis(1),
    Duration::from_millis(3),
    Duration::from_millis(9),
];
#[cfg(target_os = "macos")]
const ROOT_POLL: Duration = Duration::from_millis(20);
#[cfg(target_os = "macos")]
const ROOT_WAIT: Duration = Duration::from_secs(30);
#[cfg(target_os = "macos")]
const FAULT_UNSEEN: u8 = 1;
#[cfg(target_os = "macos")]
const FAULT_ROOT: u8 = 2;
#[cfg(target_os = "macos")]
const FAULT_DEAF: u8 = 3;
#[cfg(target_os = "macos")]
const IDENT_PID: u8 = 1;
#[cfg(target_os = "macos")]
const IDENT_WINDOW: u8 = 2;

#[cfg(target_os = "macos")]
pub const UNSEEN_HINT: &str = "host changes are not replayed through the mount: its volume did not appear in time, so watchers will not see them";
#[cfg(target_os = "macos")]
pub const ROOT_HINT: &str =
    "some host changes were not replayed through the mount because its root could not be verified";

#[cfg(target_os = "macos")]
pub const DEAF_HINT: &str = "this version of macOS can show an old file or name for a moment after the host changed it: macOS 27.2 or later does not";

// the decided identification is how handlers recognise requests; Claim means events must not be replayed
#[cfg(target_os = "macos")]
pub type Boot = Box<dyn FnOnce(Option<&OwnedFd>) -> Ident + Send>;

// how often the kernel looked at the name a move goes to, and what it is given as it goes on doing so
#[cfg(any(target_os = "macos", all(test, unix)))]
#[derive(Default)]
struct Asked {
    times: usize,
    had: Vec<(NodeId, u64)>,
}

#[cfg(any(target_os = "macos", all(test, unix)))]
impl Asked {
    const AT_FIRST: usize = 3;
    // the list is made anew after so many, as files come and go
    const LISTED: usize = 64;

    fn next(&mut self, had: impl FnOnce() -> Vec<(NodeId, u64)>) -> Option<(NodeId, u64)> {
        self.times += 1;
        let nth = self.times.checked_sub(Self::AT_FIRST + 1)?;
        if nth.is_multiple_of(self.had.len().max(Self::LISTED)) {
            self.had = had();
        }
        self.had.get(nth % self.had.len().max(1)).copied()
    }
}

#[cfg(unix)]
pub(super) struct Shared {
    tid: AtomicI32,
    stalled: AtomicBool,
    #[cfg(target_os = "macos")]
    off: AtomicBool,
    #[cfg(target_os = "macos")]
    ident: AtomicU8,
    #[cfg(target_os = "macos")]
    pub(super) window: Window,
    // set once the kernel is known to keep the names it is told to forget
    #[cfg(target_os = "macos")]
    pub(super) names: std::sync::OnceLock<Arc<super::names::Queue>>,
    // the names files are being moved to, and how often the kernel has asked for each since
    #[cfg(target_os = "macos")]
    asked: Mutex<FxHashMap<(NodeId, Name), Asked>>,
    // set on proj's own volume, to None once it is known that there will be none
    #[cfg(target_os = "macos")]
    dates: std::sync::OnceLock<Option<super::dates::Dates>>,
    #[cfg(target_os = "macos")]
    fault: AtomicU8,
    #[cfg(target_os = "macos")]
    skipped: AtomicU64,
    queued: Mutex<FxHashSet<(bool, NodeId)>>,
    // how many queued or running events name each entry; an event that no earlier one names may go first
    named: Mutex<FxHashMap<(NodeId, Name), u32>>,
    seq: AtomicU64,
    // offer order of the priority events not yet taken by the worker, oldest first
    fast_seqs: Mutex<VecDeque<u64>>,
    #[cfg(target_os = "linux")]
    hurried: Mutex<FxHashSet<NodeId>>,
    #[cfg(target_os = "linux")]
    lent: AtomicU64,
    // the file the injector's last open or change of attributes came to
    reached: AtomicU64,
}

#[cfg(unix)]
impl Shared {
    fn new() -> Self {
        Shared {
            tid: AtomicI32::new(0),
            stalled: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            off: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            ident: AtomicU8::new(0),
            #[cfg(target_os = "macos")]
            window: Window::new(),
            #[cfg(target_os = "macos")]
            names: std::sync::OnceLock::new(),
            #[cfg(target_os = "macos")]
            asked: Mutex::default(),
            #[cfg(target_os = "macos")]
            dates: std::sync::OnceLock::new(),
            #[cfg(target_os = "macos")]
            fault: AtomicU8::new(0),
            #[cfg(target_os = "macos")]
            skipped: AtomicU64::new(0),
            queued: Mutex::new(FxHashSet::default()),
            named: Mutex::new(FxHashMap::default()),
            seq: AtomicU64::new(0),
            fast_seqs: Mutex::new(VecDeque::new()),
            #[cfg(target_os = "linux")]
            hurried: Mutex::new(FxHashSet::default()),
            #[cfg(target_os = "linux")]
            lent: AtomicU64::new(0),
            reached: AtomicU64::new(0),
        }
    }
}

#[cfg(unix)]
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
fn names_of(s: &Synth) -> [Option<(NodeId, &Name)>; 2] {
    match s {
        Synth::Create { parent, name, .. } | Synth::Delete { parent, name, .. } => {
            [Some((*parent, name)), None]
        }
        Synth::Move {
            from_parent,
            from,
            to_parent,
            to,
        } => [Some((*from_parent, from)), Some((*to_parent, to))],
        Synth::Modify { .. } | Synth::Attrib { .. } => [None, None],
    }
}

#[cfg(unix)]
impl Shared {
    fn hold(&self, s: &Synth) {
        let mut named = lock(&self.named);
        for (p, n) in names_of(s).into_iter().flatten() {
            *named.entry((p, n.clone())).or_default() += 1;
        }
    }

    fn release(&self, s: &Synth) {
        let mut named = lock(&self.named);
        for (p, n) in names_of(s).into_iter().flatten() {
            let key = (p, n.clone());
            if let Some(c) = named.get_mut(&key) {
                *c -= 1;
                if *c == 0 {
                    named.remove(&key);
                }
            }
        }
    }
}

// a name operation is keyed by parent inode and raw name bytes, an inode operation by its inode
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act<'a> {
    Lookup(NodeId, &'a [u8]),
    Create(NodeId, &'a [u8]),
    Mknod(NodeId, &'a [u8]),
    Mkdir(NodeId, &'a [u8]),
    Symlink(NodeId, &'a [u8]),
    Unlink(NodeId, &'a [u8]),
    Rmdir(NodeId, &'a [u8]),
    // a delete of either kind that takes nothing from the tree
    #[cfg(target_os = "macos")]
    Drop(NodeId, &'a [u8]),
    // source parent and name, then target parent and name; both must match
    Rename(NodeId, &'a [u8], NodeId, &'a [u8]),
    // the new parent and the new name
    Link(NodeId, &'a [u8]),
    // whether the open is for writing
    Open(NodeId, bool),
    // false when the request carries a file handle that is not an injected one. the size and the mode are those it asks
    // for: a save that empties the file first must never pass for the injector's
    Truncate(NodeId, bool, u64),
    Chmod(NodeId, bool, u32),
    // the same by the directory and name it goes to: it must reach no other file that is there by then
    #[cfg(target_os = "macos")]
    SizeAt(NodeId, &'a [u8], u64),
    #[cfg(target_os = "macos")]
    ModeAt(NodeId, &'a [u8], u32),
    // false when the handle is not an injected one
    Fallocate(NodeId, bool),
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Lookup,
    Create,
    Mknod,
    Mkdir,
    Symlink,
    Unlink,
    Rmdir,
    #[cfg(target_os = "macos")]
    Drop,
    Rename,
    Link,
    Open,
    Truncate,
    Chmod,
    #[cfg(target_os = "macos")]
    SizeAt,
    #[cfg(target_os = "macos")]
    ModeAt,
    Fallocate,
}

#[cfg(unix)]
type Key<'a> = (Class, NodeId, &'a [u8], NodeId, &'a [u8]);
#[cfg(unix)]
type Held = (Class, NodeId, Vec<u8>, NodeId, Vec<u8>);

#[cfg(unix)]
impl<'a> Act<'a> {
    fn key(&self) -> Option<Key<'a>> {
        const NO: &[u8] = &[];
        Some(match *self {
            Act::Lookup(p, n) => (Class::Lookup, p, n, 0, NO),
            Act::Create(p, n) => (Class::Create, p, n, 0, NO),
            Act::Mknod(p, n) => (Class::Mknod, p, n, 0, NO),
            Act::Mkdir(p, n) => (Class::Mkdir, p, n, 0, NO),
            Act::Symlink(p, n) => (Class::Symlink, p, n, 0, NO),
            Act::Unlink(p, n) => (Class::Unlink, p, n, 0, NO),
            Act::Rmdir(p, n) => (Class::Rmdir, p, n, 0, NO),
            #[cfg(target_os = "macos")]
            Act::Drop(p, n) => (Class::Drop, p, n, 0, NO),
            Act::Rename(p, n, q, m) => (Class::Rename, p, n, q, m),
            Act::Link(q, m) => (Class::Link, q, m, 0, NO),
            Act::Open(i, write) => (Class::Open, i, NO, u64::from(write), NO),
            Act::Truncate(i, ours, size) => {
                return ours.then_some((Class::Truncate, i, NO, size, NO));
            }
            Act::Chmod(i, ours, mode) => {
                return ours.then_some((Class::Chmod, i, NO, u64::from(mode), NO));
            }
            #[cfg(target_os = "macos")]
            Act::SizeAt(p, n, size) => (Class::SizeAt, p, n, size, NO),
            #[cfg(target_os = "macos")]
            Act::ModeAt(p, n, mode) => (Class::ModeAt, p, n, u64::from(mode), NO),
            Act::Fallocate(i, ours) => return ours.then_some((Class::Fallocate, i, NO, 0, NO)),
        })
    }
}

#[cfg(unix)]
// a request is the injector's only while the very same operation is armed, so a user's is never mistaken for one
pub struct Window {
    armed: AtomicUsize,
    next: AtomicU64,
    // each entry carries the tag of the guard that armed it, as parallel injections arm at once
    held: Mutex<Vec<(u64, Held)>>,
}

#[cfg(unix)]
impl Default for Window {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl Window {
    pub const fn new() -> Self {
        Window {
            armed: AtomicUsize::new(0),
            next: AtomicU64::new(0),
            held: Mutex::new(Vec::new()),
        }
    }

    // armed until the returned guard drops, which is after the syscall has returned
    pub fn arm(&self, acts: &[Act<'_>]) -> Armed<'_> {
        let tag = self.next.fetch_add(1, Ordering::Relaxed);
        let mut held = lock(&self.held);
        held.extend(
            acts.iter()
                .filter_map(Act::key)
                .map(|(c, a, n, b, m)| (tag, (c, a, n.to_vec(), b, m.to_vec()))),
        );
        self.armed.fetch_add(1, Ordering::Release);
        Armed(self, tag)
    }

    pub fn matches(&self, act: &Act<'_>) -> bool {
        self.find(act, |_, _| ())
    }

    // for one request alone: of two alike the other is a user's, whichever comes first
    #[cfg(target_os = "macos")]
    pub fn takes(&self, act: &Act<'_>) -> bool {
        self.find(act, |held, i| {
            held.swap_remove(i);
        })
    }

    fn find(&self, act: &Act<'_>, then: impl FnOnce(&mut Vec<(u64, Held)>, usize)) -> bool {
        if self.armed.load(Ordering::Acquire) == 0 {
            return false;
        }
        let Some((c, a, n, b, m)) = act.key() else {
            return false;
        };
        let mut held = lock(&self.held);
        let at = held.iter().position(|(_, h)| {
            h.0 == c && h.1 == a && h.2.as_slice() == n && h.3 == b && h.4.as_slice() == m
        });
        at.is_some_and(|i| {
            then(&mut held, i);
            true
        })
    }
}

#[cfg(unix)]
pub struct Armed<'a>(&'a Window, u64);

#[cfg(unix)]
impl Drop for Armed<'_> {
    fn drop(&mut self) {
        let mut held = lock(&self.0.held);
        held.retain(|(tag, _)| *tag != self.1);
        self.0.armed.fetch_sub(1, Ordering::Release);
    }
}

// linux tells requests apart by thread id and arms nothing
#[cfg(target_os = "linux")]
struct Idle;

#[cfg(target_os = "macos")]
enum Wait<T> {
    Ready(T),
    Timeout,
    Stopped,
}

// polls until the thing is there, the limit passes, or the caller is told to stop; the first poll is always made
#[cfg(target_os = "macos")]
fn wait_until<T>(
    limit: Duration,
    mut ready: impl FnMut() -> Option<T>,
    mut stopped: impl FnMut() -> bool,
) -> Wait<T> {
    let end = Instant::now() + limit;
    loop {
        if let Some(v) = ready() {
            return Wait::Ready(v);
        }
        if Instant::now() >= end {
            return Wait::Timeout;
        }
        if stopped() {
            return Wait::Stopped;
        }
    }
}

// waits one poll; true when the injector is being stopped
#[cfg(target_os = "macos")]
fn stop_requested(stop: &Receiver<()>) -> bool {
    !matches!(stop.recv_timeout(ROOT_POLL), Err(RecvTimeoutError::Timeout))
}

// the mount root as the injector uses it: an fd that has to name the mounted volume and not the directory under it
#[cfg(target_os = "macos")]
struct Root {
    fd: Option<OwnedFd>,
    mount: PathBuf,
    vol: u64,
    before: Option<u64>,
}

#[cfg(target_os = "macos")]
fn fd_dev(fd: &OwnedFd) -> Option<u64> {
    rustix::fs::fstat(fd).ok().map(|s| s.st_dev as u64)
}

#[cfg(target_os = "macos")]
fn on_volume(fd: &OwnedFd, vol: u64, before: Option<u64>) -> bool {
    fd_dev(fd).is_some_and(|d| d == vol && Some(d) != before)
}

// the root once the mount is visible: opened only after the volume shows, then checked to be on it
#[cfg(target_os = "macos")]
fn find_root(mount: &Path, before: Option<u64>) -> Option<Root> {
    let vol = mount_mac::volume_dev(mount, before)?;
    let fd = open_root(mount).filter(|f| on_volume(f, vol, before))?;
    Some(Root {
        fd: Some(fd),
        mount: mount.to_path_buf(),
        vol,
        before,
    })
}

#[cfg(target_os = "macos")]
impl Root {
    // the open root while it still names the volume, reopened once when it does not; None means do not inject
    fn verified(&mut self) -> Option<&OwnedFd> {
        if !self
            .fd
            .as_ref()
            .is_some_and(|f| on_volume(f, self.vol, self.before))
        {
            self.fd = open_root(&self.mount).filter(|f| on_volume(f, self.vol, self.before));
        }
        self.fd.as_ref()
    }
}

#[cfg(unix)]
pub struct Injector {
    tx: Sender<Queued>,
    fast: Sender<Queued>,
    sh: Arc<Shared>,
    tree: Arc<RwLock<GTree>>,
    #[cfg(target_os = "linux")]
    mount: PathBuf,
}

#[cfg(unix)]
pub struct InjectorThread {
    stop: Sender<()>,
    join: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl InjectorThread {
    pub fn stop(mut self) {
        let _ = self.stop.try_send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(unix)]
impl Drop for InjectorThread {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
    }
}

#[cfg(unix)]
impl Injector {
    // the returned receiver carries settle effects for events that could not be replayed
    #[cfg(target_os = "linux")]
    pub fn start(
        mount: &Path,
        tree: Arc<RwLock<GTree>>,
    ) -> io::Result<(Arc<Injector>, InjectorThread, Receiver<Vec<Effect>>)> {
        Self::spawn(mount, tree)
    }

    // `before` is the device under the mount point earlier; the thread waits for the volume to show before opening the root
    #[cfg(target_os = "macos")]
    pub fn start_probed(
        mount: &Path,
        tree: Arc<RwLock<GTree>>,
        before: Option<u64>,
        boot: Boot,
    ) -> io::Result<(Arc<Injector>, InjectorThread, Receiver<Vec<Effect>>)> {
        Self::spawn(mount, tree, before, boot)
    }

    fn spawn(
        mount: &Path,
        tree: Arc<RwLock<GTree>>,
        #[cfg(target_os = "macos")] before: Option<u64>,
        #[cfg(target_os = "macos")] boot: Boot,
    ) -> io::Result<(Arc<Injector>, InjectorThread, Receiver<Vec<Effect>>)> {
        let (tx, rx) = bounded(QUEUE_MAX);
        let (fast_tx, fast_rx) = bounded(FAST_MAX);
        let (stop_tx, stop_rx) = bounded(1);
        let (back_tx, back_rx) = bounded(BACK_MAX);
        let sh = Arc::new(Shared::new());
        let w = Worker {
            rx,
            fast: fast_rx,
            stop: stop_rx,
            sh: sh.clone(),
            mount: mount.to_path_buf(),
            #[cfg(target_os = "macos")]
            before,
            tree: tree.clone(),
            back: back_tx,
            #[cfg(target_os = "macos")]
            last_dir: Mutex::new(None),
        };
        #[cfg(target_os = "linux")]
        let job = move || w.run();
        #[cfg(target_os = "macos")]
        let job = move || w.run(boot);
        let join = thread::Builder::new()
            .name("proj-inject".into())
            .spawn(job)?;
        Ok((
            Arc::new(Injector {
                tx,
                fast: fast_tx,
                sh,
                tree,
                #[cfg(target_os = "linux")]
                mount: mount.to_path_buf(),
            }),
            InjectorThread {
                stop: stop_tx,
                join: Some(join),
            },
            back_rx,
        ))
    }

    // a full queue applies backpressure; false (settle without an event) only after the injector is stuck for OFFER_WAIT
    pub fn offer(&self, s: Synth) -> bool {
        #[cfg(target_os = "macos")]
        if self.sh.off.load(Ordering::Acquire) {
            return false;
        }
        let key = match &s {
            Synth::Modify { node } => Some((true, *node)),
            Synth::Attrib { node } => Some((false, *node)),
            _ => None,
        };
        if let Some(k) = key
            && !lock(&self.sh.queued).insert(k)
        {
            return true;
        }
        let first = FAST_ROOT && self.may_go_first(&s);
        self.sh.hold(&s);
        let q = (self.sh.seq.fetch_add(1, Ordering::Relaxed), s);
        let q = if first {
            let mut seqs = lock(&self.sh.fast_seqs);
            seqs.push_back(q.0);
            match self.fast.try_send(q) {
                Ok(()) => return true,
                Err(e) => {
                    seqs.pop_back();
                    e.into_inner()
                }
            }
        } else {
            q
        };
        let q = match self.tx.try_send(q) {
            Ok(()) => return true,
            Err(TrySendError::Full(q)) if !self.sh.stalled.load(Ordering::Acquire) => q,
            Err(e) => return self.unqueue(key, &e.into_inner().1),
        };
        match self.tx.send_timeout(q, OFFER_WAIT) {
            Ok(()) => true,
            Err(e) => {
                self.sh.stalled.store(true, Ordering::Release);
                self.unqueue(key, &e.into_inner().1)
            }
        }
    }

    // ahead of the queue, for an open that waits until the kernel has this file's size
    #[cfg(target_os = "linux")]
    pub fn hurry(&self, node: NodeId) {
        if !lock(&self.sh.hurried).insert(node) {
            return;
        }
        let q = (
            self.sh.seq.fetch_add(1, Ordering::Relaxed),
            Synth::Modify { node },
        );
        let mut seqs = lock(&self.sh.fast_seqs);
        seqs.push_back(q.0);
        if self.fast.try_send(q).is_err() {
            seqs.pop_back();
            lock(&self.sh.hurried).remove(&node);
        }
    }

    // ahead of the queue, for an open that found the file this move takes the place of. made twice it does nothing
    #[cfg(target_os = "macos")]
    pub fn hurry_move(&self, m: Synth) {
        if self.sh.off.load(Ordering::Acquire) {
            return;
        }
        self.sh.hold(&m);
        let q = (self.sh.seq.fetch_add(1, Ordering::Relaxed), m);
        let mut seqs = lock(&self.sh.fast_seqs);
        seqs.push_back(q.0);
        if let Err(e) = self.fast.try_send(q) {
            seqs.pop_back();
            drop(seqs);
            self.sh.release(&e.into_inner().1);
        }
    }

    // has the kernel ask for this file's attributes; not for a thread that serves requests
    #[cfg(target_os = "linux")]
    pub fn look(&self, rel: &RelPath) {
        let at = self.mount.join(rel.as_str());
        let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_FORCE_SYNC;
        let _ = rustix::fs::statx(
            rustix::fs::CWD,
            &at,
            flags,
            rustix::fs::StatxFlags::BASIC_STATS,
        );
    }

    pub fn reached(&self, node: NodeId) {
        self.sh.reached.store(node, Ordering::Release);
    }

    // a read-only file is open to a write only while the injector raises its event
    #[cfg(target_os = "linux")]
    pub fn lends(&self, node: NodeId) -> bool {
        self.sh.lent.load(Ordering::Acquire) == node
    }

    fn unqueue(&self, key: Option<(bool, NodeId)>, s: &Synth) -> bool {
        if let Some(k) = key {
            lock(&self.sh.queued).remove(&k);
        }
        self.sh.release(s);
        false
    }

    // a create, a move into the root or a file delete there that no queued or running event names cannot depend on one
    fn may_go_first(&self, s: &Synth) -> bool {
        let free = |p: NodeId, n: &Name| !lock(&self.sh.named).contains_key(&(p, n.clone()));
        match s {
            Synth::Create { parent, name, .. } => *parent == ROOT && free(ROOT, name),
            Synth::Delete {
                parent,
                name,
                dir: false,
            } => {
                *parent == ROOT && free(ROOT, name) && {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    let queued = lock(&self.sh.queued);
                    t.child(ROOT, name.as_str()).is_some_and(|id| {
                        !queued.contains(&(true, id)) && !queued.contains(&(false, id))
                    })
                }
            }
            Synth::Move {
                from_parent,
                from,
                to_parent,
                to,
            } => {
                *to_parent == ROOT && free(*from_parent, from) && free(ROOT, to) && {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    t.visible_path_of(*from_parent, &mut String::new())
                }
            }
            _ => false,
        }
    }

    pub fn is_self(&self, req_pid: u32) -> bool {
        let t = self.sh.tid.load(Ordering::Acquire);
        t > 0 && t as u32 == req_pid
    }

    pub fn backlog(&self) -> usize {
        self.tx.len()
    }

    // until the self-test decides, and under Claim, no request is the injector's
    #[cfg(target_os = "macos")]
    pub fn recognises(&self, req_pid: u32, act: &Act<'_>) -> bool {
        match self.sh.ident.load(Ordering::Acquire) {
            IDENT_PID => self.is_self(req_pid),
            IDENT_WINDOW => self.sh.window.matches(act),
            _ => false,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn dates(&self) -> Option<&super::dates::Dates> {
        self.sh.dates.get()?.as_ref()
    }

    // for a file that is closed before the volume was found
    #[cfg(target_os = "macos")]
    pub fn dates_soon(&self) -> Option<&super::dates::Dates> {
        let until = Instant::now() + super::dates::STUCK;
        while self.sh.dates.get().is_none() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        self.dates()
    }

    // holds a file open that is about to have another date or size, or says at once that it cannot be
    #[cfg(target_os = "macos")]
    pub fn hold(&self, node: NodeId, cold: bool) -> Option<Receiver<Option<HeldOpen>>> {
        let path = {
            let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
            let mut path = String::new();
            t.visible_path_of(node, &mut path).then_some(path)?
        };
        let sh = self.sh.clone();
        let (tx, rx) = bounded(1);
        self.dates()?.hold(Box::new(move |root| {
            // what is not here is not fetched for this
            let _w = cold.then(|| sh.window.arm(&[Act::Open(node, false)]));
            let _ = tx.send(root.and_then(|root| HeldOpen::open(root, &path, node)));
        }));
        Some(rx)
    }

    // the kernel looks at the name a move goes to once or twice, and starts over for as long as it has another file
    // there itself: then the files that were there, one for each time it asks
    #[cfg(target_os = "macos")]
    pub fn asked(
        &self,
        parent: NodeId,
        name: &str,
        had: impl FnOnce() -> Vec<(NodeId, u64)>,
    ) -> Option<(NodeId, u64)> {
        let mut asked = lock(&self.sh.asked);
        asked.get_mut(&(parent, Name::new(name).ok()?))?.next(had)
    }

    #[cfg(target_os = "macos")]
    pub fn drops(&self, act: &Act<'_>) -> bool {
        self.sh.window.takes(act)
    }

    #[cfg(target_os = "macos")]
    pub fn forgets(&self, parent: NodeId, name: &Name) {
        if let Some(q) = self.sh.names.get() {
            q.changed(parent, name.clone());
        }
    }

    // whether a size or mode meant for another file came to the one that has taken its place since
    #[cfg(target_os = "macos")]
    pub fn strayed(
        &self,
        id: NodeId,
        (parent, name): (NodeId, &Name),
        size: Option<u64>,
        mode: Option<u32>,
    ) -> bool {
        // told apart by who asks, a request of someone else's is their own
        if self.sh.ident.load(Ordering::Acquire) != IDENT_WINDOW {
            return false;
        }
        let n = name.as_str().as_bytes();
        let armed = |a: Act<'_>| self.sh.window.matches(&a);
        let sized = |s| armed(Act::SizeAt(parent, n, s)) && !armed(Act::Truncate(id, true, s));
        let moded = |m| armed(Act::ModeAt(parent, n, m)) && !armed(Act::Chmod(id, true, m));
        size.is_some_and(sized) || mode.is_some_and(|m| moded(m & 0o7777))
    }

    // whether it is emptying the file for a moment
    #[cfg(target_os = "macos")]
    pub fn zeroing(&self, id: NodeId) -> bool {
        self.sh.window.matches(&Act::Truncate(id, true, 0))
    }

    // why host changes are, or were, not replayed through the mount, for the status line
    #[cfg(target_os = "macos")]
    pub fn fault(&self) -> Option<&'static str> {
        match self.sh.fault.load(Ordering::Acquire) {
            FAULT_UNSEEN => Some(UNSEEN_HINT),
            FAULT_ROOT => Some(ROOT_HINT),
            FAULT_DEAF => Some(DEAF_HINT),
            _ => None,
        }
    }

    // events skipped because the root no longer named the mounted volume
    #[cfg(target_os = "macos")]
    pub fn skipped(&self) -> u64 {
        self.sh.skipped.load(Ordering::Relaxed)
    }
}

#[cfg(unix)]
// the heads already taken from each queue, and how many priority batches ran in a row
#[derive(Default)]
struct Turns {
    fast: Option<Queued>,
    normal: Option<Queued>,
    streak: usize,
}

#[cfg(unix)]
struct Worker {
    rx: Receiver<Queued>,
    fast: Receiver<Queued>,
    stop: Receiver<()>,
    sh: Arc<Shared>,
    mount: PathBuf,
    #[cfg(target_os = "macos")]
    before: Option<u64>,
    tree: Arc<RwLock<GTree>>,
    back: Sender<Vec<Effect>>,
    #[cfg(target_os = "macos")]
    last_dir: Mutex<Option<(NodeId, Arc<OwnedFd>)>>,
}

// proj's own module numbers a file by its node, with the root's number moved out of the way
#[cfg(target_os = "macos")]
pub(super) fn ino_of(id: NodeId) -> u64 {
    match id {
        1 => 2,
        2 => 1 << 63 | 2,
        n => n,
    }
}

#[cfg(target_os = "macos")]
pub(super) fn id_of(ino: u64) -> Option<NodeId> {
    let id = if ino == ino_of(2) { 2 } else { ino };
    (id != ROOT && ino_of(id) == ino).then_some(id)
}

// the directory at a path, if it is the one meant: the kernel can still have another there, and what is done in that
// one would pass for a user's change
#[cfg(target_os = "macos")]
pub(super) fn open_dir(root: &OwnedFd, id: NodeId, path: &str) -> io::Result<OwnedFd> {
    let at = crate::proto::RelPath::new(path).map_err(|_| io::Error::from(Errno::INVAL))?;
    let fd = crate::sys::open_beneath(root.as_fd(), &at, ROOT_FLAGS)?;
    if rustix::fs::fstat(&fd)?.st_ino == ino_of(id) {
        Ok(fd)
    } else {
        Err(Errno::STALE.into())
    }
}

// a file held open while the kernel is told another date or size of it, which it then notes as this ends
#[cfg(target_os = "macos")]
pub struct HeldOpen {
    fd: OwnedFd,
    node: NodeId,
}

#[cfg(target_os = "macos")]
impl HeldOpen {
    fn open(dir: &OwnedFd, path: &str, node: NodeId) -> Option<Self> {
        let how = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = crate::sys::fs::openat(dir, path, how, Mode::empty()).ok()?;
        Some(Self { fd, node })
    }

    // the size and date the kernel has for it; None when the name was another file's by then
    pub fn has(&self) -> Option<(u64, i64)> {
        let st = rustix::fs::fstat(&self.fd).ok()?;
        let of = (
            st.st_size as u64,
            st.st_mtime * 1_000_000_000 + st.st_mtime_nsec,
        );
        (st.st_ino == ino_of(self.node)).then_some(of)
    }
}

#[cfg(target_os = "macos")]
fn is_at(dir: &OwnedFd, name: &str, id: NodeId) -> io::Result<()> {
    let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if st.st_ino == ino_of(id) {
        Ok(())
    } else {
        Err(Errno::STALE.into())
    }
}

#[cfg(unix)]
pub(super) fn push_name(path: &mut String, name: &Name) {
    if !path.is_empty() {
        path.push('/');
    }
    path.push_str(name.as_str());
}

#[cfg(unix)]
fn mode(perm: u16) -> Mode {
    Mode::from_bits_truncate((u32::from(perm) & 0o7777) as _)
}

#[cfg(unix)]
fn open_root(mount: &Path) -> Option<OwnedFd> {
    crate::sys::fs::open(mount, ROOT_FLAGS, Mode::empty()).ok()
}

#[cfg(unix)]
impl Worker {
    fn run(self, #[cfg(target_os = "macos")] boot: Boot) {
        #[cfg(target_os = "linux")]
        let me = rustix::thread::gettid().as_raw_pid();
        // requests carry the process id here, so this must stay the only proj thread that touches the mount
        #[cfg(target_os = "macos")]
        let me = i32::try_from(std::process::id()).unwrap_or(0);
        self.sh.tid.store(me, Ordering::Release);
        #[cfg(target_os = "linux")]
        let mut root: Option<OwnedFd> = None;
        // the volume can show well after the mount call returns; a root opened before it names the directory under it
        #[cfg(target_os = "macos")]
        let mut root = match wait_until(
            ROOT_WAIT,
            || find_root(&self.mount, self.before),
            || stop_requested(&self.stop),
        ) {
            Wait::Ready(r) => Some(r),
            Wait::Timeout => {
                self.sh.fault.store(FAULT_UNSEEN, Ordering::Release);
                None
            }
            Wait::Stopped => {
                self.sh.tid.store(0, Ordering::Release);
                let _ = self.sh.dates.set(None);
                return;
            }
        };
        #[cfg(target_os = "macos")]
        {
            let replaces = |t: &GTree| t.replaces();
            let replaces = replaces(&self.tree.read().unwrap_or_else(|e| e.into_inner()));
            let root = root.as_ref().filter(|_| replaces);
            let root = root.and_then(|r| r.fd.as_ref()?.try_clone().ok());
            let dates = root.and_then(|root| super::dates::Dates::start(root).ok());
            let _ = self.sh.dates.set(dates);
        }
        #[cfg(target_os = "macos")]
        let ident = boot(root.as_ref().and_then(|r| r.fd.as_ref()));
        #[cfg(target_os = "macos")]
        let replay = ident != Ident::Claim;
        #[cfg(target_os = "macos")]
        self.sh.ident.store(
            match ident {
                Ident::Pid => IDENT_PID,
                Ident::Window => IDENT_WINDOW,
                Ident::Claim => 0,
            },
            Ordering::Release,
        );
        #[cfg(target_os = "macos")]
        if !replay {
            self.sh.off.store(true, Ordering::Release);
        }
        #[cfg(target_os = "macos")]
        let names = super::coherence::deaf()
            .then(|| {
                if super::coherence::keeps_names() {
                    self.sh.fault.store(FAULT_DEAF, Ordering::Release);
                }
                let root = root.as_ref()?.fd.as_ref()?.try_clone().ok()?;
                let (tree, back) = (self.tree.clone(), self.back.clone());
                super::names::Names::start(root, tree, self.sh.clone(), back).ok()
            })
            .flatten();
        let (mut a, mut b) = (String::new(), String::new());
        let mut turns = Turns::default();
        let mut batch = Vec::new();
        loop {
            if !self.stop.is_empty() || !self.next_batch(&mut turns, &mut batch, &mut a) {
                break;
            }
            if self.sh.stalled.load(Ordering::Relaxed) && self.rx.len() < QUEUE_MAX / 2 {
                self.sh.stalled.store(false, Ordering::Release);
            }
            if let Synth::Modify { node } | Synth::Attrib { node } = &batch[0] {
                let modify = matches!(batch[0], Synth::Modify { .. });
                lock(&self.sh.queued).remove(&(modify, *node));
                #[cfg(target_os = "linux")]
                lock(&self.sh.hurried).remove(node);
            }
            #[cfg(target_os = "linux")]
            if root.is_none() {
                root = open_root(&self.mount);
            }
            let begun = match &batch[..] {
                [Synth::Modify { node }] => {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    t.get(*node).map(|n| (*node, n.size_gen))
                }
                _ => None,
            };
            #[cfg(target_os = "linux")]
            let target = root.as_ref();
            // events indistinguishable from a user's requests, or with a stale root, settle without touching the mount
            #[cfg(target_os = "macos")]
            let target = if replay {
                root.as_mut().and_then(Root::verified)
            } else {
                None
            };
            #[cfg(target_os = "macos")]
            if replay && target.is_none() {
                self.sh
                    .skipped
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
                self.sh.fault.store(FAULT_ROOT, Ordering::Release);
            }
            let mut told = false;
            #[cfg(target_os = "linux")]
            let mut running = None;
            if let Some(r) = target {
                match &batch[..] {
                    [s] => {
                        let r = self.replay(r, s, &mut a, &mut b);
                        told = r.is_ok();
                        #[cfg(target_os = "linux")]
                        if r.is_err_and(|e| e.raw_os_error() == Some(libc::ETXTBSY)) {
                            running = begun.map(|(node, _)| node);
                        }
                    }
                    all => self.inject_parallel(r, all),
                }
            }
            let mut fx = Vec::new();
            let mut t = super::fs::tree_write(&self.tree);
            // a truncate begun after the version was shown has returned: the kernel's size is that version's
            if told
                && let Some((node, gen_)) = begun
                && let Some(n) = t.get_mut(node)
                && n.size_gen == gen_
                && n.kernel_ver() == n.meta.version()
            {
                n.size_pending = false;
            }
            for s in &batch {
                t.settle(s, &mut fx);
            }
            #[cfg(target_os = "linux")]
            if let Some(id) = running {
                t.leave_running(id, &mut fx);
            }
            #[cfg(target_os = "macos")]
            if let Some(names) = &names {
                batch.iter().for_each(|s| names.shown(s, &t));
            }
            drop(t);
            for s in &batch {
                self.sh.release(s);
            }
            if !fx.is_empty() && self.back.send(fx).is_err() {
                break;
            }
        }
        self.sh.tid.store(0, Ordering::Release);
        #[cfg(target_os = "macos")]
        self.sh.ident.store(0, Ordering::Release);
    }

    fn take_fast(&self) -> Option<Queued> {
        let q = self.fast.try_recv().ok()?;
        lock(&self.sh.fast_seqs).pop_front();
        Some(q)
    }

    // fills batch with the next run of events; priority first, but after FAST_STREAK priority batches the older head goes
    fn next_batch(&self, turns: &mut Turns, batch: &mut Vec<Synth>, path: &mut String) -> bool {
        if turns.fast.is_none() {
            turns.fast = self.take_fast();
        }
        if turns.normal.is_none() {
            turns.normal = self.rx.try_recv().ok();
        }
        self.take_turn(turns, batch, path)
    }

    // picks the queue for this batch from the heads already read and fills batch from it
    fn take_turn(&self, turns: &mut Turns, batch: &mut Vec<Synth>, path: &mut String) -> bool {
        let mut first = match (&turns.fast, &turns.normal) {
            (Some(f), Some(n)) => turns.streak < FAST_STREAK || f.0 < n.0,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => select_biased! {
                recv(self.stop) -> _ => return false,
                recv(self.fast) -> m => {
                    let Ok(q) = m else { return false };
                    lock(&self.sh.fast_seqs).pop_front();
                    turns.fast = Some(q);
                    true
                }
                recv(self.rx) -> m => {
                    let Ok(q) = m else { return false };
                    turns.normal = Some(q);
                    false
                }
            },
        };
        // a priority event offered before this head can reach its queue after the head was read
        if !first
            && turns.fast.is_none()
            && let Some((n, _)) = &turns.normal
            && lock(&self.sh.fast_seqs).front().is_some_and(|f| f < n)
        {
            turns.fast = self.take_fast();
            first = turns.fast.is_some();
        }
        turns.streak = if first { turns.streak + 1 } else { 0 };
        batch.clear();
        if first {
            let Some((_, s)) = turns.fast.take() else {
                return false;
            };
            batch.push(s);
            turns.fast = self.gather(batch, path, || self.take_fast(), |_| true);
        } else {
            let Some((_, s)) = turns.normal.take() else {
                return false;
            };
            batch.push(s);
            // an event offered after a waiting priority one may depend on it
            let held = turns.fast.as_ref().map(|f| f.0);
            let before = |seq: u64| {
                held.or_else(|| lock(&self.sh.fast_seqs).front().copied())
                    .is_none_or(|f| seq < f)
            };
            turns.normal = self.gather(batch, path, || self.rx.try_recv().ok(), before);
        }
        true
    }

    // adds the creates that cannot depend on one another or on anything still queued; returns the event that ended the run
    fn gather(
        &self,
        batch: &mut Vec<Synth>,
        path: &mut String,
        mut pull: impl FnMut() -> Option<Queued>,
        mut may: impl FnMut(u64) -> bool,
    ) -> Option<Queued> {
        if LANES < 2 {
            return None;
        }
        let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
        let mut names = FxHashSet::default();
        let mut fits = |s: &Synth| match s {
            Synth::Create { parent, name, .. } => {
                t.visible_path_of(*parent, path) && names.insert((*parent, name.clone()))
            }
            _ => false,
        };
        if !fits(&batch[0]) {
            return None;
        }
        while batch.len() < BATCH_MAX {
            let q = pull()?;
            if !may(q.0) || !fits(&q.1) {
                return Some(q);
            }
            batch.push(q.1);
        }
        None
    }

    fn inject_parallel(&self, root: &OwnedFd, all: &[Synth]) {
        let next = AtomicUsize::new(0);
        let lane = || {
            let (mut a, mut b) = (String::new(), String::new());
            while let Some(s) = all.get(next.fetch_add(1, Ordering::Relaxed)) {
                let _ = self.replay(root, s, &mut a, &mut b);
            }
        };
        thread::scope(|sc| {
            for _ in 1..LANES.min(all.len()) {
                if thread::Builder::new()
                    .name("proj-inject".into())
                    .spawn_scoped(sc, lane)
                    .is_err()
                {
                    break;
                }
            }
            lane();
        });
    }

    #[cfg(target_os = "macos")]
    fn arm(&self, acts: &[Act<'_>]) -> Armed<'_> {
        self.sh.window.arm(acts)
    }

    #[cfg(target_os = "linux")]
    #[inline(always)]
    fn arm(&self, _acts: &[Act<'_>]) -> Idle {
        Idle
    }

    // what `path` is relative to for a replay in the directory `id`, which `path` names; it is then left empty. None when
    // it stays the path from the root
    #[cfg(target_os = "macos")]
    fn dir(
        &self,
        root: &OwnedFd,
        id: NodeId,
        path: &mut String,
    ) -> io::Result<Option<Arc<OwnedFd>>> {
        if id == ROOT {
            return Ok(None);
        }
        let last = lock(&self.last_dir).clone();
        let fd = match last.filter(|(d, _)| *d == id) {
            Some((_, fd)) => fd,
            None => {
                let fd = if super::coherence::native_module() {
                    open_dir(root, id, path)?
                } else {
                    match self.open_dir_still_at(root, id, path) {
                        // one that may not be listed can still be gone through
                        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
                        r => r?,
                    }
                };
                let fd = Arc::new(fd);
                *lock(&self.last_dir) = Some((id, fd.clone()));
                fd
            }
        };
        path.clear();
        Ok(Some(fd))
    }

    // the same for an entry by its node, with `path` then naming it; fails if the kernel has another there
    #[cfg(target_os = "macos")]
    fn entry(
        &self,
        root: &OwnedFd,
        (id, parent, name): (NodeId, NodeId, &Name),
        path: &mut String,
    ) -> io::Result<Option<Arc<OwnedFd>>> {
        let dir = self.dir(root, parent, path)?;
        push_name(path, name);
        if super::coherence::native_module() {
            is_at(dir.as_deref().unwrap_or(root), path, id)?;
        }
        Ok(dir)
    }

    // proj's own module gives everyone who has a file open one handle, so an open for writing here would take the place of
    // theirs, and against a cache drop and a reader of the same file it can lock the kernel up. there a file is told of
    // as changed by its path alone
    fn resizes_by_path(&self) -> bool {
        #[cfg(target_os = "macos")]
        return super::coherence::native_module();
        #[cfg(target_os = "linux")]
        false
    }

    // someone who looked the name up since has the new file under it already, and the kernel does nothing to move a file
    // onto itself: its names are dropped for another try, and what is left then is to say the file changed
    #[cfg(target_os = "macos")]
    fn show_replaced(
        &self,
        root: &OwnedFd,
        from: (NodeId, &Name),
        to: &str,
        rename: impl Fn() -> Result<(), Errno>,
    ) -> io::Result<()> {
        let missed = || {
            let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
            let id = t.ghost(from.0, from.1)?;
            t.get(id).map(|n| (id, n.meta.size, t.is_found(id)))
        };
        for wait in REPLACE_WAITS {
            match missed() {
                None => return Ok(()),
                // it is there already and stays there
                Some((_, _, true)) => break,
                Some(_) => {}
            }
            let _ = self.back.send(vec![Effect::InvalInode(from.0)]);
            thread::sleep(wait);
            rename()?;
        }
        let Some((id, size, _)) = missed() else {
            return Ok(());
        };
        self.resize(root, (from.0, to), (id, size))
    }

    // the kernel can have noted the date and size of a file, and is told others of it until the end of this. whoever
    // writes to it can close it at any moment, so it is held open for one of those too. `size`: one it is given with it
    #[cfg(target_os = "macos")]
    fn retell(
        &self,
        dir: &OwnedFd,
        name: &str,
        id: NodeId,
        size: Option<u64>,
    ) -> io::Result<Option<HeldOpen>> {
        let tree = || self.tree.read().unwrap_or_else(|e| e.into_inner());
        {
            let t = tree();
            let file = |n: &GNode| n.meta.kind == Kind::File;
            if !t.replaces() || !t.get(id).is_some_and(file) {
                return Ok(None);
            }
        }
        let held = {
            let _w = self.arm(&[Act::Open(id, false)]);
            HeldOpen::open(dir, name, id).ok_or(Errno::STALE)?
        };
        let mut t = super::fs::tree_write(&self.tree);
        let now = t.get(id).filter(|n| n.staging.is_none());
        let size = |n: &GNode| size.unwrap_or_else(|| n.kernel_size());
        if let Some(now) = now.map(|n| (n.meta.mtime_ns, size(n))) {
            t.tell(id, now);
        }
        Ok(Some(held))
    }

    // by its path, as `resizes_by_path` has it, which is looked at just before
    #[cfg(target_os = "macos")]
    fn resize(
        &self,
        dir: &OwnedFd,
        (parent, name): (NodeId, &str),
        (id, size): (NodeId, u64),
    ) -> io::Result<()> {
        is_at(dir, name, id)?;
        let path = rustix::fs::getpath(dir)?;
        let there = crate::sys::fs::open(path.as_c_str(), ROOT_FLAGS, Mode::empty())?;
        let ino = |d| rustix::fs::fstat(d).map(|s| (s.st_dev, s.st_ino));
        if ino(&there)? != ino(dir)? {
            return Err(Errno::STALE.into());
        }
        let _held = self.retell(dir, name, id, Some(size))?;
        let _w = self.arm(&[
            Act::Truncate(id, true, size),
            Act::SizeAt(parent, name.as_bytes(), size),
        ]);
        resize_nofollow(dir.as_fd(), name, size)
    }

    // the kernel takes a size only from a truncate and lets nobody truncate a read-only file, so it is told for the
    // moment that this one is not; the truncate's reply takes that back
    #[cfg(target_os = "linux")]
    fn resize_read_only(
        &self,
        root: &OwnedFd,
        node: NodeId,
        rel: &str,
        perm: u16,
        size: u64,
    ) -> io::Result<()> {
        self.sh.lent.store(node, Ordering::Release);
        self.sh.reached.store(0, Ordering::Release);
        let resized = rustix::fs::chmodat(root, rel, mode(perm | 0o200), AtFlags::empty())
            .and_then(|()| self.hit(node))
            .and_then(|()| {
                crate::sys::fs::openat(
                    root,
                    rel,
                    OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
            })
            .and_then(|fd| self.hit(node).map(|()| fd))
            .and_then(|fd| crate::sys::fs::ftruncate(&fd, size));
        let back = match resized {
            Ok(()) => Ok(()),
            Err(_) => rustix::fs::chmodat(root, rel, mode(perm), AtFlags::empty()),
        };
        self.sh.lent.store(0, Ordering::Release);
        Ok(resized.and(back)?)
    }

    fn replay(&self, root: &OwnedFd, s: &Synth, a: &mut String, b: &mut String) -> io::Result<()> {
        let mut left = RETRIES;
        loop {
            let done = self.inject(root, s, a, b);
            let Err(e) = &done else { return done };
            #[cfg(target_os = "macos")]
            {
                *lock(&self.last_dir) = None;
            }
            let missed = matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::ESTALE)
            );
            if left == 0 || !missed || !self.is_there(s) {
                return done;
            }
            left -= 1;
            // a program is renaming it, which is known here before the kernel has done it
            thread::sleep(RENAMED);
        }
    }

    // whether a changed file is one to be found. proj's own module is asked by number as well, and has its names checked
    fn is_there(&self, s: &Synth) -> bool {
        let (Synth::Modify { node } | Synth::Attrib { node }) = s else {
            return false;
        };
        #[cfg(target_os = "macos")]
        if super::coherence::native_module() {
            return false;
        }
        let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
        t.get(*node).is_some_and(|n| n.vis == Vis::Live)
            && t.visible_path_of(*node, &mut String::new())
    }

    // the kernel can still have another file at the name, and what was asked of that one says nothing of this
    fn hit(&self, node: NodeId) -> Result<(), Errno> {
        match self.sh.reached.swap(0, Ordering::AcqRel) {
            0 => Ok(()),
            n if n == node => Ok(()),
            _ => Err(Errno::STALE),
        }
    }

    // as `open_dir`, where the numbers are another module's: a rename is known here before the kernel makes it
    #[cfg(target_os = "macos")]
    fn open_dir_still_at(&self, root: &OwnedFd, id: NodeId, path: &str) -> io::Result<OwnedFd> {
        let at = crate::proto::RelPath::new(path).map_err(|_| io::Error::from(Errno::INVAL))?;
        let fd = crate::sys::open_beneath(root.as_fd(), &at, ROOT_FLAGS)?;
        let mut now = String::new();
        let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
        if t.visible_path_of(id, &mut now) && now == path {
            Ok(fd)
        } else {
            Err(Errno::STALE.into())
        }
    }

    // paths are computed under the read lock, the syscalls run with no lock held
    fn inject(&self, root: &OwnedFd, s: &Synth, a: &mut String, b: &mut String) -> io::Result<()> {
        match s {
            Synth::Create { parent, name, .. } => {
                let (id, kind, perm, link, size) = {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    let Some(id) = t.child(*parent, name.as_str()) else {
                        return Ok(());
                    };
                    let Some(n) = t.get(id) else { return Ok(()) };
                    if n.vis != Vis::PendingCreate || !t.visible_path_of(*parent, a) {
                        return Ok(());
                    }
                    (
                        id,
                        n.meta.kind,
                        n.meta.perm,
                        n.meta.link.clone(),
                        n.meta.size,
                    )
                };
                #[cfg(target_os = "macos")]
                let dir = self.dir(root, *parent, a)?;
                #[cfg(target_os = "macos")]
                let root = dir.as_deref().unwrap_or(root);
                push_name(a, name);
                let nm = name.as_str().as_bytes();
                match kind {
                    Kind::Dir => {
                        let _w = self.arm(&[Act::Lookup(*parent, nm), Act::Mkdir(*parent, nm)]);
                        crate::sys::fs::mkdirat(root, a.as_str(), mode(perm))?
                    }
                    Kind::Symlink => {
                        let Some(l) = link else { return Ok(()) };
                        let _w = self.arm(&[Act::Lookup(*parent, nm), Act::Symlink(*parent, nm)]);
                        crate::sys::fs::symlinkat(l.as_str(), root, a.as_str())?
                    }
                    Kind::File => {
                        let by_path = self.resizes_by_path();
                        let access = if by_path {
                            OFlags::RDONLY
                        } else {
                            OFlags::WRONLY
                        };
                        let flags = OFlags::CREATE
                            | OFlags::EXCL
                            | access
                            | OFlags::NOFOLLOW
                            | OFlags::CLOEXEC;
                        let fd = {
                            let _w = self.arm(&[
                                Act::Lookup(*parent, nm),
                                Act::Create(*parent, nm),
                                Act::Open(id, !by_path),
                            ]);
                            crate::sys::fs::openat(root, a.as_str(), flags, mode(perm))?
                        };
                        // whoever waited to write to it may hold the lock the truncate needs
                        if let Some(n) = super::fs::tree_write(&self.tree).get_mut(id) {
                            n.making = false;
                        }
                        // a file born with content also shows IN_MODIFY before its close, as natively
                        if size > 0 {
                            // the host can have put another in its place meanwhile, which the size is not of
                            #[cfg(target_os = "macos")]
                            {
                                let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                                if t.child(*parent, name.as_str()) != Some(id) {
                                    return Ok(());
                                }
                            }
                            #[cfg(target_os = "macos")]
                            if by_path {
                                return self.resize(root, (*parent, a), (id, size));
                            }
                            let _w = self.arm(&[Act::Truncate(id, true, size)]);
                            crate::sys::fs::ftruncate(&fd, size)?;
                        }
                    }
                }
            }
            Synth::Modify { node } | Synth::Attrib { node } => {
                #[cfg(target_os = "macos")]
                let at;
                #[cfg(target_os = "linux")]
                let date;
                let (kind, perm, size) = {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    let Some(n) = t.get(*node) else { return Ok(()) };
                    #[cfg(target_os = "linux")]
                    let seen = t.visible_path_of(*node, a);
                    #[cfg(target_os = "macos")]
                    let seen = {
                        at = t.visible_at(*node).filter(|_| *node != ROOT);
                        at.as_ref().is_some_and(|(p, _)| t.visible_path_of(*p, a))
                    };
                    if n.vis != Vis::Live || !seen {
                        return Err(Errno::NOENT.into());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        let plain = n.meta.kind == Kind::File && n.staging.is_none();
                        date = plain.then_some(n.meta.mtime_ns);
                    }
                    (n.meta.kind, n.meta.perm, n.meta.size)
                };
                if kind == Kind::Symlink {
                    return Ok(());
                }
                #[cfg(target_os = "macos")]
                let dir = match &at {
                    Some((parent, name)) => self.entry(root, (*node, *parent, name), a)?,
                    None => None,
                };
                #[cfg(target_os = "macos")]
                let root = dir.as_deref().unwrap_or(root);
                #[cfg(target_os = "macos")]
                let (parent, name) = at.as_ref().map_or((0, ""), |(p, n)| (*p, n.as_str()));
                let (modify, writable) = (
                    matches!(s, Synth::Modify { .. }) && kind == Kind::File,
                    perm & 0o200 != 0,
                );
                // with a writeback cache the kernel takes a file's date only from someone who sets it. both at once are
                // told of as a changed attribute
                #[cfg(target_os = "linux")]
                if !modify
                    && let Some(date) = date
                    && !SIZES_FROM_ATTRS.load(Ordering::Relaxed)
                {
                    let stamps = super::fs::stamps(date);
                    self.sh.reached.store(0, Ordering::Release);
                    let how = AtFlags::SYMLINK_NOFOLLOW;
                    rustix::fs::utimensat(root, a.as_str(), &stamps, how)?;
                    return Ok(self.hit(*node)?);
                }
                #[cfg(target_os = "linux")]
                if modify && !writable && !SIZES_FROM_ATTRS.load(Ordering::Relaxed) {
                    return self.resize_read_only(root, *node, a, perm, size);
                }
                if modify && writable {
                    #[cfg(target_os = "macos")]
                    if self.resizes_by_path() {
                        return self.resize(root, (parent, name), (*node, size));
                    }
                    // truncating to the current size raises IN_MODIFY without touching content
                    self.sh.reached.store(0, Ordering::Release);
                    let opened = {
                        let _w = self.arm(&[Act::Open(*node, true)]);
                        crate::sys::fs::openat(
                            root,
                            a.as_str(),
                            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                    };
                    match opened.and_then(|fd| self.hit(*node).map(|()| fd)) {
                        // macos has no fallocate, so a modify there is always the truncate
                        #[cfg(target_os = "linux")]
                        Ok(fd) if SIZES_FROM_ATTRS.load(Ordering::Relaxed) => {
                            let keep = rustix::fs::FallocateFlags::KEEP_SIZE;
                            return Ok(rustix::fs::fallocate(&fd, keep, 0, 1)?);
                        }
                        Ok(fd) => {
                            // renamed or replaced since, so what was opened can be another file
                            #[cfg(target_os = "macos")]
                            {
                                let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                                if t.visible_at(*node) != at {
                                    return Err(Errno::STALE.into());
                                }
                            }
                            let _w = self.arm(&[Act::Truncate(*node, true, size)]);
                            crate::sys::fs::ftruncate(&fd, size)?;
                            // fskit keeps its cached pages across a same-size truncate: zero and back drops them
                            #[cfg(target_os = "macos")]
                            if size > 0 {
                                let _w = self.arm(&[Act::Truncate(*node, true, 0)]);
                                let written = {
                                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                                    t.get(*node).is_none_or(|n| n.staging.is_some())
                                };
                                if !written {
                                    crate::sys::fs::ftruncate(&fd, 0)?;
                                    crate::sys::fs::ftruncate(&fd, size)?;
                                }
                            }
                            return Ok(());
                        }
                        #[cfg(target_os = "linux")]
                        Err(Errno::TXTBSY) => return Err(Errno::TXTBSY.into()),
                        #[cfg(target_os = "macos")]
                        Err(Errno::TXTBSY) => {}
                        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                #[cfg(target_os = "macos")]
                let _held = {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    let stale = |n: &GNode| n.stale.load(Ordering::Relaxed);
                    let stale = t.get(*node).is_some_and(stale);
                    drop(t);
                    match stale {
                        true => self.retell(root, a.as_str(), *node, None)?,
                        false => None,
                    }
                };
                let _w = self.arm(&[
                    Act::Chmod(*node, true, u32::from(perm) & 0o7777),
                    #[cfg(target_os = "macos")]
                    Act::ModeAt(parent, name.as_bytes(), u32::from(perm) & 0o7777),
                ]);
                self.sh.reached.store(0, Ordering::Release);
                rustix::fs::chmodat(root, a.as_str(), mode(perm), AtFlags::empty())?;
                self.hit(*node)?;
            }
            Synth::Delete { parent, name, dir } => {
                {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    let pending = t
                        .child(*parent, name.as_str())
                        .and_then(|id| t.get(id))
                        .is_some_and(|n| n.vis == Vis::PendingDelete);
                    if !pending || !t.visible_path_of(*parent, a) {
                        return Ok(());
                    }
                }
                #[cfg(target_os = "macos")]
                let at = self.dir(root, *parent, a)?;
                #[cfg(target_os = "macos")]
                let root = at.as_deref().unwrap_or(root);
                push_name(a, name);
                let nm = name.as_str().as_bytes();
                let (flags, last) = if *dir {
                    (AtFlags::REMOVEDIR, Act::Rmdir(*parent, nm))
                } else {
                    (AtFlags::empty(), Act::Unlink(*parent, nm))
                };
                let _w = self.arm(&[Act::Lookup(*parent, nm), last]);
                crate::sys::fs::unlinkat(root, a.as_str(), flags)?;
            }
            Synth::Move {
                from_parent,
                from,
                to_parent,
                to,
            } => {
                {
                    let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
                    #[cfg(target_os = "macos")]
                    if t.ghost(*from_parent, from).is_none() {
                        return Ok(());
                    }
                    if !t.visible_path_of(*from_parent, a) || !t.visible_path_of(*to_parent, b) {
                        return Ok(());
                    }
                }
                let (out, into) = (root, root);
                #[cfg(target_os = "macos")]
                let (left, entered) = (
                    self.dir(root, *from_parent, a)?,
                    self.dir(root, *to_parent, b)?,
                );
                #[cfg(target_os = "macos")]
                let (out, into) = (
                    left.as_deref().unwrap_or(out),
                    entered.as_deref().unwrap_or(into),
                );
                push_name(a, from);
                push_name(b, to);
                let (src, dst) = (from.as_str().as_bytes(), to.as_str().as_bytes());
                let rename = || {
                    let _w = self.arm(&[
                        Act::Lookup(*from_parent, src),
                        Act::Lookup(*to_parent, dst),
                        Act::Rename(*from_parent, src, *to_parent, dst),
                    ]);
                    #[cfg(target_os = "macos")]
                    lock(&self.sh.asked).insert((*to_parent, to.clone()), Asked::default());
                    let r = crate::sys::fs::renameat(out, a.as_str(), into, b.as_str());
                    #[cfg(target_os = "macos")]
                    lock(&self.sh.asked).remove(&(*to_parent, to.clone()));
                    r
                };
                rename()?;
                #[cfg(target_os = "macos")]
                if from.as_str().starts_with(NEW_PREFIX) {
                    return self.show_replaced(into, (*from_parent, from), b, rename);
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_kernel_that_asks_again_and_again_is_given_each_file_in_turn() {
        let (mut asked, made) = (Asked::default(), std::cell::Cell::new(0));
        let files: Vec<(NodeId, u64)> = (10..13).map(|id| (id, 1)).collect();
        let mut next = |files: &[(NodeId, u64)]| {
            let list = || {
                made.set(made.get() + 1);
                files.to_vec()
            };
            asked.next(list).map(|(id, _)| id)
        };
        let first: Vec<_> = (0..7).map(|_| next(&files)).collect();
        let all = [None, None, None, Some(10), Some(11), Some(12), Some(10)];
        assert_eq!((first.as_slice(), made.get()), (all.as_slice(), 1));
        // one that came meanwhile has its turn as well, and a kernel that never stops costs little
        let rest: Vec<_> = (0..1020).filter_map(|_| next(&[(20, 1)])).collect();
        assert!(rest.contains(&20) && made.get() <= 17, "{}", made.get());
        let mut none = Asked::default();
        assert!((0..9).all(|_| none.next(Vec::new).is_none()));
    }

    #[test]
    fn only_the_armed_operations_match() {
        let w = Window::new();
        let _g = w.arm(&[Act::Lookup(5, b"a"), Act::Create(5, b"a")]);
        assert!(w.matches(&Act::Lookup(5, b"a")));
        assert!(w.matches(&Act::Create(5, b"a")));
        assert!(!w.matches(&Act::Lookup(5, b"b")));
        assert!(!w.matches(&Act::Lookup(6, b"a")));
        assert!(!w.matches(&Act::Mkdir(5, b"a")));
        assert!(!w.matches(&Act::Unlink(5, b"a")));
        assert!(!w.matches(&Act::Open(5, true)));
    }

    #[test]
    fn a_user_request_arriving_during_an_injection_is_not_taken_for_it() {
        let w = Window::new();
        let injected = Act::Create(7, b"new.txt");
        let user = Act::Create(7, b"other.txt");
        let guard = w.arm(&[injected]);
        thread::scope(|s| {
            let (w, i, u) = (&w, &injected, &user);
            let from_injection = s.spawn(move || w.matches(i));
            let from_user = s.spawn(move || w.matches(u));
            assert!(from_injection.join().unwrap());
            assert!(!from_user.join().unwrap());
        });
        drop(guard);
    }

    #[test]
    fn injections_armed_at_once_each_match_until_their_own_guard_drops() {
        let w = Window::new();
        let first = w.arm(&[Act::Lookup(5, b"a"), Act::Create(5, b"a")]);
        let second = w.arm(&[Act::Lookup(5, b"b"), Act::Create(5, b"b")]);
        assert!(w.matches(&Act::Create(5, b"a")));
        assert!(w.matches(&Act::Create(5, b"b")));
        drop(first);
        assert!(!w.matches(&Act::Lookup(5, b"a")));
        assert!(!w.matches(&Act::Create(5, b"a")));
        assert!(w.matches(&Act::Lookup(5, b"b")));
        drop(second);
        assert!(!w.matches(&Act::Create(5, b"b")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_size_or_mode_meant_for_another_file_of_the_name_is_known() {
        let (w, n) = (Window::new(), b"out.o".as_slice());
        let armed = w.arm(&[Act::Truncate(7, true, 40), Act::SizeAt(3, n, 40)]);
        assert!(w.matches(&Act::SizeAt(3, n, 40)) && !w.matches(&Act::Truncate(8, true, 40)));
        assert!(!w.matches(&Act::SizeAt(3, n, 41)) && !w.matches(&Act::SizeAt(3, b"o", 40)));
        assert!(!w.matches(&Act::ModeAt(3, n, 40)) && !w.matches(&Act::SizeAt(4, n, 40)));
        drop(armed);
        assert!(!w.matches(&Act::SizeAt(3, n, 40)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_name_dropped_for_the_kernel_takes_one_request_and_leaves_a_users() {
        let w = Window::new();
        let act = Act::Drop(1, b"f");
        assert!(!w.takes(&act));
        let armed = w.arm(&[act]);
        assert!(!w.takes(&Act::Drop(1, b"g")) && !w.matches(&Act::Unlink(1, b"f")));
        assert!(w.takes(&act));
        assert!(!w.takes(&act), "that one is a user's");
        drop(armed);
        drop(w.arm(&[act]));
        assert!(!w.takes(&act));
    }

    #[test]
    fn a_disarmed_window_matches_nothing() {
        let w = Window::new();
        let acts = [
            Act::Lookup(1, b"a"),
            Act::Open(2, true),
            Act::Truncate(2, true, 5),
            Act::Chmod(2, true, 0o644),
            Act::Rename(1, b"a", 1, b"b"),
        ];
        for a in &acts {
            assert!(!w.matches(a), "{a:?} matched before anything was armed");
        }
        {
            let _g = w.arm(&acts);
            for a in &acts {
                assert!(w.matches(a), "{a:?} did not match while armed");
            }
        }
        for a in &acts {
            assert!(!w.matches(a), "{a:?} matched after the guard dropped");
        }
    }

    #[test]
    fn arming_again_leaves_nothing_of_the_last_operation() {
        let w = Window::new();
        drop(w.arm(&[Act::Unlink(3, b"x")]));
        let _g = w.arm(&[Act::Rmdir(3, b"y")]);
        assert!(!w.matches(&Act::Unlink(3, b"x")));
        assert!(w.matches(&Act::Rmdir(3, b"y")));
    }

    #[test]
    fn a_rename_matches_only_when_both_ends_do() {
        let w = Window::new();
        let _g = w.arm(&[Act::Rename(1, b"a", 2, b"b")]);
        assert!(w.matches(&Act::Rename(1, b"a", 2, b"b")));
        assert!(!w.matches(&Act::Rename(1, b"a", 2, b"c")));
        assert!(!w.matches(&Act::Rename(1, b"a", 3, b"b")));
        assert!(!w.matches(&Act::Rename(2, b"a", 2, b"b")));
        assert!(!w.matches(&Act::Rename(1, b"x", 2, b"b")));
    }

    #[test]
    fn inode_operations_need_the_injector_s_kind_of_handle_and_open() {
        let w = Window::new();
        let _g = w.arm(&[
            Act::Open(9, true),
            Act::Truncate(9, true, 7),
            Act::Chmod(9, true, 0o600),
        ]);
        assert!(w.matches(&Act::Open(9, true)));
        assert!(w.matches(&Act::Truncate(9, true, 7)));
        assert!(w.matches(&Act::Chmod(9, true, 0o600)));
        assert!(!w.matches(&Act::Open(9, false)));
        assert!(!w.matches(&Act::Truncate(9, false, 7)));
        assert!(!w.matches(&Act::Chmod(9, false, 0o600)));
        assert!(
            !w.matches(&Act::Truncate(9, true, 0)),
            "a save that empties the file is not the injector's"
        );
        assert!(!w.matches(&Act::Chmod(9, true, 0o644)));
        assert!(!w.matches(&Act::Open(10, true)));
        assert!(!w.matches(&Act::Fallocate(9, true)));
        assert!(!w.matches(&Act::Link(9, b"n")));
        assert!(!w.matches(&Act::Mknod(9, b"n")));
    }

    #[test]
    fn an_operation_that_can_never_be_the_injector_s_is_not_held() {
        let w = Window::new();
        let _g = w.arm(&[Act::Truncate(4, false, 3), Act::Chmod(4, false, 0o644)]);
        assert!(!w.matches(&Act::Truncate(4, true, 3)));
        assert!(!w.matches(&Act::Chmod(4, true, 0o644)));
        assert!(!w.matches(&Act::Truncate(4, false, 3)));
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use super::*;
        use crate::guest::tree::{GDomain, ROOT, dir_meta};
        use crate::proto::Meta;

        fn bare() -> Injector {
            wired(GTree::new()).0
        }

        // an injector whose queues the test reads in place of the worker
        fn wired(t: GTree) -> (Injector, Receiver<Queued>, Receiver<Queued>) {
            let (tx, rx) = bounded(QUEUE_MAX);
            let (fast, fast_rx) = bounded(FAST_MAX);
            let inj = Injector {
                tx,
                fast,
                sh: Arc::new(Shared::new()),
                tree: Arc::new(RwLock::new(t)),
                #[cfg(target_os = "linux")]
                mount: PathBuf::new(),
            };
            (inj, rx, fast_rx)
        }

        fn delete(parent: NodeId, name: &str, dir: bool) -> Synth {
            Synth::Delete {
                parent,
                name: Name::new(name).unwrap(),
                dir,
            }
        }

        fn mv(from_parent: NodeId, from: &str, to_parent: NodeId, to: &str) -> Synth {
            Synth::Move {
                from_parent,
                from: Name::new(from).unwrap(),
                to_parent,
                to: Name::new(to).unwrap(),
            }
        }

        fn live(t: &mut GTree, parent: NodeId, name: &str, dir: bool) -> NodeId {
            let id = pending(t, parent, name, dir);
            t.get_mut(id).unwrap().vis = Vis::Live;
            id
        }

        fn drained(rx: &Receiver<Queued>) -> Vec<Synth> {
            rx.try_iter().map(|q| q.1).collect()
        }

        // the senders a test feeds a worker through, in offer order
        struct Feeds {
            sh: Arc<Shared>,
            normal: Sender<Queued>,
            fast: Sender<Queued>,
            _stop: Sender<()>,
            _back: Receiver<Vec<Effect>>,
        }

        impl Feeds {
            fn normal(&self, s: Synth) {
                let seq = self.sh.seq.fetch_add(1, Ordering::Relaxed);
                self.normal.send((seq, s)).unwrap();
            }

            fn stamp(&self, s: Synth) -> Queued {
                (self.sh.seq.fetch_add(1, Ordering::Relaxed), s)
            }

            fn fast(&self, s: Synth) {
                let seq = self.sh.seq.fetch_add(1, Ordering::Relaxed);
                lock(&self.sh.fast_seqs).push_back(seq);
                self.fast.send((seq, s)).unwrap();
            }
        }

        fn worker_at(t: GTree, mount: PathBuf) -> (Worker, Feeds) {
            let (normal, rx) = bounded(QUEUE_MAX);
            let (fast, fast_rx) = bounded(FAST_MAX);
            let (stop_tx, stop) = bounded(1);
            let (back, back_rx) = bounded(BACK_MAX);
            let sh = Arc::new(Shared::new());
            let w = Worker {
                rx,
                fast: fast_rx,
                stop,
                sh: sh.clone(),
                mount,
                before: None,
                tree: Arc::new(RwLock::new(t)),
                back,
                #[cfg(target_os = "macos")]
                last_dir: Mutex::new(None),
            };
            let feeds = Feeds {
                sh,
                normal,
                fast,
                _stop: stop_tx,
                _back: back_rx,
            };
            (w, feeds)
        }

        fn worker(t: GTree) -> (Worker, Feeds) {
            worker_at(t, PathBuf::new())
        }

        fn gather(w: &Worker, batch: &mut Vec<Synth>, path: &mut String) -> Option<Synth> {
            w.gather(batch, path, || w.rx.try_recv().ok(), |_| true)
                .map(|q| q.1)
        }

        // runs the worker's choice of next batch and says which queue it came from
        fn turn(w: &Worker, turns: &mut Turns) -> (bool, Vec<Synth>) {
            let mut batch = Vec::new();
            assert!(w.next_batch(turns, &mut batch, &mut String::new()));
            let first = turns.streak > 0;
            (first, batch)
        }

        #[test]
        fn a_root_create_no_queued_event_names_goes_ahead_of_the_backlog() {
            let mut t = GTree::new();
            let d = live(&mut t, ROOT, "d", true);
            pending(&mut t, d, "x", false);
            pending(&mut t, ROOT, "late", false);
            let (inj, rx, fast) = wired(t);
            assert!(inj.offer(create(d, "x", false)));
            assert!(inj.offer(create(ROOT, "late", false)));
            assert_eq!(drained(&rx), [create(d, "x", false)]);
            assert_eq!(drained(&fast), [create(ROOT, "late", false)]);
        }

        #[test]
        fn a_root_name_an_earlier_event_still_names_keeps_its_place() {
            let mut t = GTree::new();
            let old = live(&mut t, ROOT, "n", false);
            let (inj, rx, fast) = wired(t);
            // a modify queued for the old file keeps its delete in order, and the new file's create behind both
            assert!(inj.offer(Synth::Modify { node: old }));
            assert!(inj.offer(delete(ROOT, "n", false)));
            assert!(inj.offer(create(ROOT, "n", false)));
            assert_eq!(
                drained(&rx),
                [
                    Synth::Modify { node: old },
                    delete(ROOT, "n", false),
                    create(ROOT, "n", false)
                ]
            );
            assert!(drained(&fast).is_empty());
            // once the worker has run them the name is free again
            for s in [delete(ROOT, "n", false), create(ROOT, "n", false)] {
                inj.sh.release(&s);
            }
            assert!(inj.offer(create(ROOT, "n", false)));
            assert_eq!(drained(&fast), [create(ROOT, "n", false)]);
        }

        #[test]
        fn a_delete_that_goes_first_still_precedes_a_create_of_the_same_name() {
            let mut t = GTree::new();
            live(&mut t, ROOT, "n", false);
            let (inj, rx, fast) = wired(t);
            assert!(inj.offer(delete(ROOT, "n", false)));
            assert!(inj.offer(create(ROOT, "n", false)));
            assert_eq!(drained(&fast), [delete(ROOT, "n", false)]);
            assert_eq!(drained(&rx), [create(ROOT, "n", false)]);
        }

        #[test]
        fn a_move_into_the_root_waits_for_events_naming_either_end() {
            let mut t = GTree::new();
            let src = live(&mut t, ROOT, "src", true);
            live(&mut t, src, "ready", false);
            pending(&mut t, src, "fresh", false);
            let made = pending(&mut t, ROOT, "made", true);
            pending(&mut t, made, "inner", false);
            let (inj, rx, fast) = wired(t);
            assert!(inj.offer(mv(src, "ready", ROOT, "ready")));
            assert_eq!(drained(&fast), [mv(src, "ready", ROOT, "ready")]);
            // its source is still to be created
            assert!(inj.offer(create(src, "fresh", false)));
            assert!(inj.offer(mv(src, "fresh", ROOT, "fresh")));
            // its target is named by a queued delete
            assert!(inj.offer(delete(ROOT, "busy", false)));
            assert!(inj.offer(mv(src, "other", ROOT, "busy")));
            // its source directory is not in the kernel yet
            assert!(inj.offer(mv(made, "inner", ROOT, "inner")));
            assert!(drained(&fast).is_empty());
            assert_eq!(
                drained(&rx),
                [
                    create(src, "fresh", false),
                    mv(src, "fresh", ROOT, "fresh"),
                    delete(ROOT, "busy", false),
                    mv(src, "other", ROOT, "busy"),
                    mv(made, "inner", ROOT, "inner"),
                ]
            );
        }

        #[test]
        fn a_root_directory_delete_stays_behind_its_children() {
            let mut t = GTree::new();
            let d = live(&mut t, ROOT, "d", true);
            live(&mut t, d, "x", false);
            let (inj, rx, fast) = wired(t);
            assert!(inj.offer(delete(d, "x", false)));
            assert!(inj.offer(delete(ROOT, "d", true)));
            assert!(drained(&fast).is_empty());
            assert_eq!(
                drained(&rx),
                [delete(d, "x", false), delete(ROOT, "d", true)]
            );
        }

        fn scratch() -> (PathBuf, u64) {
            let dir = std::env::temp_dir();
            let dev = fd_dev(&open_root(&dir).unwrap()).unwrap();
            (dir, dev)
        }

        #[test]
        fn the_wait_ends_when_the_volume_shows_in_a_fake_mount_table() {
            let table = [("apfs", 5u64), ("apfs", 5), ("fskit", 9)];
            let mut polls = 0usize;
            let got = wait_until(
                Duration::from_secs(60),
                || {
                    let (ty, dev) = table[polls.min(table.len() - 1)];
                    polls += 1;
                    mount_mac::shows_volume(ty, dev, Some(5)).then_some(dev)
                },
                || false,
            );
            assert!(matches!(got, Wait::Ready(9)));
            assert_eq!(polls, 3);
        }

        #[test]
        fn a_volume_that_never_shows_times_out_without_waiting_past_the_limit() {
            let got = wait_until(Duration::ZERO, || None::<u64>, || panic!("slept"));
            assert!(matches!(got, Wait::Timeout));
            let seen = wait_until(Duration::ZERO, || Some(1u8), || panic!("slept"));
            assert!(matches!(seen, Wait::Ready(1)));
        }

        #[test]
        fn a_stop_request_ends_the_wait() {
            let got = wait_until(Duration::from_secs(60), || None::<u8>, || true);
            assert!(matches!(got, Wait::Stopped));
            let (tx, rx) = bounded::<()>(1);
            assert!(!stop_requested(&rx));
            tx.send(()).unwrap();
            assert!(stop_requested(&rx));
        }

        #[test]
        fn a_root_opened_before_the_volume_showed_is_not_accepted() {
            let (dir, dev) = scratch();
            assert!(find_root(&dir, Some(dev)).is_none());
            assert!(find_root(&dir, Some(dev ^ 1)).is_some());
        }

        #[test]
        fn a_verified_root_is_used_and_a_missing_one_is_reopened() {
            let (dir, dev) = scratch();
            let mut r = Root {
                fd: open_root(&dir),
                mount: dir.clone(),
                vol: dev,
                before: Some(dev ^ 1),
            };
            assert!(r.verified().is_some());
            r.fd = None;
            assert!(r.verified().is_some());
        }

        #[test]
        fn a_root_on_the_pre_mount_device_is_never_used() {
            let (dir, dev) = scratch();
            let mut r = Root {
                fd: open_root(&dir),
                mount: dir,
                vol: dev,
                before: Some(dev),
            };
            assert!(r.verified().is_none());
            assert!(r.fd.is_none());
        }

        #[test]
        fn a_root_that_is_not_on_the_volume_is_refused_even_after_reopening() {
            let (dir, dev) = scratch();
            let mut r = Root {
                fd: open_root(&dir),
                mount: dir,
                vol: dev ^ 1,
                before: None,
            };
            assert!(r.verified().is_none());
        }

        #[test]
        fn the_injector_starts_only_once_the_volume_shows_and_hands_the_root_to_the_self_test() {
            let (dir, dev) = scratch();
            let tree = Arc::new(RwLock::new(GTree::new()));
            let (seen_tx, seen_rx) = bounded(1);
            let boot: Boot = Box::new(move |root| {
                seen_tx.send(root.is_some()).unwrap();
                Ident::Claim
            });
            let (inj, thread, _back) =
                Injector::start_probed(&dir, tree, Some(dev ^ 1), boot).unwrap();
            assert_eq!(seen_rx.recv_timeout(Duration::from_secs(5)), Ok(true));
            thread.stop();
            assert_eq!(inj.fault(), None);
            assert_eq!(inj.skipped(), 0);
        }

        #[test]
        fn a_stop_while_the_volume_has_not_shown_never_runs_the_self_test() {
            let (dir, dev) = scratch();
            let tree = Arc::new(RwLock::new(GTree::new()));
            let (seen_tx, seen_rx) = bounded(1);
            let boot: Boot = Box::new(move |_| {
                let _ = seen_tx.send(());
                Ident::Claim
            });
            let (_inj, thread, _back) =
                Injector::start_probed(&dir, tree, Some(dev), boot).unwrap();
            thread.stop();
            assert!(seen_rx.try_recv().is_err());
        }

        #[test]
        fn nothing_is_recognised_until_an_identification_is_decided() {
            let inj = bare();
            inj.sh.tid.store(42, Ordering::Release);
            let act = Act::Lookup(2, b"f");
            let _g = inj.sh.window.arm(&[act]);
            assert!(!inj.recognises(42, &act));
            assert!(!inj.recognises(0, &act));
        }

        #[test]
        fn under_the_window_only_the_armed_operation_is_recognised_whatever_the_pid() {
            let inj = bare();
            inj.sh.ident.store(IDENT_WINDOW, Ordering::Release);
            let act = Act::Unlink(2, b"f");
            assert!(!inj.recognises(0, &act));
            let g = inj.sh.window.arm(&[act]);
            assert!(inj.recognises(0, &act));
            assert!(!inj.recognises(0, &Act::Unlink(2, b"g")));
            drop(g);
            assert!(!inj.recognises(0, &act));
        }

        #[test]
        fn a_change_strays_only_to_another_file_under_the_name_and_never_from_a_known_program() {
            let inj = bare();
            let name = Name::new("f").unwrap();
            let _g = inj.sh.window.arm(&[
                Act::Chmod(7, true, 0o644),
                Act::ModeAt(3, b"f", 0o644),
                Act::Truncate(7, true, 40),
                Act::SizeAt(3, b"f", 40),
            ]);
            let mode = |id| inj.strayed(id, (3, &name), None, Some(0o100644));
            let size = |id| inj.strayed(id, (3, &name), Some(40), None);
            inj.sh.ident.store(IDENT_PID, Ordering::Release);
            assert!(!mode(8) && !size(8));
            inj.sh.ident.store(IDENT_WINDOW, Ordering::Release);
            assert!(mode(8) && size(8));
            assert!(!mode(7) && !size(7), "a program's own change to that file");
        }

        #[test]
        fn under_the_pid_identification_the_window_is_ignored() {
            let inj = bare();
            inj.sh.ident.store(IDENT_PID, Ordering::Release);
            inj.sh.tid.store(42, Ordering::Release);
            let act = Act::Mkdir(2, b"d");
            assert!(inj.recognises(42, &act));
            assert!(!inj.recognises(0, &act));
            let _g = inj.sh.window.arm(&[act]);
            assert!(!inj.recognises(0, &act));
        }

        fn create(parent: NodeId, name: &str, dir: bool) -> Synth {
            Synth::Create {
                parent,
                name: Name::new(name).unwrap(),
                dir,
            }
        }

        fn pending(t: &mut GTree, parent: NodeId, name: &str, dir: bool) -> NodeId {
            let meta = if dir {
                dir_meta(0o755)
            } else {
                Meta {
                    kind: Kind::File,
                    ..dir_meta(0o644)
                }
            };
            t.insert(
                parent,
                Name::new(name).unwrap(),
                meta,
                GDomain::Synced,
                Vis::PendingCreate,
            )
        }

        #[test]
        fn queued_creates_the_kernel_can_take_together_form_one_batch() {
            let mut t = GTree::new();
            let seen = t.insert(
                ROOT,
                Name::new("seen").unwrap(),
                dir_meta(0o755),
                GDomain::Synced,
                Vis::Live,
            );
            let new_dir = pending(&mut t, ROOT, "new", true);
            for (p, n) in [(seen, "a"), (seen, "b"), (ROOT, "c"), (new_dir, "x")] {
                pending(&mut t, p, n, false);
            }
            let (w, feeds) = worker(t);
            for s in [
                create(seen, "b", false),
                create(ROOT, "c", false),
                create(ROOT, "new", true),
                create(new_dir, "x", false),
                create(seen, "a", false),
            ] {
                feeds.normal(s);
            }
            let mut path = String::new();
            let mut batch = vec![create(seen, "a", false)];
            // a child of a directory still to be created waits for it
            let carry = gather(&w, &mut batch, &mut path);
            assert_eq!(
                batch,
                [
                    create(seen, "a", false),
                    create(seen, "b", false),
                    create(ROOT, "c", false),
                    create(ROOT, "new", true),
                ]
            );
            assert_eq!(carry, Some(create(new_dir, "x", false)));
            let mut batch = vec![create(new_dir, "x", false)];
            assert_eq!(gather(&w, &mut batch, &mut path), None);
            assert_eq!(batch.len(), 1);
            // the same name twice is never injected side by side
            let mut batch = vec![create(seen, "a", false)];
            assert_eq!(
                gather(&w, &mut batch, &mut path),
                Some(create(seen, "a", false))
            );
            assert_eq!(batch.len(), 1);
            w.tree.write().unwrap().get_mut(new_dir).unwrap().vis = Vis::Live;
            feeds.normal(create(ROOT, "c", false));
            let mut batch = vec![create(new_dir, "x", false)];
            assert_eq!(gather(&w, &mut batch, &mut path), None);
            assert_eq!(
                batch,
                [create(new_dir, "x", false), create(ROOT, "c", false)]
            );
            feeds.normal(Synth::Modify { node: seen });
            let mut batch = vec![create(seen, "b", false)];
            assert_eq!(
                gather(&w, &mut batch, &mut path),
                Some(Synth::Modify { node: seen })
            );
            assert_eq!(batch.len(), 1);
        }

        #[test]
        fn priority_creates_are_batched_until_one_that_cannot_join() {
            let mut t = GTree::new();
            live(&mut t, ROOT, "old", false);
            let (w, feeds) = worker(t);
            for i in 0..3 {
                feeds.fast(create(ROOT, &format!("a{i}"), false));
            }
            feeds.fast(delete(ROOT, "old", false));
            feeds.fast(create(ROOT, "b", false));
            let mut turns = Turns::default();
            let names =
                |n: &[&str]| -> Vec<Synth> { n.iter().map(|n| create(ROOT, n, false)).collect() };
            assert_eq!(turn(&w, &mut turns), (true, names(&["a0", "a1", "a2"])));
            assert_eq!(
                turn(&w, &mut turns),
                (true, vec![delete(ROOT, "old", false)])
            );
            assert_eq!(turn(&w, &mut turns), (true, names(&["b"])));
        }

        #[test]
        fn a_stream_of_priority_batches_still_serves_an_older_queued_event() {
            let mut t = GTree::new();
            let seen = live(&mut t, ROOT, "seen", false);
            let (w, feeds) = worker(t);
            feeds.normal(Synth::Modify { node: seen });
            for i in 0..(FAST_STREAK + 2) * BATCH_MAX {
                feeds.fast(create(ROOT, &format!("r{i}"), false));
            }
            let mut turns = Turns::default();
            for _ in 0..FAST_STREAK {
                let (first, batch) = turn(&w, &mut turns);
                assert!(first);
                assert_eq!(batch.len(), BATCH_MAX);
            }
            assert_eq!(
                turn(&w, &mut turns),
                (false, vec![Synth::Modify { node: seen }])
            );
            assert!(turn(&w, &mut turns).0);
        }

        #[test]
        fn a_queued_event_offered_after_a_waiting_priority_one_never_overtakes_it() {
            let mut t = GTree::new();
            let seen = live(&mut t, ROOT, "seen", true);
            let (w, feeds) = worker(t);
            feeds.normal(create(seen, "a", false));
            feeds.fast(create(ROOT, "p", false));
            feeds.normal(create(seen, "b", false));
            let mut turns = Turns {
                streak: FAST_STREAK,
                ..Turns::default()
            };
            // the older queued create is served, but the one offered after the priority create waits for it
            assert_eq!(
                turn(&w, &mut turns),
                (false, vec![create(seen, "a", false)])
            );
            assert_eq!(turn(&w, &mut turns), (true, vec![create(ROOT, "p", false)]));
            assert_eq!(
                turn(&w, &mut turns),
                (false, vec![create(seen, "b", false)])
            );
        }

        #[test]
        fn a_queued_head_read_after_an_empty_priority_check_waits_for_an_older_priority_event() {
            let mut t = GTree::new();
            let sub = pending(&mut t, ROOT, "sub", true);
            pending(&mut t, sub, "inner", false);
            let (w, feeds) = worker(t);
            // the worker found no priority event, then the directory went to priority and its child was read as the head
            feeds.fast(create(ROOT, "sub", true));
            let mut turns = Turns {
                normal: Some(feeds.stamp(create(sub, "inner", false))),
                ..Turns::default()
            };
            let mut batch = Vec::new();
            assert!(w.take_turn(&mut turns, &mut batch, &mut String::new()));
            assert_eq!(batch, [create(ROOT, "sub", true)]);
            assert!(lock(&w.sh.fast_seqs).is_empty());
            assert_eq!(
                turns.normal.as_ref().map(|q| &q.1),
                Some(&create(sub, "inner", false))
            );
        }

        // the open for writing waits at a fifo for its reader, which is when everything is renamed
        #[test]
        fn a_file_renamed_during_its_replay_is_found_again_and_no_other_is_touched() {
            let dir =
                std::env::temp_dir().join(format!("proj-inject-moved-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("d")).unwrap();
            let fifo = dir.join("d/f");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(made.unwrap().success());

            let mut t = GTree::new();
            let d = live(&mut t, ROOT, "d", true);
            let node = live(&mut t, d, "f", false);
            t.get_mut(node).unwrap().meta.size = 5;
            let (w, _feeds) = worker_at(t, dir.clone());
            let root = open_root(&dir).unwrap();
            thread::scope(|sc| {
                let run = sc.spawn(|| {
                    let (mut a, mut b) = (String::new(), String::new());
                    w.replay(&root, &Synth::Modify { node }, &mut a, &mut b)
                });
                let end = Instant::now() + Duration::from_secs(10);
                while w.sh.window.armed.load(Ordering::Acquire) == 0 && Instant::now() < end {
                    thread::sleep(Duration::from_millis(1));
                }
                for (from, to) in [("d", "old"), ("old/f", "old/g")] {
                    let path = |p| crate::proto::RelPath::new(p).unwrap();
                    let (from, to) = (path(from), path(to));
                    let mut t = w.tree.write().unwrap();
                    t.apply(&crate::proto::Change::Rename { from, to }, &mut Vec::new());
                }
                std::fs::rename(dir.join("d"), dir.join("old")).unwrap();
                std::fs::write(dir.join("old/g"), b"new").unwrap();
                std::fs::create_dir(dir.join("d")).unwrap();
                std::fs::write(&fifo, b"another").unwrap();
                let flags = OFlags::RDONLY | OFlags::NONBLOCK;
                let reader = crate::sys::fs::open(dir.join("old/f"), flags, Mode::empty());
                run.join().unwrap().unwrap();
                drop(reader);
            });
            assert_eq!(std::fs::metadata(dir.join("old/g")).unwrap().len(), 5);
            assert_eq!(std::fs::read(&fifo).unwrap(), b"another");

            let gone = w.open_dir_still_at(&root, d, "d").unwrap_err();
            assert_eq!(gone.raw_os_error(), Some(libc::ESTALE));
            // nor is a file told another length that cannot be held open for it
            #[cfg(target_os = "macos")]
            {
                assert!(w.retell(&root, "none", node, None).unwrap().is_none());
                w.tree.write().unwrap().replace_files(true);
                let gone = w.retell(&root, "none", node, None).map(|_| ());
                let gone = gone.unwrap_err();
                assert_eq!(gone.raw_os_error(), Some(libc::ESTALE));
            }
            assert!(w.open_dir_still_at(&root, d, "old").is_ok());
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_change_that_came_to_another_file_of_the_name_is_shown_once_more() {
            let (base, _) = scratch();
            let dir = base.join(format!("proj-inject-hit-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(dir.join("f"))
                .status();
            assert!(made.unwrap().success());
            let mut t = GTree::new();
            let node = live(&mut t, ROOT, "f", false);
            t.get_mut(node).unwrap().meta.size = 5;
            let (w, _feeds) = worker_at(t, dir.clone());
            let root = open_root(&dir).unwrap();
            thread::scope(|sc| {
                let run = sc.spawn(|| {
                    let (mut a, mut b) = (String::new(), String::new());
                    w.replay(&root, &Synth::Modify { node }, &mut a, &mut b)
                });
                let end = Instant::now() + Duration::from_secs(10);
                while w.sh.window.armed.load(Ordering::Acquire) == 0 && Instant::now() < end {
                    thread::sleep(Duration::from_millis(1));
                }
                // the kernel has yet to put it where another one was
                w.sh.reached.store(node + 1, Ordering::Release);
                std::fs::rename(dir.join("f"), dir.join("before")).unwrap();
                std::fs::write(dir.join("f"), b"new").unwrap();
                let flags = OFlags::RDONLY | OFlags::NONBLOCK;
                let reader = crate::sys::fs::open(dir.join("before"), flags, Mode::empty());
                run.join().unwrap().unwrap();
                drop(reader);
            });
            assert_eq!(std::fs::metadata(dir.join("f")).unwrap().len(), 5);
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_parallel_batch_arms_every_lane_in_the_window_at_once() {
            let (base, _) = scratch();
            let dir = base.join(format!("proj-inject-lanes-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut t = GTree::new();
            let mut all = Vec::new();
            for i in 0..LANES {
                let name = format!("p{i}");
                let made = std::process::Command::new("mkfifo")
                    .arg(dir.join(&name))
                    .status()
                    .unwrap();
                assert!(made.success());
                all.push(Synth::Modify {
                    node: live(&mut t, ROOT, &name, false),
                });
            }
            let (w, _feeds) = worker_at(t, dir.clone());
            let root = open_root(&dir).unwrap();
            // each lane's open for writing blocks on its fifo until a reader comes, with its operation armed
            let peak = thread::scope(|sc| {
                let run = sc.spawn(|| w.inject_parallel(&root, &all));
                let end = Instant::now() + Duration::from_secs(10);
                let mut peak = 0;
                while peak < LANES && Instant::now() < end {
                    peak = peak.max(w.sh.window.armed.load(Ordering::Acquire));
                    thread::sleep(Duration::from_millis(1));
                }
                let readers: Vec<OwnedFd> = (0..LANES)
                    .filter_map(|i| {
                        crate::sys::fs::open(
                            dir.join(format!("p{i}")),
                            OFlags::RDONLY | OFlags::NONBLOCK,
                            Mode::empty(),
                        )
                        .ok()
                    })
                    .collect();
                run.join().unwrap();
                drop(readers);
                peak
            });
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(peak, LANES);
            assert_eq!(w.sh.window.armed.load(Ordering::Acquire), 0);
        }

        #[test]
        fn a_burst_of_creates_is_replayed_in_full_with_children_after_their_directory() {
            let (base, dev) = scratch();
            let dir = base.join(format!("proj-inject-burst-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::create_dir_all(dir.join("seen")).unwrap();
            let mut t = GTree::new();
            let seen = live(&mut t, ROOT, "seen", true);
            let sub = pending(&mut t, ROOT, "sub", true);
            let inner = pending(&mut t, sub, "inner", false);
            let mut files: Vec<NodeId> = (0..64)
                .map(|i| pending(&mut t, ROOT, &format!("f{i:02}"), false))
                .collect();
            files.extend((0..64).map(|i| pending(&mut t, seen, &format!("g{i:02}"), false)));
            let tree = Arc::new(RwLock::new(t));
            let (inj, thread, _back) =
                Injector::start_probed(&dir, tree.clone(), Some(dev ^ 1), Box::new(|_| Ident::Pid))
                    .unwrap();
            assert!(inj.offer(create(ROOT, "sub", true)));
            assert!(inj.offer(create(sub, "inner", false)));
            for i in 0..64 {
                assert!(inj.offer(create(ROOT, &format!("f{i:02}"), false)));
                assert!(inj.offer(create(seen, &format!("g{i:02}"), false)));
            }
            let live = |id| {
                tree.read()
                    .unwrap()
                    .get(id)
                    .is_some_and(|n| n.vis == Vis::Live)
            };
            let end = Instant::now() + Duration::from_secs(10);
            while !(live(inner) && files.iter().all(|&f| live(f))) && Instant::now() < end {
                thread::sleep(Duration::from_millis(5));
            }
            thread.stop();
            let made = dir.join("sub").join("inner").is_file()
                && (0..64).all(|i| dir.join(format!("f{i:02}")).is_file())
                && (0..64).all(|i| dir.join("seen").join(format!("g{i:02}")).is_file());
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(live(inner) && files.iter().all(|&f| live(f)));
            assert!(
                made,
                "every create reached the directory, the child after its parent"
            );
            assert_eq!(inj.skipped(), 0);
        }
    }
}
