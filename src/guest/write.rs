use super::cache::{
    BlobCache, BlobRef, DELTA_CAP, RemoteSlot, TmpBlob, WAIT, hash_fd, io_errno, lock, pread_full,
    pwrite_all, read_len, rpc_errno, wire_errno,
};
use super::moves::Moves;
use super::peek;
use super::pipe::{self, NOTHING, Payload, Pipe, Ticket, Told};
use super::tree::{GNode, NodeId, Vis};
use crate::delta;
use crate::index::tree::StatKey;
use crate::merge::merge3;
use crate::net::rpc::RpcError;
use crate::proto::{
    Body, Bytes, Change, DELTA_MIN, Expect, INLINE_MAX, IndexId, Kind, LinkTarget, MERGE_MAX, Meta,
    Mk, Name, Notice, NoticeKind, Op, RelPath, Reply, Version, WireErr,
};
use crate::sys;
use crate::sys::fd::{AsFd, BorrowedFd, OwnedFd};
use crate::tui::{feed::Entry, now_ms};
use crossbeam_channel::{Receiver, Sender, unbounded};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MERGE_TRIES: u32 = 3;
pub const REFUSED: i32 = libc::ECANCELED;
const RACY_NS: i64 = 100_000_000;
// a new file this large commits in place and waits for the host instead of pipelining a copy
const BORROW_MIN: u64 = 1 << 20;
const ASYNC_WAIT: Duration = Duration::from_secs(30);
// deletes the host has not answered for; below the pipe's window so commits keep room beside them
pub const DELETES_MAX: usize = 64;
// refused deletes remembered; past this the oldest is forgotten
const REFUSED_MAX: usize = 256;
// a program that deletes a name and puts another file there does so at once; later writers know what is there
const REFUSED_KEPT: Duration = Duration::from_secs(30);
// how long a caller waits on deletes ahead of it before it gets an error; they stay queued
const DELETE_WAIT: Duration = Duration::from_secs(90);
const DELETE_POLL: Duration = Duration::from_millis(50);
// answers to creations remembered until they are settled; past this what the host said meanwhile is asked again
const HEARD_MAX: usize = 4096;
// what the settler gives the host to say what a path holds, so one slow answer does not stall the rest
const LOOK_WAIT: Duration = Duration::from_secs(5);
// how often the host is asked what a name holds, on one new link after the other
const ASK_TRIES: u32 = 8;
// how often a mode is sent for a file that is saved again each time
const MODE_TRIES: u32 = 16;
// unanswered content remembered as this guest's own
const UNHEARD_MAX: usize = 64;
// how long what the host tells of a directory can take to catch up with its answers for what is in it
const LATELY: Duration = Duration::from_secs(2);

// what came back for an op
struct Heard {
    reply: Result<Reply, i32>,
    // whether a send of it that was not answered may have landed
    resent: bool,
    // the link the host answered on
    on: Option<u64>,
    at: Instant,
}

impl Heard {
    // what the host has there is known already
    fn known(m: Meta, on: Option<u64>) -> Self {
        let (current, inline) = (Some(m), None);
        Self {
            reply: Ok(Reply::Conflict { current, inline }),
            resent: false,
            on,
            at: Instant::now(),
        }
    }
}

pub type NoticeFn = Arc<dyn Fn(Notice) + Send + Sync>;
pub type FeedFn = Arc<dyn Fn(Entry) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flushed {
    Clean,
    // pipelined create: a close that waits settles it, one that parks leaves it to the settler
    Sent(Version),
    Committed {
        meta: Meta,
        merged: bool,
        // where it was made anew on a host that had it no more, which may have been told here already
        anew: Option<RelPath>,
        // what the copy still holds, when that was merged and the copy left as it was
        own: Option<Version>,
    },
}

// work for the settler thread
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    // the host answered the commit of a new file whose last handle closed without waiting for it
    Settle(u32),
    // the host answered an mk or, with `set`, a setattr sent without waiting
    Landed {
        at: SentFor,
        set: Option<AttrSet>,
        what: Landing,
    },
    Removed {
        unlink: Unlink,
        what: Removal,
    },
    // a link is back: names the host could not be asked about are looked at again
    Recheck,
    // the same once the host is past something it was given up on. nothing of this guest's waits for that
    Past,
    Stop,
}

// a name something from here reached the host by, and the content of a file
#[derive(Clone)]
struct Arrived {
    at: Instant,
    path: RelPath,
    ver: Option<Version>,
}

// names something made here was sent for, each with the one it has here since the host renamed the directory and with where
// it points if it is a link, which the host does not tell. it may have got to it only after that, and put it in a
// directory made at the old name since
type Strayed = BTreeMap<RelPath, (RelPath, Option<Meta>)>;

// what the host did not answer for, or could not be asked about, until it can be
#[derive(Default)]
struct Doubts {
    // names, with what was saved there
    names: Vec<(RelPath, Option<NodeId>)>,
    moves: Vec<LostMove>,
    no: u64,
}

// a rename that failed here and may have landed
#[derive(Clone)]
pub struct LostMove {
    no: u64,
    pub from: RelPath,
    pub to: RelPath,
    // it no longer can: what the host has is what came of it
    pub past: bool,
    asked: u32,
}

impl Doubts {
    fn name(&mut self, path: RelPath, saved: Option<NodeId>) {
        let at = (path, saved);
        if !self.names.contains(&at) {
            self.names.push(at);
        }
    }

    fn move_(&mut self, from: RelPath, to: RelPath) -> u64 {
        self.no += 1;
        let (no, past, asked) = (self.no, false, 0);
        self.moves.retain(|m| m.from != from || m.to != to);
        self.moves.push(LostMove {
            no,
            from,
            to,
            past,
            asked,
        });
        no
    }

    fn pass(&mut self, no: u64) {
        let of = self.moves.iter_mut().filter(|m| m.no == no);
        of.for_each(|m| m.past = true);
    }
}

// asks what is at a name and changes nothing, in its place among what was sent
fn ask(path: &RelPath) -> Op {
    Op::Remove {
        path: path.clone(),
        expect: NOTHING,
    }
}

// the node that was born as `born`, and the name something was sent for
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentFor {
    pub node: NodeId,
    pub born: u64,
    pub path: RelPath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttrSet {
    pub expect: Expect,
    pub perm: Option<u16>,
    pub mtime_ns: Option<i64>,
    pub was: Was,
}

// an entry as it was when a mode or time was sent for it
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Was {
    pub others: u32,
    pub ver: Option<Version>,
    // how often programs had set its mode, and its times
    pub sets: (u32, u32),
    // the mode and time the host is known to have had
    pub attrs: Option<(u16, i64)>,
}

impl AttrSet {
    // both as one, unless somebody else's content came between them
    pub fn then(self, later: Self) -> Option<Self> {
        let (a, b) = (self.was, later.was);
        (a.others == b.others).then_some(Self {
            expect: later.expect,
            perm: later.perm.or(self.perm),
            mtime_ns: later.mtime_ns.or(self.mtime_ns.filter(|_| a.ver == b.ver)),
            was: Was {
                sets: (
                    later.perm.map_or(a.sets.0, |_| b.sets.0),
                    later.mtime_ns.map_or(a.sets.1, |_| b.sets.1),
                ),
                attrs: a.attrs,
                ..b
            },
        })
    }

    // what of it no program has set again
    pub fn last(mut self, sets: (u32, u32)) -> Self {
        self.perm = self.perm.filter(|_| sets.0 == self.was.sets.0);
        self.mtime_ns = self.mtime_ns.filter(|_| sets.1 == self.was.sets.1);
        self
    }

    // what is left of it for the entry as it is `now` and shows `perm` and `mtime_ns`: somebody may have set others since
    pub fn still(self, now: Was, perm: u16, mtime_ns: i64) -> Self {
        let (was, known) = (self.was, self.was.attrs);
        let mut left = self.last(now.sets);
        left.perm = left
            .perm
            .filter(|p| known.is_none_or(|(old, _)| perm == old || perm == *p));
        left.mtime_ns = left.mtime_ns.filter(|m| {
            now.ver == was.ver && known.is_none_or(|(_, old)| mtime_ns == old || mtime_ns == *m)
        });
        left
    }
}

// content sent to a name and not answered for, and what a save of it was to take the place of. None for a file that was
// moved there: its program heard that this failed, so it is not to be lost
#[derive(Clone, PartialEq, Eq)]
struct Unheard {
    path: RelPath,
    ver: Version,
    over: Option<Expect>,
    spent: Spent,
}

// whether the host is known to be past it: what it has of the kind from then on, somebody put back
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spent {
    No,
    // once what was on its way here is answered
    Soon,
    Yes,
}

// what the host tells of a name while this lasts does not end what is known of the saves lost there
pub struct Aim<'a> {
    writer: &'a Writer,
    path: RelPath,
}

impl Drop for Aim<'_> {
    fn drop(&mut self) {
        let mut aims = lock(&self.writer.aims);
        if let Some(i) = aims.iter().position(|p| *p == self.path) {
            aims.swap_remove(i);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unlink {
    pub key: u64,
    pub path: RelPath,
    pub expect: Expect,
    // other content of this guest's the host may hold there, from sends it never answered
    pub ours: Vec<Version>,
    // what it was here, for a host that has numbered it anew since
    pub shown: Option<Box<Meta>>,
    pub stand: (NodeId, u64),
    pub retried: bool,
    // no program asked for it, so nobody is told when something else is there by now
    pub quiet: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Removal {
    Done,
    // the host has nothing at that name
    Missing,
    NotEmpty,
    Kept {
        current: Option<Meta>,
        inline: Option<Bytes>,
    },
}

impl Removal {
    fn of(r: Result<Reply, RpcError>) -> Self {
        match r {
            Ok(Reply::Done { .. }) => Self::Done,
            Ok(Reply::Conflict { current: None, .. }) | Err(RpcError::Wire(WireErr::NotFound)) => {
                Self::Missing
            }
            Ok(Reply::Conflict { current, inline }) => Self::Kept { current, inline },
            Err(RpcError::Wire(WireErr::NotEmpty)) => Self::NotEmpty,
            _ => Self::Kept {
                current: None,
                inline: None,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    Gone,
    Ignored,
    File(Meta),
    Dir,
    Link,
    Unknown,
}

type Gone = (u64, RelPath, Instant);

#[derive(Default)]
struct Deletes {
    pending: Mutex<(u64, Vec<Gone>)>,
    cv: Condvar,
    refused: Mutex<Refused>,
}

fn oldest<'a>(gone: impl Iterator<Item = &'a Gone>) -> Option<Instant> {
    gone.map(|(_, _, at)| *at).min()
}

// how long a caller waits for the host: for an answer, and for the deletes ahead of it
#[derive(Clone, Copy)]
struct Limits {
    answer: Duration,
    deletes: Duration,
}

// what a refused delete still has to stop: the next overwrite of the name and the next fsync of its directory
#[derive(Default)]
struct Refused {
    names: VecDeque<(RelPath, Instant)>,
    dirs: VecDeque<(RelPath, Instant)>,
}

fn remember(q: &mut VecDeque<(RelPath, Instant)>, path: RelPath, now: Instant) {
    q.retain(|(p, at)| *p != path && now.duration_since(*at) < REFUSED_KEPT);
    if q.len() >= REFUSED_MAX {
        q.pop_front();
    }
    q.push_back((path, now));
}

fn take(q: &mut VecDeque<(RelPath, Instant)>, path: &RelPath, now: Instant) -> bool {
    q.iter()
        .position(|(p, _)| p == path)
        .and_then(|i| q.remove(i))
        .is_some_and(|(_, at)| now.duration_since(at) < REFUSED_KEPT)
}

// a place among the pending deletes, given back on drop unless the delete was sent
pub struct DeleteSlot<'a> {
    writer: &'a Writer,
    key: u64,
}

impl DeleteSlot<'_> {
    pub fn sent(self) -> u64 {
        let key = self.key;
        std::mem::forget(self);
        key
    }

    pub fn key(&self) -> u64 {
        self.key
    }
}

impl Drop for DeleteSlot<'_> {
    fn drop(&mut self) {
        self.writer.delete_done(self.key);
    }
}

// what the host said to an op sent without waiting, as far as the settler cares
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Landing {
    // with the host's time of the change
    Done(i64),
    // the host's entry is not what the op expected
    Conflict(Option<Meta>),
    // the host's rules say the path is ignored
    Ignored,
    // the host has nothing there
    Gone,
    // anything else, as the errno a late write error carries
    Failed(i32),
}

impl Landing {
    fn of(r: Result<Reply, RpcError>) -> Self {
        match r {
            Ok(Reply::Done { meta }) => Self::Done(meta.ctime_ns),
            Ok(Reply::Conflict { current, .. }) => Self::Conflict(current),
            Ok(_) => Self::Failed(libc::EIO),
            Err(RpcError::Wire(WireErr::Ignored)) => Self::Ignored,
            Err(RpcError::Wire(WireErr::NotFound)) => Self::Gone,
            Err(RpcError::Wire(WireErr::TooLarge)) => Self::Failed(libc::EFBIG),
            Err(RpcError::Wire(WireErr::GitClaimed)) => Self::Failed(libc::EBUSY),
            Err(_) => Self::Failed(libc::EIO),
        }
    }
}

// how attr_new dealt with a chmod or utimes of a file the host has not answered for yet
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attr {
    // recorded for, or merged into, a commit that has not gone out
    Folded,
    // queued behind the commit without waiting
    Queued,
    // not a new file, or its content moved on: the caller does it as for any file the host has
    Sync,
}

// closes that left their commit to the settler and are not settled yet
#[derive(Default)]
struct Parked {
    n: Mutex<usize>,
    // how many ever ended, changed with `n` held
    ended: AtomicU64,
    cv: Condvar,
}

impl Parked {
    fn add(&self) {
        *lock(&self.n) += 1;
    }

    fn done(&self) {
        let mut n = lock(&self.n);
        *n = n.saturating_sub(1);
        self.ended.fetch_add(1, SeqCst);
        drop(n);
        self.cv.notify_all();
    }
}

// refused: the edit lost a CAS race and was discarded; restore the node to `current` and invalidate it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub errno: i32,
    pub refused: bool,
    pub current: Option<Meta>,
    // what the copy that was to be saved still holds, where such a file stays as its programs have it
    pub own: Option<Box<Version>>,
    // and what that was to go over
    pub over: Option<Box<Expect>>,
}

impl Refusal {
    fn err(errno: i32) -> Self {
        Self {
            errno,
            refused: false,
            current: None,
            own: None,
            over: None,
        }
    }
}

pub struct OpenW<'a> {
    pub path: &'a RelPath,
    pub base: Option<Version>,
    pub perm: u16,
    pub trunc: bool,
    pub staging: Option<u32>,
    // the last save of it failed: the base is what that left here, and this what the next goes over
    pub over: Option<Expect>,
}

// local: the source is a Local overlay file being moved into the synced domain, with its perm
#[derive(Clone, Copy)]
pub struct RenameReq<'a> {
    pub from: &'a RelPath,
    pub to: &'a RelPath,
    pub from_expect: Expect,
    pub to_expect: Expect,
    pub staging: Option<u32>,
    pub local: Option<(BorrowedFd<'a>, u16)>,
    // the source is this guest's own save: a refused rename discards it on both sides, as a staged one does
    pub discard: bool,
    // what the source is, for a rename that turns out to have landed and whose reply is lost
    pub meta: Option<&'a Meta>,
    // what it goes over
    pub over: Option<&'a Meta>,
    // something the host has in a directory that goes over an empty one: found there, the rename has landed
    pub inside: Option<&'a Name>,
    pub made: &'a [Ticket],
}

// what the host said is there counts on the link it came on, so with another one it is asked again
fn ask_again(asked: &mut u32) -> Result<(), Refusal> {
    *asked += 1;
    if *asked < ASK_TRIES {
        return Ok(());
    }
    Err(Refusal::err(libc::EIO))
}

// the host numbers a file anew once it has hashed it, and refuses the number it had: the same file is then named by
// its content
pub fn numbered_anew(
    expect: Expect,
    shown: Option<&Meta>,
    current: Option<&Meta>,
) -> Option<Expect> {
    let (Expect::Ver(_), Some(was), Some(now)) = (expect, shown, current) else {
        return None;
    };
    was.same_file(now)
        .then(|| now.version())
        .flatten()
        .map(Expect::Is)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolve {
    Merged(Vec<u8>),
    Refuse,
}

// a side that is None could not be loaded (missing, too large, unreadable) and forces a refusal
pub fn resolve(base: Option<&[u8]>, ours: Option<&[u8]>, theirs: Option<&[u8]>) -> Resolve {
    match (base, ours, theirs) {
        (Some(b), Some(o), Some(t)) => merge3(b, o, t).map_or(Resolve::Refuse, Resolve::Merged),
        _ => Resolve::Refuse,
    }
}

// a file only this guest has made has no host version yet, so it alone is not held to one
pub fn node_expect(n: &GNode, index: IndexId) -> Expect {
    match n.over {
        Some(e @ Expect::Is(_)) => e,
        None if !n.is_pending() || n.ver != 0 => n.expect(index),
        _ => Expect::Any,
    }
}

// the same for a mode or date
pub fn attr_expect(n: &GNode, index: IndexId) -> Expect {
    if n.gives_way() {
        n.expect_there(index)
    } else {
        node_expect(n, index)
    }
}

// the CAS expectation for a rename target: the version last served to an open of it, else its current one
pub fn dest_expect(node: Option<&GNode>, index: IndexId) -> Expect {
    match node {
        None => Expect::Absent,
        Some(n) if n.vis == Vis::PendingDelete => Expect::Absent,
        Some(n) => match (n.meta.kind, n.read_ver) {
            (Kind::File, Some(v)) if n.over.is_none() => Expect::Is(v),
            _ => node_expect(n, index),
        },
    }
}

fn goes_over(st: &Staged) -> Box<Expect> {
    Box::new(st.base.map_or(Expect::Absent, Expect::Is))
}

type Mark = (StatKey, i64);

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

fn mark(stat: StatKey) -> Mark {
    (stat, now_ns())
}

// a stat taken within the timestamp granularity of a write cannot prove the content is unchanged
fn trusted(m: Option<&Mark>, cur: &StatKey) -> bool {
    m.is_some_and(|(s, at)| s == cur && s.mtime_ns.saturating_add(RACY_NS) < *at)
}

// an mtime set on the staging copy stands for the commit only while nothing was written after it
fn stamped(st: &Staged, stat: &StatKey) -> Option<i64> {
    st.want_mtime
        .filter(|m| sys::stored_mtime(*m) == stat.mtime_ns)
}

fn fetch_deadline(size: u64) -> Instant {
    Instant::now() + WAIT + Duration::from_millis(size >> 12)
}

fn overwrite(fd: BorrowedFd<'_>, data: &[u8]) -> Result<(), i32> {
    pwrite_all(fd, data, 0).map_err(|e| io_errno(&e))?;
    crate::sys::fs::ftruncate(fd, data.len() as u64).map_err(|e| e.raw_os_error())
}

#[derive(Default)]
struct Cell {
    r: Mutex<Option<Result<Reply, RpcError>>>,
    cv: Condvar,
    // answered, even after a waiter took the answer: a release waiting only for the reply must not miss it
    fired: std::sync::atomic::AtomicBool,
    // a close left this answer to the settler; set only before the answer arrives, taken by put
    parked: std::sync::atomic::AtomicBool,
}

impl Cell {
    // true when a parked close is waiting on this answer, so the caller must wake the settler
    fn put(&self, r: Result<Reply, RpcError>) -> bool {
        let mut g = lock(&self.r);
        *g = Some(r);
        self.fired.store(true, std::sync::atomic::Ordering::Release);
        drop(g);
        self.cv.notify_all();
        self.parked.swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    // false when the answer is already in: the closer has it at hand and settles it itself
    fn park(&self) -> bool {
        let _g = lock(&self.r);
        if self.fired.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        self.parked
            .store(true, std::sync::atomic::Ordering::Release);
        true
    }

    // the host answered; a link that can never carry the request again is not an answer
    fn has_answer(&self) -> bool {
        matches!(*lock(&self.r), Some(Ok(_) | Err(RpcError::Wire(_))))
    }

    fn fired(&self) -> bool {
        let _g = lock(&self.r);
        self.fired.load(std::sync::atomic::Ordering::Acquire)
    }

    fn failed(&self) -> bool {
        matches!(*lock(&self.r), Some(Err(RpcError::Wire(_))))
    }

    fn wait(&self, deadline: Instant) -> Option<Result<Reply, RpcError>> {
        let mut g = lock(&self.r);
        loop {
            if let Some(r) = g.take() {
                return Some(r);
            }
            // an answer already taken will not come again
            if self.fired.load(std::sync::atomic::Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            g = match self.cv.wait_timeout(g, deadline - now) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    fn ready(&self, deadline: Instant) {
        let mut g = lock(&self.r);
        while g.is_none() && !self.fired.load(std::sync::atomic::Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            g = match self.cv.wait_timeout(g, deadline - now) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }
}

struct Pending {
    ticket: Ticket,
    // the name it was sent under
    path: RelPath,
    tmp: TmpBlob,
    ver: Version,
    stat: Mark,
    cell: Arc<Cell>,
    // the expectation the queued commit was sent with
    base: Expect,
    maybe: Vec<Version>,
    // it holds the host's changes too, after this many conflicts
    merged: bool,
    conflicts: u32,
    // what the copy holds, where it was left as it is, and what it was written over
    own: Option<Version>,
    was: Expect,
}

impl Pending {
    fn unanswered(&self) -> bool {
        !self.cell.has_answer()
    }
}

// where a staging copy belongs. apart from the entry, which a whole upload holds
struct Place {
    path: RelPath,
    node: Option<NodeId>,
}

struct Staged {
    id: u32,
    at: Arc<Mutex<Place>>,
    fd: Arc<OwnedFd>,
    base: Option<Version>,
    base_ref: Option<BlobRef>,
    perm: u16,
    synced: Option<Mark>,
    pending: Option<Pending>,
    // the tree has a queued save as the file's content, and the host has not taken it yet
    ahead: bool,
    // a merge that heard no answer, and what the copy held as that was made
    merge: Option<(Version, Version)>,
    // committed straight from the staging file: the cache gets it when the last handle goes
    unpublished: Option<Version>,
    handles: u32,
    refused: bool,
    // a truncate without a handle owns one handle count until an open adopts it or it is committed
    deferred: bool,
    // out of the table: a reopen racing the last release must not reuse it
    closed: bool,
    // its name was unlinked: open handles keep a private copy that is never committed
    unlinked: bool,
    // the last handle closed with the first commit unanswered: the settler finishes the close, for this node
    orphan: Option<NodeId>,
    // a commit went out that nothing pending stands for, so the host may hold the file
    sent: bool,
    // what attr_new was asked to set on a new file; a commit carries them, and the commit's reply shows them
    want_perm: Option<u16>,
    want_mtime: Option<i64>,
}

impl Staged {
    fn path(&self) -> RelPath {
        lock(&self.at).path.clone()
    }

    fn node(&self) -> Option<NodeId> {
        lock(&self.at).node
    }

    fn go(&self, path: RelPath) {
        lock(&self.at).path = path;
    }
}

type Placed = (Arc<Mutex<Staged>>, Arc<Mutex<Place>>, Arc<OwnedFd>);

#[derive(Default)]
struct Table {
    map: FxHashMap<u32, Placed>,
    next: u32,
}

enum Next {
    Merged(Vec<u8>, Version),
    Refuse(Option<Meta>, Option<(Version, Vec<u8>)>),
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Rename {
        from: &'a RelPath,
        from_expect: Expect,
        made: &'a [Ticket],
    },
    // the mode is for a file that is new there
    Commit {
        perm: u16,
    },
}

// what is shown here of the two files of a change
#[derive(Clone, Copy, Default)]
struct Shown<'a> {
    from: Option<&'a Meta>,
    to: Option<&'a Meta>,
    inside: Option<&'a Name>,
}

// what a rename left at the new name, and whether it holds somebody else's changes too
pub struct Renamed {
    pub meta: Meta,
    pub merged: bool,
    // what was renamed, when that is not what the host has there now
    pub own: Option<Version>,
}

impl From<Written> for Renamed {
    fn from(w: Written) -> Self {
        Self {
            meta: w.meta,
            merged: w.merged.is_some(),
            own: w.own,
        }
    }
}

struct Written {
    meta: Meta,
    ver: Option<Version>,
    merged: Option<Vec<u8>>,
    // what that was merged from
    own: Option<Version>,
}

fn body_for(fd: BorrowedFd<'_>, size: u64, base: Option<&BlobRef>) -> Result<(Body, Payload), i32> {
    if size == 0 {
        return Ok((Body::Empty, Payload::None));
    }
    if size <= INLINE_MAX as u64 {
        return Ok((
            Body::Inline(Bytes(read_len(fd, size, INLINE_MAX as u64)?)),
            Payload::None,
        ));
    }
    if (DELTA_MIN..=DELTA_CAP).contains(&size)
        && let Some(b) = base.filter(|b| b.is_complete() && b.size() > 0 && b.size() <= DELTA_CAP)
    {
        let new = read_len(fd, size, DELTA_CAP)?;
        let sigs = delta::sigs(&b.read_all(DELTA_CAP)?);
        if let Some(e) = delta::encode(&new, &sigs) {
            return Ok((
                Body::Delta {
                    ops: e.ops.clone(),
                    data_len: e.data_len,
                },
                Payload::Literals {
                    new,
                    ops: e.ops,
                    data_len: e.data_len,
                },
            ));
        }
    }
    // the pipe sends the chunks after this returns, so it holds its own descriptor
    let fd = fd.try_clone_to_owned().map_err(|e| io_errno(&e))?;
    Ok((Body::Stream { len: size }, Payload::File { fd, len: size }))
}

// precondition for every method: the paths are Synced; Local and ignored paths never reach the host
pub struct Writer {
    cache: Arc<BlobCache>,
    remote: Arc<RemoteSlot>,
    pipe: Arc<Pipe>,
    notice: NoticeFn,
    feed: FeedFn,
    table: Mutex<Table>,
    jobs: Sender<Job>,
    jobs_rx: Receiver<Job>,
    parked: Arc<Parked>,
    deletes: Deletes,
    limits: Mutex<Limits>,
    // when the host answered for a save of a node, to tell what it said of the name before from what it said since, and
    // for which name
    heard: Arc<Mutex<FxHashMap<NodeId, (Instant, RelPath)>>>,
    open: Arc<Mutex<Doubts>>,
    // see take_left
    left: Mutex<Vec<(RelPath, Version)>>,
    pub moves: Moves,
    // the latest last: found there, it is this guest's own
    unheard: Mutex<VecDeque<Unheard>>,
    // links and directories a rename may have moved to a name, though its program heard that it failed
    carried: Mutex<VecDeque<(RelPath, Kind, Option<LinkTarget>)>>,
    // names something is on its way to that expects what was there before
    aims: Mutex<Vec<RelPath>>,
    // the names something from here reached the host by in the last moments
    arrived: Arc<Mutex<VecDeque<Arrived>>>,
    strayed: Mutex<Strayed>,
    read_only: bool,
    // edits that failed after their program was told they were done; only ever rises
    lost: AtomicU64,
    // a copy that lost to the host stays as its programs have it: see `keep_copies`
    keeps: AtomicBool,
    // a copy is made another only while nobody writes to one
    writes: RwLock<()>,
}

fn note_arrived(arrived: &Mutex<VecDeque<Arrived>>, path: RelPath, ver: Option<Version>) {
    let mut q = lock(arrived);
    while q.front().is_some_and(|p| p.at.elapsed() >= LATELY) {
        q.pop_front();
    }
    let at = Instant::now();
    q.push_back(Arrived { at, path, ver });
}

fn note_heard(
    heard: &Mutex<FxHashMap<NodeId, (Instant, RelPath)>>,
    node: NodeId,
    at: (Instant, RelPath),
) {
    let mut h = lock(heard);
    if h.len() >= HEARD_MAX {
        h.clear();
    }
    h.insert(node, at);
}

// keeps the queue above zero for work that nothing else counts
pub struct Queued<'a>(&'a Writer);

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.parked_done();
    }
}

impl Writer {
    pub fn new(cache: Arc<BlobCache>, pipe: Arc<Pipe>, notice: NoticeFn) -> Self {
        let remote = cache.remote().clone();
        let (jobs, jobs_rx) = unbounded();
        Self {
            cache,
            remote,
            pipe,
            notice,
            feed: Arc::new(|_: Entry| {}),
            table: Mutex::new(Table::default()),
            jobs,
            jobs_rx,
            parked: Arc::default(),
            deletes: Deletes::default(),
            limits: Mutex::new(Limits {
                answer: WAIT * 2,
                deletes: DELETE_WAIT,
            }),
            heard: Arc::default(),
            open: Arc::default(),
            moves: Moves::default(),
            unheard: Mutex::default(),
            carried: Mutex::default(),
            aims: Mutex::default(),
            arrived: Arc::default(),
            strayed: Mutex::default(),
            left: Mutex::default(),
            read_only: false,
            lost: AtomicU64::new(0),
            keeps: AtomicBool::new(false),
            writes: RwLock::default(),
        }
    }

    #[cfg(test)]
    pub fn limit(&self, answer: Duration, deletes: Duration) {
        *lock(&self.limits) = Limits { answer, deletes };
    }

    fn commit_deadline(&self, size: u64) -> Instant {
        Instant::now() + lock(&self.limits).answer + Duration::from_millis(size >> 12)
    }

    // a new link: the host's view of the tree comes first and what is queued goes out after it
    pub fn pause(&self) {
        self.pipe.pause();
    }

    pub fn resume(&self) {
        self.pipe.resume();
        let sure = {
            let l = lock(&self.open);
            l.names.is_empty() && l.moves.is_empty()
        };
        if !sure || self.has_strayed() {
            self.recheck();
        }
    }

    pub fn recheck(&self) {
        self.parked.add();
        let _ = self.jobs.send(Job::Recheck);
    }

    pub fn ask_later(&self, path: RelPath) {
        self.ask_later_of(path, None);
    }

    fn ask_later_of(&self, path: RelPath, saved: Option<NodeId>) {
        lock(&self.open).name(path, saved);
    }

    // the host tells a guest nothing of its own changes, and the answer to one that was given up on goes unheard. so it is
    // asked once it is past that, which a question in the same queue is
    fn ask_behind(&self, path: &RelPath, past: impl Fn(&mut Doubts) + Send + 'static) {
        let open = self.open.clone();
        let jobs = self.jobs.clone();
        let told = move |r, _| {
            if !matches!(r, Err(RpcError::Closed | RpcError::Timeout)) {
                past(&mut lock(&open));
                let _ = jobs.send(Job::Past);
            }
        };
        let end = Instant::now() + ASYNC_WAIT;
        let _ = self
            .pipe
            .push_told(ask(path), Payload::None, end, Box::new(told), None, None);
    }

    // how the rename ended could not be told yet. false once that was so a few times
    pub fn ask_again_of(&self, d: &LostMove) -> bool {
        let no = d.no;
        let more = {
            let mut l = lock(&self.open);
            let of = l.moves.iter_mut().find(|m| m.no == no);
            of.is_some_and(|m| {
                m.asked += 1;
                m.asked < ASK_TRIES
            })
        };
        if more {
            self.ask_behind(&d.to, move |l| l.pass(no));
        }
        more
    }

    // whether the host is past all that was sent for a path
    pub fn is_past(&self, path: &RelPath) -> bool {
        let op = ask(path);
        let mk = move |_: Option<Body>| Some(op.clone());
        let heard = self.send_told(&mk, None, self.commit_deadline(0), &[], None);
        heard.is_ok_and(|h| h.reply != Err(libc::EIO))
    }

    // the renames that may have put something at path on the host, or taken the directory it is in away.
    // what is made there meanwhile could be refused after its program was told it exists
    pub fn doubts(&self, path: &RelPath) -> Vec<LostMove> {
        let d = &lock(&self.open).moves;
        d.iter()
            .filter(|m| path.starts_with(&m.to) || *path != m.from && path.starts_with(&m.from))
            .cloned()
            .collect()
    }

    pub fn doubts_in(&self, dir: &RelPath) -> Vec<LostMove> {
        let d = &lock(&self.open).moves;
        let into = d.iter().filter(|m| m.to.starts_with(dir));
        into.cloned().collect()
    }

    pub fn all_doubts(&self) -> Vec<LostMove> {
        lock(&self.open).moves.clone()
    }

    // new files `inside` the directory go where it went, and so does what is queued for them
    pub fn followed(&self, from: &RelPath, to: &RelPath, inside: &dyn Fn(NodeId) -> bool) {
        self.pipe.rebase(from, to);
        self.moves.renamed();
        for (_, path, _) in &mut lock(&self.deletes.pending).1 {
            if let Some(now) = pipe::moved(path, from, to) {
                *path = now;
            }
        }
        self.moved(from, to, inside);
    }

    // whether the host may have this content from a write that failed here
    pub fn may_be_ours(&self, v: Version) -> bool {
        lock(&self.unheard).iter().any(|u| u.ver == v)
    }

    // the same for a save under this very name, which the host may have told of by now
    pub fn saved_there(&self, path: &RelPath, v: Version) -> bool {
        let q = lock(&self.unheard);
        q.iter()
            .any(|u| u.path == *path && u.ver == v && u.over.is_some())
    }

    // the saves under a name that the host may have there yet: one it told of is put back by somebody else
    pub fn saves_there(&self, path: &RelPath) -> Vec<Version> {
        let q = lock(&self.unheard);
        let saves = q.iter().filter(|u| u.path == *path && u.over.is_some());
        let unspent = saves.filter(|u| u.spent != Spent::Yes);
        unspent.map(|u| u.ver).collect()
    }

    // whether what the host has at a name is what a save from here left there without an answer, for one that expects
    // what was there before. when somebody else has saved there since, they may have put this back
    pub fn left_here(&self, path: &RelPath, v: Version, expect: Expect) -> bool {
        let q = lock(&self.unheard);
        let saved = |v| {
            let counts = move |u: &&Unheard| u.path == *path && u.ver == v && u.spent != Spent::Yes;
            let here = q.iter().filter(counts);
            here.filter_map(|u| u.over)
        };
        let on_own = matches!(expect, Expect::Is(e) if saved(e).next().is_some());
        let mut line = vec![v];
        let mut at = 0;
        while let Some(&v) = line.get(at) {
            for over in saved(v) {
                match over {
                    _ if on_own || over == expect => return true,
                    Expect::Is(u) if !line.contains(&u) => line.push(u),
                    _ => {}
                }
            }
            at += 1;
        }
        false
    }

    fn note_unheard(&self, path: &RelPath, ver: Version, over: Option<Expect>) {
        let mut q = lock(&self.unheard);
        let path = path.clone();
        let spent = Spent::No;
        let at = Unheard {
            path,
            ver,
            over,
            spent,
        };
        if !q.contains(&at) {
            if q.len() >= UNHEARD_MAX {
                q.pop_front();
            }
            q.push_back(at);
        }
    }

    // whether something sent to a name from here and never answered can be what the host has there
    pub fn put_here(&self, path: &RelPath, v: Version) -> bool {
        let q = lock(&self.unheard);
        q.iter()
            .any(|u| u.path == *path && u.ver == v && u.spent != Spent::Yes)
    }

    // whether what the host has at a name was moved there from here, by a rename whose program heard that it failed
    fn moved_here(&self, path: &RelPath, now: &Meta) -> bool {
        let Some(v) = now.version() else {
            let all = lock(&self.carried);
            return all.contains(&(path.clone(), now.kind, now.link.clone()));
        };
        let q = lock(&self.unheard);
        let moved = |u: &Unheard| u.over.is_none() && u.spent != Spent::Yes;
        q.iter().any(|u| u.path == *path && u.ver == v && moved(u))
    }

    fn note_carried(&self, path: &RelPath, m: &Meta) {
        let mut q = lock(&self.carried);
        let at = (path.clone(), m.kind, m.link.clone());
        if m.kind != Kind::File && !q.contains(&at) {
            if q.len() >= UNHEARD_MAX {
                q.pop_front();
            }
            q.push_back(at);
        }
    }

    // as for a guest that has only just joined
    #[cfg(test)]
    pub fn forget(&self) {
        *lock(&self.deletes.refused) = Refused::default();
        lock(&self.unheard).clear();
        lock(&self.carried).clear();
        lock(&self.arrived).clear();
        lock(&self.strayed).clear();
        lock(&self.heard).clear();
        *lock(&self.open) = Doubts::default();
        lock(&self.left).clear();
    }

    #[cfg(test)]
    pub fn lost_there(&self, path: &RelPath, v: Version, over: Option<Expect>) {
        self.note_unheard(path, v, over);
    }

    pub fn aim(&self, path: &RelPath) -> Aim<'_> {
        lock(&self.aims).push(path.clone());
        Aim {
            writer: self,
            path: path.clone(),
        }
    }

    pub fn has_unheard(&self) -> bool {
        !lock(&self.unheard).is_empty()
    }

    // the host told what it has at a name, so of the saves lost there only one meant to replace just that can still
    // land. `waits`: something sent from here before is still on its way there
    pub fn told_of(&self, path: &RelPath, has: Option<Version>, waits: bool) {
        let waits = waits || lock(&self.aims).contains(path);
        let has = has.map_or(Expect::Absent, Expect::Is);
        let mut q = lock(&self.unheard);
        let past = q
            .iter_mut()
            .filter(|u| u.path == *path && u.over != Some(has));
        for u in past {
            u.spent = match u.spent {
                Spent::No | Spent::Soon if waits => Spent::Soon,
                _ => Spent::Yes,
            };
        }
    }

    fn own_at(&self, path: &RelPath, current: Option<&Meta>, expect: Expect) -> Option<Version> {
        let v = current?.version()?;
        self.left_here(path, v, expect).then_some(v)
    }

    // what was found of a rename the host may not have got to yet is not the end of it
    pub fn settled_doubt(&self, d: &LostMove, past: bool) {
        lock(&self.open)
            .moves
            .retain(|m| m.no != d.no || !(m.past || past));
    }

    // whether the host has a directory at a name, with one of these in it. None when it cannot be asked
    pub fn has_dir(&self, at: &RelPath, inside: &[Name]) -> Option<bool> {
        match self.look_now(at) {
            Seen::Dir if inside.is_empty() => return Some(true),
            Seen::Dir => {}
            Seen::Unknown => return None,
            _ => return Some(false),
        }
        for p in inside.iter().filter_map(|n| at.join(n).ok()) {
            match self.look_now(&p) {
                Seen::Gone => {}
                Seen::Unknown => return None,
                _ => return Some(true),
            }
        }
        Some(false)
    }

    pub fn take_unsure(&self) -> Vec<(RelPath, Option<NodeId>)> {
        std::mem::take(&mut lock(&self.open).names)
    }

    pub fn take_heard(&self, node: NodeId) -> Option<(Instant, RelPath)> {
        lock(&self.heard).remove(&node)
    }

    pub fn lose(&self) {
        self.lost.fetch_add(1, SeqCst);
    }

    pub fn lost(&self) -> u64 {
        self.lost.load(SeqCst)
    }

    pub fn hold_queue(&self) -> Queued<'_> {
        self.parked.add();
        Queued(self)
    }

    // a viewer: a change that would be answered before the host saw it is refused here instead
    pub fn with_read_only(mut self, on: bool) -> Self {
        self.read_only = on;
        self
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    // where the activity feed hears of this guest's own writes; without it they are not reported
    pub fn with_feed(mut self, feed: FeedFn) -> Self {
        self.feed = feed;
        self
    }

    // what the settler thread reads; a parked close is settled when the host's answer to its commit arrives
    pub fn jobs(&self) -> Receiver<Job> {
        self.jobs_rx.clone()
    }

    pub fn stop_settler(&self) {
        let _ = self.jobs.send(Job::Stop);
    }

    // waits until no close or delete is left to the settler; false when the deadline came first
    pub fn drain(&self, deadline: Instant) -> bool {
        let mut n = lock(&self.parked.n);
        while *n > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            n = match self.parked.cv.wait_timeout(n, deadline - now) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
        true
    }

    // waits while a creation was answered for and its entry does not show what came of it
    pub fn await_settled(&self, made: impl Fn() -> Option<Ticket>) -> Result<(), i32> {
        let end = Instant::now() + lock(&self.limits).answer;
        loop {
            // `made` takes the tree, which others hold as they add to the count
            let ended = self.parked.ended.load(SeqCst);
            if !made().is_some_and(|t| !self.pipe.is_pending(t)) {
                return Ok(());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || self.pipe.is_closed() {
                return Err(libc::EIO);
            }
            let n = lock(&self.parked.n);
            if self.parked.ended.load(SeqCst) == ended {
                drop(self.parked.cv.wait_timeout(n, left.min(DELETE_POLL)));
            }
        }
    }

    fn parked_done(&self) {
        self.parked.done();
    }

    // no other handle can change the staging file, so it is hashed and sent in place, not copied
    fn snap_staged(&self, st: &Staged, size: u64, sync: bool) -> Result<(TmpBlob, Version), i32> {
        // with no link a large new file is copied and queued, not held at its close for a host that is away
        let waits = st.base.is_some() || sync || (size >= BORROW_MIN && self.linked());
        if size > INLINE_MAX as u64 && st.handles <= 1 && waits && self.cache.room_for(size) {
            let v = Version {
                hash: hash_fd(st.fd.as_fd(), size)?,
                size,
            };
            return Ok((self.cache.borrow(st.fd.clone(), v), v));
        }
        self.snap(st.fd.as_fd(), size)
    }

    // small content is read once and hashed in memory instead of being copied and read back
    fn snap(&self, fd: BorrowedFd<'_>, size: u64) -> Result<(TmpBlob, Version), i32> {
        if size <= INLINE_MAX as u64 {
            let mut b = vec![0u8; size as usize];
            if pread_full(fd, &mut b, 0).map_err(|e| io_errno(&e))? == b.len() {
                return self.cache.tmp_from_bytes(&b);
            }
        }
        self.cache.snapshot(fd)
    }

    fn entry(&self, id: u32) -> Option<Arc<Mutex<Staged>>> {
        lock(&self.table).map.get(&id).map(|(e, ..)| e.clone())
    }

    pub fn linked(&self) -> bool {
        self.remote.get(Instant::now()).is_ok()
    }

    pub fn bind(&self, id: u32, node: NodeId) {
        let at = lock(&self.table).map.get(&id).map(|(_, at, _)| at.clone());
        if let Some(at) = at {
            lock(&at).node = Some(node);
        }
    }

    // every staging copy a node is known for, but for those someone is busy with
    pub fn copies(&self) -> Vec<(NodeId, u32)> {
        let entries: Vec<_> = {
            let t = lock(&self.table);
            t.map.values().map(|(e, ..)| e.clone()).collect()
        };
        let of =
            |e: &Arc<Mutex<Staged>>| e.try_lock().ok().and_then(|st| Some((st.node()?, st.id)));
        entries.iter().filter_map(of).collect()
    }

    // a copy with nothing on its way is committed where its node is now, as when the host moved the file
    pub fn place(&self, id: u32, path: RelPath) {
        if let Some(e) = self.entry(id) {
            let st = lock(&e);
            if st.pending.is_none() {
                st.go(path);
            }
        }
    }

    // staging copies of nodes `inside` a directory that was moved stand for the same place below `to`
    pub fn moved(&self, from: &RelPath, to: &RelPath, inside: &dyn Fn(NodeId) -> bool) {
        for u in lock(&self.unheard).iter_mut() {
            if let Some(now) = pipe::moved(&u.path, from, to) {
                u.path = now;
            }
        }
        for (path, ..) in lock(&self.carried).iter_mut() {
            if let Some(now) = pipe::moved(path, from, to) {
                *path = now;
            }
        }
        for m in &mut lock(&self.open).moves {
            if m.from != *from || m.to != *to {
                for p in [&mut m.from, &mut m.to] {
                    *p = pipe::moved(p, from, to).unwrap_or_else(|| p.clone());
                }
            }
        }
        let places: Vec<_> = {
            let t = lock(&self.table);
            t.map.values().map(|(_, at, _)| at.clone()).collect()
        };
        for at in places {
            let node = Some(lock(&at))
                .filter(|p| p.path.starts_with(from))
                .and_then(|p| p.node);
            if !node.is_some_and(inside) {
                continue;
            }
            let mut p = lock(&at);
            if let Some(now) = pipe::moved(&p.path, from, to) {
                p.path = now;
            }
        }
    }

    // with no link, a new file the host cannot have heard of takes another name on this side alone
    pub fn rename_unsent(&self, id: u32, to: &RelPath) -> bool {
        let Some(e) = self.entry(id) else {
            return false;
        };
        let mut st = lock(&e);
        if self.linked() || st.base.is_some() || st.refused || st.unlinked || st.sent {
            return false;
        }
        if let Some(p) = &mut st.pending {
            if p.merged || !p.maybe.is_empty() || !p.unanswered() {
                return false;
            }
            match self.pipe.retarget(p.ticket, to) {
                Some(t) => (p.ticket, p.path) = (t, to.clone()),
                None => return false,
            }
        }
        st.go(to.clone());
        true
    }

    // the same for a symlink, by the ticket of its creation
    pub fn rename_unsent_mk(&self, made: Ticket, to: &RelPath) -> Option<Ticket> {
        if self.linked() {
            return None;
        }
        self.pipe.retarget(made, to)
    }

    // a deleted new file the host cannot have heard of: nothing of it is sent any more
    pub fn forget_unsent(&self, id: u32) -> bool {
        let Some(e) = self.entry(id) else {
            return false;
        };
        let mut st = lock(&e);
        if st.base.is_some() || st.refused || st.sent {
            return false;
        }
        let gone = st.pending.as_ref().is_none_or(|p| {
            !p.merged && p.maybe.is_empty() && p.unanswered() && self.pipe.withdraw(p.ticket)
        });
        st.unlinked |= gone;
        gone
    }

    pub fn forget_unsent_mk(&self, made: Ticket) -> bool {
        self.pipe.withdraw(made)
    }

    // the version of the host's an edit is made on
    pub fn edited(&self, id: u32) -> Option<Version> {
        let e = self.entry(id)?;
        lock(&e).base
    }

    // the content the host may hold of a new file it has not answered for, the latest first. with somebody else's
    // merged into it, it is not this guest's alone to name
    pub fn unanswered_versions(&self, id: u32) -> Vec<Version> {
        let Some(e) = self.entry(id) else {
            return Vec::new();
        };
        let st = lock(&e);
        let p = st.pending.as_ref();
        let p = p.filter(|p| st.base.is_none() && !p.merged);
        p.map_or_else(Vec::new, |p| {
            std::iter::once(p.ver)
                .chain(p.maybe.iter().rev().copied())
                .collect()
        })
    }

    // whether a waiting save has somebody else's changes merged into it
    pub fn mixed(&self, id: u32) -> bool {
        let p = |e: Arc<Mutex<Staged>>| lock(&e).pending.as_ref().is_some_and(|p| p.merged);
        self.entry(id).is_some_and(p)
    }

    // while an earlier send of other content may have landed, a rename cannot name what it moves
    pub fn settle_doubt(&self, id: u32) -> Option<Result<Flushed, Refusal>> {
        let e = self.entry(id)?;
        let mut st = lock(&e);
        st.pending
            .as_ref()
            .filter(|p| !p.maybe.is_empty() || p.own.is_some())?;
        Some(self.settle(&mut st).map(|o| o.unwrap_or(Flushed::Clean)))
    }

    fn say(&self, kind: NoticeKind, path: &RelPath) {
        (self.notice)(Notice {
            kind,
            path: path.clone(),
        });
    }

    fn log(&self, e: Entry) {
        (self.feed)(e);
    }

    // the entry itself is busy for as long as the host takes to answer a commit
    pub fn staging_fd(&self, id: u32) -> Option<Arc<OwnedFd>> {
        lock(&self.table).map.get(&id).map(|(.., fd)| fd.clone())
    }

    // base is the host version the handle opened (None for a new file); the staging copy is a reflink of it
    // a copy opened for a writer who was not let in after all: nobody has written to it
    pub fn take_back(&self, id: u32) {
        let Some(e) = self.entry(id) else { return };
        let mut st = lock(&e);
        st.handles = st.handles.saturating_sub(1);
        if st.handles == 0 {
            st.closed = true;
            drop(st);
            lock(&self.table).map.remove(&id);
        }
    }

    pub fn open_for_write(&self, o: OpenW<'_>) -> Result<(u32, Arc<OwnedFd>), i32> {
        if let Some(id) = o.staging
            && let Some(e) = self.entry(id)
        {
            let mut st = lock(&e);
            if !st.refused && !st.closed {
                // a handle holds the entry again, so the close that parked it has nothing left to settle
                if st.orphan.take().is_some() {
                    self.parked_done();
                }
                if o.trunc {
                    crate::sys::fs::ftruncate(&*st.fd, 0).map_err(|e| e.raw_os_error())?;
                    st.synced = None;
                }
                if st.deferred {
                    st.deferred = false;
                } else {
                    st.handles += 1;
                }
                return Ok((id, st.fd.clone()));
            }
        }
        let mut base_ref = None;
        let mut cloned = None;
        if let Some(v) = o.base {
            if o.trunc {
                base_ref = self.cache.get(&v.hash);
            } else if v.size > 0 {
                let b = self
                    .cache
                    .fetch_whole(&v.hash, o.path, v.size, fetch_deadline(v.size))?;
                cloned = Some(self.cache.staging_from(b.fd())?);
                base_ref = Some(b);
            }
        }
        let fd = Arc::new(match cloned {
            Some(fd) => fd,
            None => self.cache.staging()?,
        });
        let mut synced = None;
        if let Some(v) = o.base.filter(|_| o.over.is_none())
            && (!o.trunc || v.size == 0)
        {
            synced = Some(mark(sys::stat_key(fd.as_fd()).map_err(|e| io_errno(&e))?));
        }
        let mut base = o.base;
        if let Some(over) = o.over {
            base = over.version();
            base_ref = base.and_then(|v| self.cache.get(&v.hash));
        }
        let at = Arc::new(Mutex::new(Place {
            path: o.path.clone(),
            node: None,
        }));
        let mut st = Staged {
            id: 0,
            at: at.clone(),
            fd: fd.clone(),
            base,
            base_ref,
            perm: o.perm,
            synced,
            pending: None,
            ahead: false,
            merge: None,
            handles: 1,
            refused: false,
            deferred: false,
            closed: false,
            unlinked: false,
            unpublished: None,
            orphan: None,
            sent: false,
            want_perm: None,
            want_mtime: None,
        };
        let mut t = lock(&self.table);
        let id = loop {
            t.next = t.next.wrapping_add(1);
            if t.next != 0 && !t.map.contains_key(&t.next) {
                break t.next;
            }
        };
        st.id = id;
        t.map.insert(id, (Arc::new(Mutex::new(st)), at, fd.clone()));
        Ok((id, fd))
    }

    // called on every close (flush) and fsync (sync = true)
    pub fn flush(&self, id: u32, sync: bool) -> Result<Flushed, Refusal> {
        let e = self.entry(id).ok_or(Refusal::err(libc::EBADF))?;
        let mut st = lock(&e);
        // shell redirections close a dup of a fresh or truncated file before writing; that empty state is left to release
        if !sync
            && !st.refused
            && st.synced.is_none()
            && st.pending.is_none()
            && sys::stat_key(st.fd.as_fd()).is_ok_and(|k| k.size == 0)
        {
            return Ok(Flushed::Clean);
        }
        self.flush_locked(&mut st, sync)
    }

    // content must reach the host before a following op on the path but need not be durable, so no fsync
    pub fn flush_ordered(&self, id: u32) -> Result<Flushed, Refusal> {
        let e = self.entry(id).ok_or(Refusal::err(libc::EBADF))?;
        let mut st = lock(&e);
        self.flush_locked(&mut st, false)
    }

    // on the last handle: commits anything still dirty, settles a pipelined create, drops the staging
    pub fn release(&self, id: u32) -> Option<Result<Flushed, Refusal>> {
        self.release_with(id, None)
    }

    // an edit of a file the host has still waits, so it can fail the close
    pub fn release_async(&self, id: u32, node: NodeId) -> Option<Result<Flushed, Refusal>> {
        self.release_with(id, Some(node))
    }

    fn release_with(&self, id: u32, park: Option<NodeId>) -> Option<Result<Flushed, Refusal>> {
        let e = self.entry(id)?;
        let cell = {
            let mut st = lock(&e);
            st.handles = st.handles.saturating_sub(1);
            if st.handles > 0 {
                return None;
            }
            // with no link nothing is waited for: the last content goes into the queue and the close parks
            let away = st.base.is_none()
                && st.pending.as_ref().is_some_and(Pending::unanswered)
                && !self.linked();
            let mut latest = None;
            if away {
                let was = st.pending.as_ref().map(|p| p.ver);
                latest = match self.flush_locked(&mut st, false) {
                    Ok(Flushed::Sent(v)) if was != Some(v) => Some(Ok(Flushed::Sent(v))),
                    _ => None,
                };
            }
            if let Some(node) = park.or(st.node().filter(|_| away))
                && self.park(&mut st, node, false)
            {
                return latest;
            }
            let of = |p: &Pending| (p.cell.clone(), p.ticket, p.ver.size);
            st.pending.as_ref().map(of)
        };
        // a concurrent rename may still use the entry, so wait for the host without holding it
        if let Some((c, ticket, size)) = cell {
            self.ready(&c, ticket, size);
        }
        self.release_tail(id, &e, park)
    }

    // fresh: the commit was pushed just now, so the copy cannot have changed since
    fn park(&self, st: &mut Staged, node: NodeId, fresh: bool) -> bool {
        if st.base.is_some() || st.refused || st.unlinked {
            return false;
        }
        let Some(p) = &st.pending else { return false };
        if !(fresh || self.unchanged(st, p)) || !p.cell.park() {
            return false;
        }
        st.orphan = Some(node);
        self.parked.add();
        true
    }

    // the staging copy still holds the content the pending commit carries
    fn unchanged(&self, st: &Staged, p: &Pending) -> bool {
        let Ok(stat) = sys::stat_key(st.fd.as_fd()) else {
            return false;
        };
        Self::holds(st, &p.stat, &stat, p.own.unwrap_or(p.ver))
    }

    // whether the copy is still what it was as that was noted
    fn holds(st: &Staged, was: &Mark, now: &StatKey, v: Version) -> bool {
        trusted(Some(was), now)
            || (now.size == v.size && hash_fd(st.fd.as_fd(), now.size).is_ok_and(|h| h == v.hash))
    }

    pub fn parked_node(&self, id: u32) -> Option<NodeId> {
        let e = self.entry(id)?;
        lock(&e).orphan
    }

    // parked closes, creations and attribute changes queued, and deletes the host has not answered
    pub fn unanswered(&self) -> usize {
        *lock(&self.parked.n)
    }

    // whether the host lacks what this staging copy holds; a parked close is among the unanswered instead
    pub fn is_dirty(&self, id: u32) -> bool {
        let Some(e) = self.entry(id) else {
            return false;
        };
        // whoever holds the entry is writing or sending it
        let Ok(st) = e.try_lock() else { return true };
        if st.unlinked || st.orphan.is_some() {
            return false;
        }
        if st.refused || st.pending.is_some() {
            return true;
        }
        let (Some(base), Ok(stat)) = (st.base, sys::stat_key(st.fd.as_fd())) else {
            return true;
        };
        !(trusted(st.synced.as_ref(), &stat)
            || (stat.size == base.size
                && hash_fd(st.fd.as_fd(), stat.size).is_ok_and(|h| h == base.hash)))
    }

    // runs off the fuse workers; None when the entry was reopened meanwhile or there is nothing to report
    pub fn settle_parked(&self, id: u32) -> Option<Result<Flushed, Refusal>> {
        let e = self.entry(id)?;
        let node = {
            let mut st = lock(&e);
            // the answer was to content since replaced, or there is none: the close stays parked
            if !self.pipe.is_closed() && st.pending.as_ref().is_some_and(Pending::unanswered) {
                return None;
            }
            st.orphan.take()?
        };
        // shutdown fails the commits still queued; nothing further can reach the host
        let out = if self.pipe.is_closed() {
            None
        } else {
            // a commit that has to be sent again parks the close once more, never holding the settler
            self.release_tail(id, &e, Some(node))
        };
        self.parked_done();
        out
    }

    // what a last close does once the host's answer is in hand
    fn release_tail(
        &self,
        id: u32,
        e: &Arc<Mutex<Staged>>,
        park: Option<NodeId>,
    ) -> Option<Result<Flushed, Refusal>> {
        let mut st = lock(e);
        let mut settled = false;
        let out = if st.refused || st.handles > 0 {
            None
        } else {
            let mut r = self.flush_locked(&mut st, false);
            while let Ok(Flushed::Sent(v)) = r {
                if let Some(node) = park
                    && self.park(&mut st, node, true)
                {
                    return Some(Ok(Flushed::Sent(v)));
                }
                r = self.settle(&mut st).map(|o| o.unwrap_or(Flushed::Clean));
            }
            // only the host ends a commit: unanswered, the entry stays and the settler hears of it later
            if let Some(node) = park.or(st.node())
                && let Some(cell) = st
                    .pending
                    .as_ref()
                    .filter(|p| p.unanswered())
                    .map(|p| p.cell.clone())
            {
                st.orphan = Some(node);
                self.parked.add();
                // answered in between: nobody else will wake the settler
                if !cell.park() && cell.has_answer() {
                    let _ = self.jobs.send(Job::Settle(id));
                }
                return None;
            }
            // the host answered with a failure: nobody is left to retry, so the guest copy follows the host
            let r = match r {
                Err(e) if !e.refused && (st.ahead || st.base.is_none()) => self.give_up(&mut st, e),
                r => r,
            };
            settled = r.is_ok();
            (r != Ok(Flushed::Clean)).then_some(r)
        };
        let keep = st.handles > 0;
        st.closed = !keep;
        // the staging copy goes with the entry, so what the host did not take is gone
        if !keep && let Some(Err(e)) = &out {
            self.lose();
            if !e.refused {
                self.say(NoticeKind::Refused, &st.path());
            }
        }
        let unpublished = if keep { None } else { st.unpublished.take() };
        // the last flush proved the staging file holds exactly the committed version
        if let Some(v) = unpublished.filter(|v| settled && st.base == Some(*v)) {
            let _ = self.cache.adopt(st.fd.as_fd(), v, Some(&st.path()));
        }
        drop(st);
        if !keep {
            lock(&self.table).map.remove(&id);
        }
        out
    }

    // the handle count taken by open_for_write now stands for a truncate that no handle holds yet
    pub fn defer(&self, id: u32) {
        if let Some(e) = self.entry(id) {
            lock(&e).deferred = true;
        }
    }

    pub fn end_deferred(&self, id: u32) -> Option<Result<Flushed, Refusal>> {
        let e = self.entry(id)?;
        {
            let mut st = lock(&e);
            if !st.deferred {
                return None;
            }
            st.deferred = false;
        }
        self.release(id)
    }

    // the name is gone but handles stay open: they keep reading and writing the copy, which is then dropped
    pub fn unlinked(&self, id: u32) {
        if let Some(e) = self.entry(id) {
            lock(&e).unlinked = true;
        }
    }

    // false when it is busy, and was not told
    pub fn try_unlinked(&self, id: u32) -> bool {
        let Some(e) = self.entry(id) else { return true };
        let free = e.try_lock();
        free.map(|mut st| st.unlinked = true).is_ok()
    }

    // the file was removed or replaced: a truncate nobody adopted is dropped unsent
    pub fn cancel_deferred(&self, id: u32) {
        let Some(e) = self.entry(id) else { return };
        let mut st = lock(&e);
        if !st.deferred {
            return;
        }
        st.deferred = false;
        st.handles = st.handles.saturating_sub(1);
        if st.handles == 0 {
            st.closed = true;
            drop(st);
            lock(&self.table).map.remove(&id);
        }
    }

    // a save on its way to the host has the copy, and its size is asked for all the same
    pub fn staged_stat(&self, id: u32) -> Option<StatKey> {
        sys::stat_key(self.staging_fd(id)?.as_fd()).ok()
    }

    pub fn path_of(&self, id: u32) -> Option<RelPath> {
        let at = lock(&self.table)
            .map
            .get(&id)
            .map(|(_, at, _)| at.clone())?;
        let path = lock(&at).path.clone();
        Some(path)
    }

    fn landing(&self, at: SentFor, set: Option<AttrSet>) -> Told {
        let (jobs, heard) = (self.jobs.clone(), self.heard.clone());
        let arrived = self.arrived.clone();
        Box::new(move |r, heard_at| {
            // no answer can come any more: it stays among the unanswered
            if matches!(r, Err(RpcError::Closed | RpcError::Timeout)) {
                return;
            }
            if set.is_none() {
                note_heard(&heard, at.node, (heard_at, at.path.clone()));
                note_arrived(&arrived, at.path.clone(), None);
            }
            let _ = jobs.send(Job::Landed {
                at: at.clone(),
                set,
                what: Landing::of(r),
            });
        })
    }

    // outlasts a down link: giving up would roll back an entry the application was told exists
    fn queue_async(
        &self,
        op: Op,
        path: &RelPath,
        (node, born): (NodeId, u64),
        set: Option<AttrSet>,
        after: Option<Ticket>,
        symlink: Option<LinkTarget>,
    ) -> Result<Ticket, i32> {
        let path = path.clone();
        let told = self.landing(SentFor { node, born, path }, set);
        let end = Instant::now() + ASYNC_WAIT;
        self.parked.add();
        self.pipe
            .push_told(op, Payload::None, end, told, after, symlink)
            .inspect_err(|_| self.parked_done())
    }

    // `at` is the node and its generation, which the settler checks before acting on the answer
    pub fn mk_async(&self, path: &RelPath, what: Mk, at: (NodeId, u64)) -> Result<Ticket, i32> {
        let op = Op::Mk {
            path: path.clone(),
            what,
        };
        self.queue_async(op, path, at, None, None, None)
    }

    // `after` is the ticket of the creation it is queued behind, and `symlink` where the entry points if it is one
    pub fn attr_async(
        &self,
        path: &RelPath,
        set: AttrSet,
        at: (NodeId, u64),
        after: Option<Ticket>,
        symlink: Option<&LinkTarget>,
    ) -> Result<Ticket, i32> {
        let op = Op::SetAttr {
            path: path.clone(),
            expect: set.expect,
            perm: set.perm,
            mtime_ns: set.mtime_ns,
        };
        self.queue_async(op, path, at, Some(set), after, symlink.cloned())
    }

    // names a rename left something of this guest's at on the host, for the caller to take off again
    pub fn take_left(&self) -> Vec<(RelPath, Version)> {
        std::mem::take(&mut lock(&self.left))
    }

    fn leave(&self, path: &RelPath, v: Version) {
        lock(&self.left).push((path.clone(), v));
    }

    // the settler has dealt with the answer to a queue_async op
    pub fn landed_done(&self) {
        self.parked_done();
    }

    // waits for the unanswered deletes in the way, the oldest of which `ahead` dates. on a link a caller
    // waits its own time; with none the time runs from that delete, so a long rm -r fails at once, not file by file
    fn outlast(
        &self,
        ahead: impl Fn(&[Gone]) -> Option<Instant>,
    ) -> Result<MutexGuard<'_, (u64, Vec<Gone>)>, i32> {
        let (began, limit) = (Instant::now(), lock(&self.limits).deletes);
        let mut g = lock(&self.deletes.pending);
        while let Some(oldest) = ahead(&g.1) {
            let from = if self.linked() { began } else { oldest };
            let left = (from + limit).saturating_duration_since(Instant::now());
            if left.is_zero() || self.remote.is_closed() {
                return Err(libc::EIO);
            }
            g = match self.deletes.cv.wait_timeout(g, left.min(DELETE_POLL)) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
        Ok(g)
    }

    pub fn reserve_delete(&self, path: &RelPath) -> Result<DeleteSlot<'_>, i32> {
        let full = |g: &[Gone]| oldest(g.iter()).filter(|_| g.len() >= DELETES_MAX);
        Ok(self.new_delete(self.outlast(full)?, path))
    }

    pub fn extra_delete(&self, path: &RelPath) -> DeleteSlot<'_> {
        self.new_delete(lock(&self.deletes.pending), path)
    }

    fn new_delete(
        &self,
        mut g: MutexGuard<'_, (u64, Vec<Gone>)>,
        path: &RelPath,
    ) -> DeleteSlot<'_> {
        g.0 += 1;
        let key = g.0;
        g.1.push((key, path.clone(), Instant::now()));
        self.parked.add();
        DeleteSlot { writer: self, key }
    }

    // what a delete waits for is somewhere else by now
    pub fn delete_moved(&self, key: u64, path: &RelPath) {
        let mut g = lock(&self.deletes.pending);
        if let Some(d) = g.1.iter_mut().find(|(k, ..)| *k == key) {
            d.1 = path.clone();
        }
    }

    pub fn delete_path(&self, key: u64) -> Option<RelPath> {
        let g = lock(&self.deletes.pending);
        let of = g.1.iter().find(|(k, ..)| *k == key);
        of.map(|(_, p, _)| p.clone())
    }

    pub fn delete_done(&self, key: u64) {
        let mut g = lock(&self.deletes.pending);
        let Some(i) = g.1.iter().position(|(k, ..)| *k == key) else {
            return;
        };
        g.1.swap_remove(i);
        drop(g);
        self.deletes.cv.notify_all();
        self.parked_done();
    }

    pub fn deleting(&self) -> bool {
        !lock(&self.deletes.pending).1.is_empty()
    }

    pub fn delete_pending(&self, path: &RelPath) -> bool {
        lock(&self.deletes.pending)
            .1
            .iter()
            .any(|(_, p, _)| p == path)
    }

    pub fn delete_pending_below(&self, dir: &RelPath) -> bool {
        let g = lock(&self.deletes.pending);
        g.1.iter().any(|(_, p, _)| p != dir && p.starts_with(dir))
    }

    pub fn await_deletes(&self, path: &RelPath) -> Result<(), i32> {
        let below = |g: &[Gone]| oldest(g.iter().filter(|(_, p, _)| p.starts_with(path)));
        self.outlast(below).map(|_| ())
    }

    // queued in order behind whatever was sent for the path; the settler hears the answer
    pub fn remove_async(&self, unlink: Unlink) -> Result<(), i32> {
        let op = Op::Remove {
            path: unlink.path.clone(),
            expect: unlink.expect,
        };
        let jobs = self.jobs.clone();
        let done = Box::new(move |r| {
            if matches!(r, Err(RpcError::Closed | RpcError::Timeout)) {
                return;
            }
            let _ = jobs.send(Job::Removed {
                unlink,
                what: Removal::of(r),
            });
        });
        self.pipe
            .push_with(op, Payload::None, Instant::now() + ASYNC_WAIT, done)
            .map(|_| ())
    }

    // the host took a delete: it reaches the feed as one that was waited for does
    pub fn removed(&self, path: &RelPath, expect: Expect) {
        self.log(peek::remove_row(path, expect, now_ms()));
    }

    // the host has a file of this guest there again, so who deletes it next is somebody else
    fn made(&self, path: &RelPath, v: Option<Version>) {
        let mut q = lock(&self.unheard);
        q.retain(|u| u.path != *path || Some(u.ver) != v);
        let soon = |u: &&mut Unheard| u.path == *path && u.spent == Spent::Soon;
        q.iter_mut().filter(soon).for_each(|u| u.spent = Spent::Yes);
        drop(q);
        lock(&self.carried).retain(|(p, ..)| p != path);
        note_arrived(&self.arrived, path.clone(), v);
    }

    // what reached the host from here just now by the name of a directory it renamed, or by one in it, and is not `told`
    // of under the new name. it can be renamed again
    pub fn arrived_in(&self, from: &RelPath, to: &RelPath, told: &[Change]) -> Vec<RelPath> {
        let mut q = lock(&self.arrived);
        let late = q.iter().filter(|p| p.at.elapsed() < LATELY);
        let there: Vec<_> = late
            .filter_map(|p| Some((p.clone(), pipe::moved(&p.path, from, to)?)))
            .collect();
        if there.is_empty() {
            return Vec::new();
        }
        let told: FxHashMap<_, _> = told
            .iter()
            .filter_map(|c| match c {
                Change::Upsert { path, meta, .. } => Some((path, meta)),
                _ => None,
            })
            .collect();
        let is_told = |p: &Arrived, now: &RelPath| {
            let m = told.get(now);
            m.is_some_and(|m| m.version() == p.ver && (p.ver.is_some() || m.kind != Kind::File))
        };
        let mut lost = Vec::new();
        for (p, now) in there {
            if !is_told(&p, &now) {
                lost.push(p.path.clone());
            }
            q.push_back(Arrived { path: now, ..p });
        }
        lost
    }

    pub fn has_strayed(&self) -> bool {
        !lock(&self.strayed).is_empty()
    }

    pub fn stray(&self, more: Strayed) {
        lock(&self.strayed).extend(more);
    }

    // a directory comes before what is in it
    pub fn next_strayed(&self) -> Option<(RelPath, (RelPath, Option<Meta>))> {
        lock(&self.strayed).pop_first()
    }

    // the host kept what a delete named. called before the entry shows again, so that no rename finds it unmarked
    pub fn mark_kept(&self, path: &RelPath) {
        let mut r = lock(&self.deletes.refused);
        let now = Instant::now();
        remember(&mut r.names, path.clone(), now);
        if let Some(dir) = path.parent() {
            remember(&mut r.dirs, dir, now);
        }
    }

    // and the user is told as for any refused change
    pub fn tell_kept(&self, path: &RelPath, current: Option<Meta>, inline: Option<Bytes>) {
        self.lose();
        self.refuse_path(path, current, inline);
    }

    // true once after a delete of path was refused; reading or deleting it again also clears it
    pub fn take_refused_name(&self, path: &RelPath) -> bool {
        take(&mut lock(&self.deletes.refused).names, path, Instant::now())
    }

    pub fn take_refused_dir(&self, dir: &RelPath) -> bool {
        take(&mut lock(&self.deletes.refused).dirs, dir, Instant::now())
    }

    pub fn look_now(&self, path: &RelPath) -> Seen {
        let now = Instant::now();
        self.look(path, now, now + LOOK_WAIT)
    }

    fn look(&self, path: &RelPath, link_by: Instant, deadline: Instant) -> Seen {
        let Ok((_, remote)) = self.remote.get(link_by) else {
            return Seen::Unknown;
        };
        let op = Op::Fetch {
            path: path.clone(),
            want: None,
            have: None,
            range: Some((0, 0)),
        };
        match remote.call(op, deadline) {
            Ok(Reply::Blob { meta, .. }) => Seen::File(meta),
            Err(RpcError::Wire(WireErr::NotFound)) => Seen::Gone,
            Err(RpcError::Wire(WireErr::Ignored)) => Seen::Ignored,
            Err(RpcError::Wire(WireErr::IsDir)) => Seen::Dir,
            Err(RpcError::Wire(WireErr::Invalid)) => Seen::Link,
            _ => Seen::Unknown,
        }
    }

    pub fn closed(&self) -> bool {
        self.pipe.is_closed()
    }

    pub fn drop_under(&self, dir: &RelPath) -> Vec<Ticket> {
        self.pipe.drop_under(dir)
    }

    // a file the host has, or whose content moved on since its commit was queued, is left to the caller
    pub fn attr_new(&self, id: u32, at: (NodeId, u64), mut set: AttrSet) -> Attr {
        let AttrSet { perm, mtime_ns, .. } = set;
        let Some(e) = self.entry(id) else {
            return Attr::Sync;
        };
        let mut st = lock(&e);
        if st.base.is_some() || st.refused || st.unlinked || st.closed {
            return Attr::Sync;
        }
        let queued = match &st.pending {
            Some(p) if st.orphan.is_some() || self.unchanged(&st, p) => Some((p.ver, p.ticket)),
            Some(_) => return Attr::Sync,
            None => None,
        };
        if let Some(p) = perm {
            st.perm = p;
            st.want_perm = Some(p);
        }
        if mtime_ns.is_some() {
            st.want_mtime = mtime_ns;
        }
        let Some((ver, ticket)) = queued else {
            return Attr::Folded;
        };
        if self.pipe.amend(&st.path(), ver, perm, mtime_ns) {
            return Attr::Folded;
        }
        set.expect = Expect::Is(ver);
        match self.attr_async(&st.path(), set, at, Some(ticket), None) {
            Ok(_) => Attr::Queued,
            Err(_) => Attr::Sync,
        }
    }

    // the staging copies of rolled-back files: an open handle keeps its entry so its next flush fails, the rest go now
    pub fn abandon(&self, ids: &[u32]) {
        for &id in ids {
            let Some(e) = self.entry(id) else { continue };
            let mut st = lock(&e);
            st.refused = true;
            st.pending = None;
            st.base_ref = None;
            if st.orphan.take().is_some() {
                self.parked_done();
            }
            if st.handles == 0 {
                st.closed = true;
                drop(st);
                lock(&self.table).map.remove(&id);
            }
        }
    }

    fn flush_locked(&self, st: &mut Staged, sync: bool) -> Result<Flushed, Refusal> {
        if st.refused {
            return Err(Refusal::err(REFUSED));
        }
        if st.unlinked {
            st.pending = None;
            return Ok(Flushed::Clean);
        }
        // a new file waiting for the link takes what was written now without waiting for the host
        if !sync
            && st.pending.as_ref().is_some_and(Pending::unanswered)
            && !self.linked()
            && let Some(sent) = self.supersede(st)?
        {
            return Ok(sent);
        }
        let mut settled = self.settle(st)?;
        // settling may have had to send it again, which an fsync sees through
        while sync && st.pending.is_some() {
            settled = self.settle(st)?;
        }
        if let Some(p) = &st.pending {
            return Ok(Flushed::Sent(p.ver));
        }
        let stat = sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)))?;
        if trusted(st.synced.as_ref(), &stat) {
            return Ok(settled.unwrap_or(Flushed::Clean));
        }
        let (tmp, ver) = self
            .snap_staged(st, stat.size, sync)
            .map_err(Refusal::err)?;
        if st.base == Some(ver) {
            st.synced = Some(mark(stat));
            return Ok(settled.unwrap_or(Flushed::Clean));
        }
        if st.base.is_none() && !sync && !tmp.is_borrowed() {
            self.send_async(st, tmp, ver, mark(stat), Expect::Absent)?;
            return Ok(Flushed::Sent(ver));
        }
        let borrowed = tmp.is_borrowed();
        match self.commit(st, (tmp, ver, mark(stat)), sync, false, None, None) {
            // the staging file changed while it was sent: commit a stable copy instead
            Err(e) if borrowed && !e.refused && e.errno == libc::EINVAL => {
                let stat = sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)))?;
                let (tmp, ver) = self.cache.snapshot(st.fd.as_fd()).map_err(Refusal::err)?;
                self.commit(st, (tmp, ver, mark(stat)), sync, false, None, None)
            }
            r => r,
        }
    }

    fn async_commit(
        &self,
        st: &Staged,
        path: &RelPath,
        tmp: &TmpBlob,
        ver: Version,
        stat: &StatKey,
        base: Expect,
    ) -> Result<(Op, Payload), Refusal> {
        let (body, payload) = body_for(tmp.fd(), ver.size, None).map_err(Refusal::err)?;
        let op = Op::Commit {
            path: path.clone(),
            base,
            new: ver,
            // over content the host has, only a mode that was asked for since
            perm: if base == Expect::Absent {
                Some(st.perm)
            } else {
                st.want_perm
            },
            body,
            sync: false,
            mtime_ns: stamped(st, stat),
        };
        Ok((op, payload))
    }

    // what was written since takes the queued commit's place, so that only the latest content is sent;
    // None when that commit is on the wire and has to be waited for
    fn supersede(&self, st: &mut Staged) -> Result<Option<Flushed>, Refusal> {
        let stat = sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)))?;
        let Some(p) = &st.pending else {
            return Ok(None);
        };
        let (ticket, base, old) = (p.ticket, p.base, p.ver);
        let (mut tmp, mut ver) = self.snap(st.fd.as_fd(), stat.size).map_err(Refusal::err)?;
        if ver == p.own.unwrap_or(old) {
            return Ok(Some(Flushed::Sent(old)));
        }
        let mut own = None;
        if p.own.is_some() {
            let Some(both) = self.merge_again(p, (tmp, ver)) else {
                return Ok(None);
            };
            own = Some(ver);
            (tmp, ver) = both;
        }
        if !self.pipe.regained(ticket) {
            return Ok(None);
        }
        let path = st.path();
        let (op, payload) = self.async_commit(st, &path, &tmp, ver, &stat, base)?;
        let Some(sent) = self.pipe.replace(ticket, op, payload) else {
            return Ok(None);
        };
        if let Some(p) = st.pending.as_mut() {
            let replaced = std::mem::replace(&mut p.tmp, tmp);
            if sent {
                p.maybe.push(old);
                // the base of a merge, should the host turn out to hold it
                let _ = self.cache.publish(replaced, Some(&path));
            }
            p.path = path;
            p.ver = ver;
            p.stat = mark(stat);
            p.own = own;
        }
        Ok(Some(Flushed::Sent(ver)))
    }

    // what was written to a copy since a merge of it was queued goes into that merge
    fn merge_again(
        &self,
        p: &Pending,
        (tmp, ver): (TmpBlob, Version),
    ) -> Option<(TmpBlob, Version)> {
        let own = p.own?;
        let base = self.cache.get(&own.hash)?.read_all(MERGE_MAX).ok()?;
        let ours = read_len(tmp.fd(), ver.size, MERGE_MAX).ok()?;
        let theirs = read_len(p.tmp.fd(), p.ver.size, MERGE_MAX).ok()?;
        self.keep_content(&tmp, ver).ok()?;
        match resolve(Some(&base), Some(&ours), Some(&theirs)) {
            Resolve::Merged(m) => self.cache.tmp_from_bytes(&m).ok(),
            Resolve::Refuse => None,
        }
    }

    // a new file's first commit does not wait; the ordered stream lets a following rename rely on it
    fn send_async(
        &self,
        st: &mut Staged,
        tmp: TmpBlob,
        ver: Version,
        stat: Mark,
        base: Expect,
    ) -> Result<(), Refusal> {
        let path = self.moves.place(|| st.path());
        let deadline = self.commit_deadline(ver.size);
        let (op, payload) = self.async_commit(st, &path, &tmp, ver, &stat.0, base)?;
        let cell = Arc::new(Cell::default());
        let (c, jobs, id) = (cell.clone(), self.jobs.clone(), st.id);
        let (heard, node, by) = (self.heard.clone(), st.node(), path.clone());
        let wake = move |r, at| {
            if let Some(n) = node {
                note_heard(&heard, n, (at, by));
            }
            if c.put(r) {
                let _ = jobs.send(Job::Settle(id));
            }
        };
        let ticket = self
            .pipe
            .push_told(op, payload, deadline, Box::new(wake), None, None)
            .map_err(Refusal::err)?;
        // the close this commit goes on for is still the settler's to finish
        if st.orphan.is_some() && !cell.park() {
            let _ = self.jobs.send(Job::Settle(id));
        }
        st.pending = Some(Pending {
            ticket,
            path,
            tmp,
            ver,
            stat,
            cell,
            base,
            maybe: Vec::new(),
            merged: false,
            conflicts: 0,
            own: None,
            was: base,
        });
        st.ahead = true;
        Ok(())
    }

    // waits for a queued commit's answer for as long as any op of its size gets, not counting the time
    // the queue is held up for
    fn ready(&self, cell: &Cell, ticket: Ticket, size: u64) {
        let asked = Instant::now();
        let limit = self.commit_deadline(size).saturating_duration_since(asked);
        while !cell.fired() {
            let (end, now) = (self.pipe.due(ticket, asked, limit), Instant::now());
            if now >= end {
                return;
            }
            cell.ready(end.min(now + DELETE_POLL));
        }
    }

    // waits for the queued commit's answer; with none in time it stays queued and the caller gets the error
    fn settle(&self, st: &mut Staged) -> Result<Option<Flushed>, Refusal> {
        let was = st.pending.as_ref().map(|p| p.was);
        let out = self.settle_as(st);
        // the next save goes over what this one was made from
        if let Some(was) = was
            && matches!(&out, Err(e) if !e.refused)
            && st.base.is_none()
            && st.pending.is_none()
        {
            self.go_back(st, was);
        }
        out
    }

    fn settle_as(&self, st: &mut Staged) -> Result<Option<Flushed>, Refusal> {
        let Some(p) = st.pending.take() else {
            return Ok(None);
        };
        self.ready(&p.cell, p.ticket, p.ver.size);
        let r = p
            .cell
            .wait(Instant::now())
            .unwrap_or(Err(RpcError::Timeout));
        let elsewhere = matches!(
            r,
            Ok(Reply::Conflict { .. }) | Err(RpcError::Wire(WireErr::NotFound))
        );
        if elsewhere && self.moves.place(|| st.path()) != p.path {
            self.send_async(st, p.tmp, p.ver, p.stat, p.base)?;
            if let Some(q) = &mut st.pending {
                (q.maybe, q.merged, q.conflicts) = (p.maybe, p.merged, p.conflicts);
                (q.own, q.was) = (p.own, p.was);
            }
            return Ok(Some(Flushed::Sent(p.ver)));
        }
        // one sent before it can be what the host has
        if matches!(r, Err(RpcError::Wire(_))) {
            for v in &p.maybe {
                self.note_unheard(&p.path, *v, Some(p.was));
            }
        }
        match r {
            Ok(Reply::Conflict { current, inline }) => {
                self.requeue(st, p, current, inline).map(Some)
            }
            Ok(reply @ Reply::Done { .. }) => self.commit_queued(st, p, Some(reply)).map(Some),
            Ok(_) => Err(Refusal::err(libc::EIO)),
            // nothing landed, so it is sent again with the backoff every other busy commit gets
            Err(RpcError::Wire(WireErr::Busy)) => self.commit_queued(st, p, None).map(Some),
            Err(RpcError::Wire(w)) => Err(Refusal::err(wire_errno(w))),
            // no answer: the pipe keeps the commit and sends it when the link is back
            Err(e) => {
                st.pending = Some(p);
                Err(Refusal::err(rpc_errno(&e)))
            }
        }
    }

    fn commit_queued(
        &self,
        st: &mut Staged,
        p: Pending,
        first: Option<Reply>,
    ) -> Result<Flushed, Refusal> {
        self.go_back(st, p.base);
        let sent = (p.tmp, p.ver, p.stat);
        let out = self.commit(st, sent, false, p.merged, first, p.own);
        if out.is_err() && p.own.is_some() {
            (st.base, st.base_ref) = (None, None);
            self.go_back(st, p.was);
        }
        out
    }

    // what the copy was written over, for its next save
    fn go_back(&self, st: &mut Staged, was: Expect) {
        if let Expect::Is(v) = was {
            (st.base, st.base_ref) = (Some(v), self.cache.get(&v.hash));
        }
    }

    // the program may already think the file saved, so what is made of a conflict goes back into the
    // queue, where a lost link cannot take it
    fn requeue(
        &self,
        st: &mut Staged,
        mut p: Pending,
        current: Option<Meta>,
        inline: Option<Bytes>,
    ) -> Result<Flushed, Refusal> {
        // written to since: that goes in its place
        if !self.unchanged(st, &p) {
            let stat = sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)))?;
            let now = self.snap(st.fd.as_fd(), stat.size).map_err(Refusal::err)?;
            let ver = now.1;
            if p.own.is_none() {
                (p.tmp, p.ver, p.stat) = (now.0, ver, mark(stat));
            } else if let Some((tmp, both)) = self.merge_again(&p, now) {
                (p.tmp, p.ver, p.stat, p.own) = (tmp, both, mark(stat), Some(ver));
            }
        }
        let landed = current.as_ref().and_then(Meta::version);
        let ours = |v: &Version| p.maybe.contains(v) || self.left_here(&p.path, *v, p.base);
        if let Some(v) = landed.filter(|v| ours(v) && p.base != Expect::Is(*v) && *v != p.ver) {
            // an earlier send landed and its answer was lost: the latest goes on top of it
            self.send_async(st, p.tmp, p.ver, p.stat, Expect::Is(v))?;
            if let Some(q) = &mut st.pending {
                (q.merged, q.conflicts, q.own) = (p.merged, p.conflicts, p.own);
                if p.own.is_some() {
                    q.was = p.was;
                }
            }
            return Ok(Flushed::Sent(p.ver));
        }
        if current.is_none() && p.base != Expect::Absent {
            self.send_async(st, p.tmp, p.ver, p.stat, Expect::Absent)?;
            if let Some(q) = &mut st.pending {
                (q.merged, q.conflicts, q.own) = (p.merged, p.conflicts, p.own);
                if p.own.is_some() {
                    q.was = p.was;
                }
            }
            return Ok(Flushed::Sent(p.ver));
        }
        let next = self.merge_next(
            &st.path(),
            p.base,
            None,
            &p.tmp,
            p.ver.size,
            current,
            inline,
            &mut p.conflicts,
        );
        match next {
            Next::Merged(m, theirs) => {
                let (tmp, ver) = self.cache.tmp_from_bytes(&m).map_err(Refusal::err)?;
                let own = match p.own {
                    None => self.take_merge(st, (&p.tmp, p.ver), &m, &mut p.stat)?,
                    own => own,
                };
                let over = Expect::Is(theirs);
                if let Err(e) = self.send_async(st, tmp, ver, p.stat, over) {
                    self.go_back(st, if own.is_some() { p.was } else { over });
                    return Err(e);
                }
                if let Some(q) = &mut st.pending {
                    (q.merged, q.conflicts, q.own) = (true, p.conflicts, own);
                    if own.is_some() {
                        q.was = p.was;
                    }
                }
                Ok(Flushed::Sent(ver))
            }
            Next::Refuse(current, theirs) => Err(self.refuse(st, current, theirs)),
        }
    }

    // the host's current entry at path: Some(None) when it has nothing there, None when it cannot be asked
    fn host_meta(&self, path: &RelPath) -> Option<Option<Meta>> {
        let deadline = self.commit_deadline(0);
        match self.look(path, deadline, deadline) {
            Seen::File(meta) => Some(Some(meta)),
            Seen::Gone | Seen::Ignored => Some(None),
            Seen::Dir | Seen::Link | Seen::Unknown => None,
        }
    }

    // a new file the host never took: the guest copy is set to whatever the host holds, or kept when that is unknown
    fn give_up<T>(&self, st: &mut Staged, mut e: Refusal) -> Result<T, Refusal> {
        if let Some(current) = self.host_meta(&st.path()) {
            return Err(self.refuse(st, current, None));
        }
        self.ask_later_of(st.path(), st.node());
        if e.over.is_none() {
            e.own = self.keep_own(st).map(Box::new);
            e.over = Some(goes_over(st));
        }
        Err(e)
    }

    fn send(
        &self,
        mk: &dyn Fn(Option<Body>) -> Option<Op>,
        content: Option<(BorrowedFd<'_>, u64, Option<&BlobRef>)>,
        deadline: Instant,
    ) -> Result<Reply, i32> {
        self.send_told(mk, content, deadline, &[], None)?.reply
    }

    fn send_told(
        &self,
        mk: &dyn Fn(Option<Body>) -> Option<Op>,
        content: Option<(BorrowedFd<'_>, u64, Option<&BlobRef>)>,
        deadline: Instant,
        made: &[Ticket],
        sure: Option<u64>,
    ) -> Result<Heard, i32> {
        let (body, payload) = match content {
            Some((fd, size, base)) => {
                let (b, p) = body_for(fd, size, base)?;
                (Some(b), p)
            }
            None => (None, Payload::None),
        };
        // background warming yields the link while a write waits on the host
        let _busy = self.cache.gate().enter();
        let op = mk(body).ok_or(libc::EINVAL)?;
        // the pipe resends after a reconnect and on busy, in place
        let ticket = self.pipe.push_behind(op, payload, deadline, made, sure)?;
        let h = self.pipe.wait_sent(ticket, deadline);
        Ok(Heard {
            reply: h.res.map_err(|e| rpc_errno(&e)),
            resent: h.resent,
            on: h.on,
            at: h.at,
        })
    }

    // a link has no content to name it by, nor has a file the host never had, so what is there is asked before it is
    // moved, replaced or deleted: somebody can have put another at its name. the answer counts on the link it came on
    fn still_there(
        &self,
        path: &RelPath,
        was: Option<&Meta>,
        made: &[Ticket],
    ) -> Result<Option<u64>, Refusal> {
        let op = ask(path);
        let mk = move |_: Option<Body>| Some(op.clone());
        let heard = self.send_told(&mk, None, self.commit_deadline(0), made, None);
        let Heard { reply, on, .. } = heard.map_err(Refusal::err)?;
        match reply.map_err(Refusal::err)? {
            Reply::Conflict { current, .. } => match current {
                Some(m) if was.is_none_or(|w| self.looks_like(path, w, &m)) => Ok(on),
                Some(m) => Err(Refusal {
                    errno: REFUSED,
                    refused: true,
                    current: Some(m),
                    own: None,
                    over: None,
                }),
                None => Err(Refusal::err(libc::ENOENT)),
            },
            Reply::Done { .. } => Err(Refusal::err(libc::ENOENT)),
            Reply::Blob { .. } | Reply::Blobs { .. } | Reply::Hashes { .. } => {
                Err(Refusal::err(libc::EIO))
            }
        }
    }

    // a file is what it was taken for by its content alone
    fn looks_like(&self, path: &RelPath, was: &Meta, now: &Meta) -> bool {
        let ours = |v| was.version() == Some(v) || self.saves_there(path).contains(&v);
        was.kind == now.kind
            && was.link == now.link
            && (now.kind != Kind::File || now.version().is_some_and(ours))
    }

    // `own`: what the copy holds, when that is not what is sent
    fn commit(
        &self,
        st: &mut Staged,
        sent: (TmpBlob, Version, Mark),
        sync: bool,
        merged: bool,
        first: Option<Reply>,
        mut own: Option<Version>,
    ) -> Result<Flushed, Refusal> {
        let was = (st.base, st.base_ref.clone());
        let mut out = self.commit_as(st, sent, sync, merged, first, &mut own);
        // what the host has was not merged into the copy, which is saved over what it was made from next time as well
        if out.is_err() && own.is_some() {
            (st.base, st.base_ref) = was;
        }
        if let Err(e) = &mut out
            && !e.refused
        {
            e.own = self.keep_own(st).map(Box::new);
            e.over = Some(goes_over(st));
        }
        out
    }

    fn commit_as(
        &self,
        st: &mut Staged,
        (mut tmp, mut ver, mut stat): (TmpBlob, Version, Mark),
        sync: bool,
        mut merged: bool,
        mut first: Option<Reply>,
        own: &mut Option<Version>,
    ) -> Result<Flushed, Refusal> {
        let mut conflicts = 0;
        let (mut anew, mut heard) = (None, None);
        // of what the host said before its last word on the save nothing is to be shown any more
        let settled = |st: &Staged, at: Option<(Instant, RelPath)>| {
            if let Some((n, at)) = st.node().zip(at) {
                note_heard(&self.heard, n, at);
            }
        };
        loop {
            let reply = match first.take() {
                Some(r) => r,
                None => {
                    let path = self.moves.place(|| st.path());
                    let (base, perm) = (
                        st.base.map_or(Expect::Absent, Expect::Is),
                        st.base.is_none().then_some(st.perm),
                    );
                    let mtime_ns = if st.base.is_none() {
                        stamped(st, &stat.0)
                    } else {
                        None
                    };
                    let to = path.clone();
                    let mk = move |b: Option<Body>| {
                        Some(Op::Commit {
                            path: to.clone(),
                            base,
                            new: ver,
                            perm,
                            body: b?,
                            sync,
                            mtime_ns,
                        })
                    };
                    st.sent = true;
                    let src = Some((tmp.fd(), ver.size, st.base_ref.as_ref()));
                    let limit = self.commit_deadline(ver.size);
                    let sent = self.send_told(&mk, src, limit, &[], None);
                    let sent = sent.map_err(Refusal::err)?;
                    let (r, resent) = (sent.reply, sent.resent);
                    heard = Some((sent.at, path.clone()));
                    if r.is_err() && resent {
                        self.note_unheard(&path, ver, Some(base));
                        st.merge = own.map(|held| (ver, held));
                        // it may land after all
                        let (at, node) = (st.path(), st.node());
                        self.ask_later_of(at.clone(), node);
                        self.ask_behind(&path, move |l| l.name(at.clone(), node));
                    }
                    // the directory it is in left for another name first
                    if matches!(r, Ok(Reply::Conflict { .. }) | Err(libc::ENOENT))
                        && self.moves.place(|| st.path()) != path
                    {
                        continue;
                    }
                    r.map_err(Refusal::err)?
                }
            };
            match reply {
                Reply::Done { mut meta } => {
                    settled(st, heard);
                    // a chmod or utimes queued behind this commit has not reached the host yet, but is already true here
                    if let Some(p) = st.want_perm {
                        meta.perm = p;
                    }
                    if let Some(m) = st.want_mtime
                        && sys::stat_key(st.fd.as_fd())
                            .is_ok_and(|k| k.mtime_ns == sys::stored_mtime(m))
                    {
                        meta.mtime_ns = m;
                    }
                    // sent in place, so it is stamped once sent, as a copy is once copied
                    if tmp.is_borrowed() && sys::stat_key(st.fd.as_fd()).is_ok_and(|k| k == stat.0)
                    {
                        stat = mark(stat.0);
                    }
                    st.unpublished = tmp.is_borrowed().then_some(ver);
                    let _ = self.cache.publish(tmp, Some(&st.path()));
                    let old = st.base;
                    // a copy left as it was goes on from there, and is merged again when it is saved again
                    let holds = own.unwrap_or(ver);
                    st.base = Some(holds);
                    st.base_ref = self.cache.get(&holds.hash);
                    (st.synced, st.ahead, st.merge) = (Some(stat), false, None);
                    if merged {
                        self.say(NoticeKind::Merged, &st.path());
                    }
                    self.log(peek::commit_row(&st.path(), old, ver, merged, now_ms()));
                    self.made(&st.path(), Some(ver));
                    return Ok(Flushed::Committed {
                        meta,
                        merged,
                        anew,
                        own: *own,
                    });
                }
                // nothing of anybody's is in the way of a file that is gone, and what was written is not lost with it
                Reply::Conflict { current: None, .. } if st.base.is_some() => {
                    (st.base, st.base_ref) = (None, None);
                    anew = Some(st.path());
                }
                Reply::Conflict { current, inline } => {
                    let there = current.as_ref().and_then(Meta::version);
                    let mixed = st.merge.filter(|(m, _)| there == Some(*m));
                    if let Some((_, held)) = mixed {
                        (st.base, st.base_ref) = (Some(held), self.cache.get(&held.hash));
                    }
                    let base = st.base.map_or(Expect::Absent, Expect::Is);
                    // a merge from here has somebody else's part in it, which the copy lacks
                    if mixed.is_none()
                        && let Some(v) = self.own_at(&st.path(), current.as_ref(), base)
                        && st.base != Some(v)
                        && v != ver
                    {
                        (st.base, st.base_ref) = (Some(v), self.cache.get(&v.hash));
                        continue;
                    }
                    let seen = sys::stat_key(st.fd.as_fd()).map(mark);
                    if let Some(now) = self.settled_content(&tmp, ver)? {
                        (tmp, ver) = now;
                        stat = seen.map_err(|e| Refusal::err(io_errno(&e)))?;
                    }
                    match self.merge_next(
                        &st.path(),
                        base,
                        st.base_ref.as_ref(),
                        &tmp,
                        ver.size,
                        current,
                        inline,
                        &mut conflicts,
                    ) {
                        Next::Merged(m, theirs) => {
                            let next = self.cache.tmp_from_bytes(&m).map_err(Refusal::err)?;
                            if own.is_none() {
                                *own = self.take_merge(st, (&tmp, ver), &m, &mut stat)?;
                            }
                            (tmp, ver) = next;
                            st.base = Some(theirs);
                            st.base_ref = self.cache.get(&theirs.hash);
                            merged = true;
                        }
                        Next::Refuse(current, theirs) => {
                            settled(st, heard);
                            drop(tmp);
                            return Err(self.refuse(st, current, theirs));
                        }
                    }
                }
                Reply::Blob { .. } | Reply::Blobs { .. } | Reply::Hashes { .. } => {
                    return Err(Refusal::err(libc::EIO));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_next(
        &self,
        path: &RelPath,
        base: Expect,
        base_ref: Option<&BlobRef>,
        ours: &TmpBlob,
        ours_size: u64,
        current: Option<Meta>,
        inline: Option<Bytes>,
        conflicts: &mut u32,
    ) -> Next {
        *conflicts += 1;
        let theirs = self.theirs(path, current.as_ref(), inline);
        if *conflicts > MERGE_TRIES {
            return Next::Refuse(current, theirs);
        }
        let b = match base {
            Expect::Absent => Some(Vec::new()),
            Expect::Is(v) => self.base_bytes(path, v, base_ref),
            Expect::Dir | Expect::Any | Expect::Ver(_) => None,
        };
        let o = read_len(ours.fd(), ours_size, MERGE_MAX).ok();
        match (
            resolve(
                b.as_deref(),
                o.as_deref(),
                theirs.as_ref().map(|t| t.1.as_slice()),
            ),
            theirs,
        ) {
            (Resolve::Merged(m), Some((tv, _))) => Next::Merged(m, tv),
            (_, theirs) => Next::Refuse(current, theirs),
        }
    }

    // the host's current content, verified and cached; None when it is not a mergeable file
    fn theirs(
        &self,
        path: &RelPath,
        current: Option<&Meta>,
        inline: Option<Bytes>,
    ) -> Option<(Version, Vec<u8>)> {
        let cur = current.filter(|m| m.kind == Kind::File)?;
        let v = cur.version()?;
        if let Some(b) = inline
            && b.0.len() as u64 == v.size
            && blake3::hash(&b.0).as_bytes() == &v.hash
        {
            let _ = self.cache.insert_bytes(&v.hash, &b.0, Some(path));
            return (v.size <= MERGE_MAX).then_some((v, b.0));
        }
        if v.size > MERGE_MAX {
            return None;
        }
        let r = self
            .cache
            .fetch_whole(&v.hash, path, v.size, fetch_deadline(v.size))
            .ok()?;
        Some((v, r.read_all(MERGE_MAX).ok()?))
    }

    fn base_bytes(&self, path: &RelPath, v: Version, r: Option<&BlobRef>) -> Option<Vec<u8>> {
        if v.size > MERGE_MAX {
            return None;
        }
        if let Some(b) = r.filter(|b| b.hash() == &v.hash && b.is_complete()) {
            return b.read_all(MERGE_MAX).ok();
        }
        let b = self
            .cache
            .fetch_whole(&v.hash, path, v.size, fetch_deadline(v.size))
            .ok()?;
        b.read_all(MERGE_MAX).ok()
    }

    // the later edit loses: staging takes the host's content, nothing of ours is kept anywhere
    fn refuse(
        &self,
        st: &mut Staged,
        current: Option<Meta>,
        theirs: Option<(Version, Vec<u8>)>,
    ) -> Refusal {
        st.refused = true;
        st.base_ref = None;
        st.pending = None;
        st.synced = None;
        if let Some((v, b)) = &theirs {
            let _ = self.cache.insert_bytes(&v.hash, b, Some(&st.path()));
        }
        let own = self.keep_own(st);
        if own.is_none() {
            let b = theirs.as_ref().map_or(&[][..], |(_, b)| b);
            if overwrite(st.fd.as_fd(), b).is_err() {
                let _ = crate::sys::fs::ftruncate(&*st.fd, 0);
            }
        }
        self.say(NoticeKind::Refused, &st.path());
        Refusal {
            errno: REFUSED,
            refused: true,
            current,
            own: own.map(Box::new),
            over: None,
        }
    }

    // where another version of a file is another file, this one stays what its programs wrote. it can be opened by its
    // old name for a moment yet, so its content is at hand
    fn keep_own(&self, st: &Staged) -> Option<Version> {
        if !self.keeps.load(SeqCst) {
            return None;
        }
        let (tmp, v) = self.cache.snapshot(st.fd.as_fd()).ok()?;
        self.cache.publish(tmp, None).ok()?;
        Some(v)
    }

    // the copy becomes the merge that was made from what was sent of it, or stays as it is: where its programs have it
    // as they wrote it, and when more was written to it since, which is still to be saved. then what was sent is given
    fn take_merge(
        &self,
        st: &Staged,
        (sent, v): (&TmpBlob, Version),
        merge: &[u8],
        stat: &mut Mark,
    ) -> Result<Option<Version>, Refusal> {
        self.keep_content(sent, v)?;
        if self.keeps.load(SeqCst) {
            return Ok(Some(v));
        }
        let _still = self.writes.write().unwrap_or_else(|e| e.into_inner());
        let now = || sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)));
        if !Self::holds(st, stat, &now()?, v) {
            return Ok(Some(v));
        }
        overwrite(st.fd.as_fd(), merge).map_err(Refusal::err)?;
        *stat = mark(now()?);
        Ok(None)
    }

    // held while a program's write goes into a copy
    pub fn writing(&self) -> RwLockReadGuard<'_, ()> {
        self.writes.read().unwrap_or_else(|e| e.into_inner())
    }

    // a copy that is left as it is is merged from this the next time
    fn keep_content(&self, sent: &TmpBlob, v: Version) -> Result<(), Refusal> {
        read_len(sent.fd(), v.size, MERGE_MAX)
            .and_then(|data| self.cache.insert_bytes(&v.hash, &data, None))
            .map_err(Refusal::err)
    }

    // content sent from the copy itself can be written over at any time, so what is merged is set apart first
    fn settled_content(
        &self,
        sent: &TmpBlob,
        v: Version,
    ) -> Result<Option<(TmpBlob, Version)>, Refusal> {
        if !sent.is_borrowed() || v.size > MERGE_MAX {
            return Ok(None);
        }
        let now = self.cache.snapshot(sent.fd()).map_err(Refusal::err)?;
        Ok(Some(now))
    }

    // set where another version of a file is another file
    pub fn keep_copies(&self, on: bool) {
        self.keeps.store(on, SeqCst);
    }

    fn refuse_path(&self, path: &RelPath, current: Option<Meta>, inline: Option<Bytes>) -> Refusal {
        if let (Some(v), Some(b)) = (current.as_ref().and_then(Meta::version), inline)
            && blake3::hash(&b.0).as_bytes() == &v.hash
        {
            let _ = self.cache.insert_bytes(&v.hash, &b.0, Some(path));
        }
        self.say(NoticeKind::Refused, path);
        Refusal {
            errno: REFUSED,
            refused: true,
            current,
            own: None,
            over: None,
        }
    }

    fn load_ours(&self, at: &RelPath, v: Option<Version>) -> Option<(TmpBlob, Version)> {
        let v = v?;
        if v.size > MERGE_MAX {
            return None;
        }
        let b = self
            .cache
            .fetch_whole(&v.hash, at, v.size, fetch_deadline(v.size))
            .ok()?;
        self.cache.tmp_from_bytes(&b.read_all(MERGE_MAX).ok()?).ok()
    }

    // what a rename that landed on a lost link left at `to`; None when that is not what the host has there
    fn moved_before(
        &self,
        to: &RelPath,
        target: Target<'_>,
        to_expect: Expect,
        ours: Option<Version>,
        shown: Shown<'_>,
    ) -> Option<Meta> {
        let was = shown.from;
        let Target::Rename { .. } = target else {
            return None;
        };
        match (self.look_now(to), was.map(|m| m.kind)) {
            (Seen::File(m), _) => (ours.is_some() && m.version() == ours).then_some(m),
            (Seen::Dir, Some(Kind::Dir)) if to_expect == Expect::Dir => {
                let there = |n: &Name| {
                    let seen = to.join(n).map(|p| self.look_now(&p));
                    !matches!(seen, Ok(Seen::Gone | Seen::Unknown) | Err(_))
                };
                was.filter(|_| shown.inside.is_none_or(there)).cloned()
            }
            (Seen::Dir, Some(Kind::Dir)) | (Seen::Link, Some(Kind::Symlink)) => {
                was.filter(|_| to_expect == Expect::Absent).cloned()
            }
            _ => None,
        }
    }

    // writes `content` (or moves `from`) onto `to` under CAS, merging into the host's version on conflict
    fn cas_write(
        &self,
        to: &RelPath,
        mut target: Target<'_>,
        mut ours_ver: Option<Version>,
        mut to_expect: Expect,
        mut content: Option<(TmpBlob, Version)>,
        shown: Shown<'_>,
    ) -> Result<Written, Refusal> {
        let _aim = self.aim(to);
        let (mut conflicts, mut asked) = (0, 0);
        let (mut merged, mut own) = (None, None);
        let mut made = match target {
            Target::Rename { made, .. } => made,
            Target::Commit { .. } => &[],
        };
        loop {
            let ver = content.as_ref().map(|c| c.1);
            let (mut on, mut other) = (None, None);
            if let Target::Rename {
                from,
                from_expect: Expect::Any,
                ..
            } = target
            {
                on = match self.still_there(from, shown.from, std::mem::take(&mut made)) {
                    Err(e) if e.refused => {
                        self.ask_later(from.clone());
                        self.recheck();
                        let file = shown.from.is_some_and(|m| m.kind == Kind::File);
                        return Err(Refusal::err(if file { REFUSED } else { libc::ENOENT }));
                    }
                    r => r?,
                };
            }
            if to_expect == Expect::Any {
                match self.still_there(to, shown.to, std::mem::take(&mut made)) {
                    // the link the host told of the other end on is gone
                    Ok(at) if on.is_some() && at != on => {
                        ask_again(&mut asked)?;
                        continue;
                    }
                    Ok(at) => on = at,
                    Err(e) if e.refused => other = e.current,
                    Err(e) if e.errno == libc::ENOENT => to_expect = Expect::Absent,
                    Err(e) => return Err(e),
                }
            }
            let te = to_expect;
            let mk = move |b: Option<Body>| match target {
                Target::Rename {
                    from, from_expect, ..
                } => Some(Op::Rename {
                    from: from.clone(),
                    to: to.clone(),
                    from_expect,
                    to_expect: te,
                    body: ver.zip(b),
                }),
                Target::Commit { perm } => {
                    let (new, body) = ver.zip(b)?;
                    Some(Op::Commit {
                        path: to.clone(),
                        base: te,
                        new,
                        perm: (te == Expect::Absent).then_some(perm),
                        body,
                        sync: false,
                        mtime_ns: None,
                    })
                }
            };
            let src = content.as_ref().map(|(t, v)| (t.fd(), v.size, None));
            let limit = self.commit_deadline(ver.map_or(0, |v| v.size));
            let sent = match other {
                Some(m) => Ok(Heard::known(m, on)),
                None => self.send_told(&mk, src, limit, std::mem::take(&mut made), on),
            };
            let sent = sent.map_err(Refusal::err)?;
            let (reply, resent, heard_on) = (sent.reply, sent.resent, sent.on);
            if let (Err(libc::EIO), true, Target::Rename { from, .. }) = (&reply, resent, target) {
                let no = lock(&self.open).move_(from.clone(), to.clone());
                if let Some(v) = ver.or(ours_ver) {
                    self.note_unheard(to, v, None);
                } else if let Some(m) = shown.from {
                    self.note_carried(to, m);
                }
                self.ask_behind(to, move |l| l.pass(no));
            }
            let reply = match reply {
                Err(libc::ENOENT) if resent && content.is_none() => {
                    match self.moved_before(to, target, te, ours_ver, shown) {
                        Some(meta) => Reply::Done { meta },
                        None => return Err(Refusal::err(libc::ENOENT)),
                    }
                }
                r => r.map_err(Refusal::err)?,
            };
            match reply {
                Reply::Done { meta } => {
                    let ver = match content {
                        Some((t, v)) => {
                            let _ = self.cache.publish(t, Some(to));
                            Some(v)
                        }
                        None => ours_ver,
                    };
                    if merged.is_some() {
                        self.say(NoticeKind::Merged, to);
                    }
                    self.made(to, ver);
                    return Ok(Written {
                        meta,
                        ver,
                        merged,
                        own,
                    });
                }
                Reply::Conflict { current, inline } => {
                    let now = current.as_ref();
                    // it went on another link than the one where the host said what is there, and took nothing
                    if on.is_some() && heard_on != on {
                        ask_again(&mut asked)?;
                        continue;
                    }
                    if let Target::Rename { from_expect, .. } = &mut target
                        && let Some(e) = numbered_anew(*from_expect, shown.from, now)
                    {
                        *from_expect = e;
                        continue;
                    }
                    if let Some(e) = numbered_anew(to_expect, shown.to, now) {
                        to_expect = e;
                        continue;
                    }
                    // the name is free by now, so nothing of anybody's is in the way: an earlier rename from here that
                    // got no answer may have moved it, and a refusal would take the source as well
                    if now.is_none() && to_expect != Expect::Absent {
                        to_expect = Expect::Absent;
                        continue;
                    }
                    // the host has this very content there, as after a send that landed and was answered
                    // on a lost link: only the source its replay made anew is left to clear
                    if content.is_none()
                        && ours_ver.is_some()
                        && let Some(meta) = current.as_ref().filter(|m| m.version() == ours_ver)
                    {
                        if let (Target::Rename { from, .. }, Some(v)) = (target, ours_ver) {
                            self.leave(from, v);
                        }
                        self.made(to, ours_ver);
                        return Ok(Written {
                            meta: meta.clone(),
                            ver: ours_ver,
                            merged,
                            own,
                        });
                    }
                    // the same of what it moves, which the host tells no differently
                    if content.is_none()
                        && let Target::Rename {
                            from, from_expect, ..
                        } = &mut target
                        && let Some(v) = self.own_at(from, now, *from_expect)
                        && *from_expect != Expect::Is(v)
                    {
                        (*from_expect, ours_ver) = (Expect::Is(v), Some(v));
                        continue;
                    }
                    if let Some(v) = self.own_at(to, now, to_expect)
                        && to_expect != Expect::Is(v)
                        && Some(v) != ver
                    {
                        to_expect = Expect::Is(v);
                        continue;
                    }
                    // it can be all that is left of that file, and what was to take its place is not refused either
                    if let Target::Rename { .. } = target
                        && now.is_some_and(|m| self.moved_here(to, m))
                    {
                        self.ask_later(to.clone());
                        self.recheck();
                        return Err(Refusal::err(libc::EIO));
                    }
                    if content.is_none() {
                        let from = match target {
                            Target::Rename { from, .. } => from,
                            Target::Commit { .. } => to,
                        };
                        match self.load_ours(from, ours_ver) {
                            Some(c) => content = Some(c),
                            None => return Err(self.refuse_path(to, current, inline)),
                        }
                    }
                    if let Some((t, v)) = &content
                        && let Some(now) = self.settled_content(t, *v)?
                    {
                        content = Some(now);
                    }
                    let Some((tmp, v)) = content.as_ref() else {
                        return Err(Refusal::err(libc::EIO));
                    };
                    match self.merge_next(
                        to,
                        to_expect,
                        None,
                        tmp,
                        v.size,
                        current,
                        inline,
                        &mut conflicts,
                    ) {
                        Next::Merged(m, tv) => {
                            if own.is_none() {
                                self.keep_content(tmp, *v)?;
                                own = Some(*v);
                            }
                            content = Some(self.cache.tmp_from_bytes(&m).map_err(Refusal::err)?);
                            merged = Some(m);
                            to_expect = Expect::Is(tv);
                        }
                        Next::Refuse(current, theirs) => {
                            if let Some((v, b)) = &theirs {
                                let _ = self.cache.insert_bytes(&v.hash, b, Some(to));
                            }
                            self.say(NoticeKind::Refused, to);
                            return Err(Refusal {
                                errno: REFUSED,
                                refused: true,
                                current,
                                own: None,
                                over: None,
                            });
                        }
                    }
                }
                Reply::Blob { .. } | Reply::Blobs { .. } | Reply::Hashes { .. } => {
                    return Err(Refusal::err(libc::EIO));
                }
            }
        }
    }

    // on refusal the caller removes `from` locally; the host copy of a pipelined tmp is removed here
    pub fn rename(&self, r: RenameReq<'_>) -> Result<Renamed, Refusal> {
        let (from, to, to_expect, local) = (r.from, r.to, r.to_expect, r.local.is_some());
        let out = self.rename_op(r);
        if let Ok(w) = &out {
            self.log(peek::rename_row(
                from,
                to,
                to_expect,
                local,
                &w.meta,
                now_ms(),
            ));
        }
        out
    }

    fn rename_op(&self, r: RenameReq<'_>) -> Result<Renamed, Refusal> {
        let entry = r.staging.and_then(|id| self.entry(id));
        let mut guard = entry.as_ref().map(|e| lock(e));
        if let Some(st) = guard.as_deref_mut() {
            return self.rename_staged(st, &r);
        }
        let shown = Shown {
            from: r.meta,
            to: r.over,
            inside: r.inside,
        };
        if let Some((fd, perm)) = r.local {
            let (t, v) = self.cache.snapshot(fd).map_err(Refusal::err)?;
            return self
                .cas_write(
                    r.to,
                    Target::Commit { perm },
                    None,
                    r.to_expect,
                    Some((t, v)),
                    shown,
                )
                .map(Renamed::from);
        }
        let ours = match r.from_expect {
            Expect::Is(v) => Some(v),
            _ => None,
        };
        let out = self.cas_write(
            r.to,
            Target::Rename {
                from: r.from,
                from_expect: r.from_expect,
                made: r.made,
            },
            ours,
            r.to_expect,
            None,
            shown,
        );
        if let (Err(e), true, Some(v)) = (&out, r.discard, ours)
            && e.refused
        {
            self.leave(r.from, v);
        }
        // what went without a copy was cut loose from its name only where another version is another file
        let kept = self.keeps.load(SeqCst);
        out.map(|w| {
            Renamed::from(Written {
                own: w.own.filter(|_| kept),
                ..w
            })
        })
    }

    fn rename_staged(&self, st: &mut Staged, r: &RenameReq<'_>) -> Result<Renamed, Refusal> {
        if st.refused {
            return Err(Refusal::err(REFUSED));
        }
        // the queued one has the host's part, which the copy has not
        if st.pending.as_ref().is_some_and(|p| p.own.is_some()) {
            return Err(Refusal::err(libc::EAGAIN));
        }
        let stat = sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)))?;
        let began = mark(stat);
        let (mut host_ver, clean) = match &st.pending {
            Some(p) => (Some(p.ver), trusted(Some(&p.stat), &stat)),
            None => (st.base, trusted(st.synced.as_ref(), &stat)),
        };
        // content the host does not have yet travels inside the rename itself
        let mut content = None;
        if !clean || host_ver.is_none() {
            let (t, v) = self
                .snap_staged(st, stat.size, true)
                .map_err(Refusal::err)?;
            if Some(v) != host_ver {
                content = Some((t, v));
            }
        }
        // a chmod or utimes of a new file is in the commit of its first content, or in none yet: what
        // goes inside the rename arrives without
        let owes = st.base.is_none()
            && (st.pending.is_none() || content.is_some())
            && (st.want_perm.is_some() || st.want_mtime.is_some());
        let mut sent = content.as_ref().map(|c| c.1);
        let mut in_place = content.as_ref().is_some_and(|c| c.0.is_borrowed());
        let from_expect = host_ver.map_or(Expect::Absent, Expect::Is);
        let mut out = self.cas_write(
            r.to,
            Target::Rename {
                from: r.from,
                from_expect,
                made: r.made,
            },
            host_ver,
            r.to_expect,
            content,
            Shown {
                from: r.meta,
                to: r.over,
                inside: r.inside,
            },
        );
        // the host refused the save this rename relied on: send the content inside the rename
        if out.is_err()
            && let Some(p) = st.pending.take_if(|p| p.cell.failed())
        {
            self.go_back(st, p.was);
            let (t, v) = self.cache.snapshot(st.fd.as_fd()).map_err(Refusal::err)?;
            sent = Some(v);
            host_ver = st.base;
            in_place = false;
            out = self.cas_write(
                r.to,
                Target::Rename {
                    from: r.from,
                    from_expect: host_ver.map_or(Expect::Absent, Expect::Is),
                    made: r.made,
                },
                host_ver,
                r.to_expect,
                Some((t, v)),
                Shown {
                    from: None,
                    to: r.over,
                    inside: r.inside,
                },
            );
        }
        // answered by the host, so the create before it landed and must not be sent again; one that got
        // no answer leaves the create waiting under its old name
        let answered = out.as_ref().map_or_else(|e| e.refused, |_| true);
        if answered && let Some(p) = st.pending.take() {
            if p.unanswered() {
                self.pipe.cancel(p.ticket);
            }
            let _ = self.cache.publish(p.tmp, Some(r.from));
        }
        match out {
            Ok(w) => {
                st.go(r.to.clone());
                st.ahead = false;
                let landed = w.ver.or(sent).or(host_ver);
                let own = match w.merged.as_ref().zip(w.own) {
                    Some((m, own)) => self.take_renamed(st, own, m, &began)?,
                    None => None,
                };
                st.base = own.or(landed);
                st.unpublished = match (sent, &w.merged) {
                    (None, _) => st.unpublished,
                    (Some(_), None) if in_place => w.ver,
                    _ => None,
                };
                st.base_ref = st.base.and_then(|v| self.cache.get(&v.hash));
                st.synced = if w.merged.is_some() && own.is_none() {
                    None
                } else {
                    Some(began)
                };
                let set = match landed {
                    Some(v) if owes => self.send_owed(st, r.to, v, &stat),
                    _ => None,
                };
                let merged = w.merged.is_some();
                Ok(Renamed {
                    meta: set.unwrap_or(w.meta),
                    merged,
                    own,
                })
            }
            Err(e) => {
                if e.refused {
                    if let Some(v) = host_ver {
                        self.leave(r.from, v);
                    }
                    st.refused = true;
                    st.base_ref = None;
                    st.synced = None;
                    if !self.keeps.load(SeqCst) {
                        let _ = crate::sys::fs::ftruncate(&*st.fd, 0);
                    }
                }
                Err(e)
            }
        }
    }

    // the same for a merge a rename took along
    fn take_renamed(
        &self,
        st: &Staged,
        own: Version,
        merge: &[u8],
        began: &Mark,
    ) -> Result<Option<Version>, Refusal> {
        if self.keeps.load(SeqCst) {
            return Ok(Some(own));
        }
        let _still = self.writes.write().unwrap_or_else(|e| e.into_inner());
        let now = sys::stat_key(st.fd.as_fd()).map_err(|e| Refusal::err(io_errno(&e)))?;
        if !Self::holds(st, began, &now, own) {
            return Ok(Some(own));
        }
        overwrite(st.fd.as_fd(), merge).map_err(Refusal::err)?;
        Ok(None)
    }

    // the rename is already answered, so a host refusing the mode and mtime leaves the file as it is
    fn send_owed(&self, st: &Staged, to: &RelPath, ver: Version, stat: &StatKey) -> Option<Meta> {
        let (perm, mtime_ns) = (st.want_perm, stamped(st, stat));
        if perm.is_none() && mtime_ns.is_none() {
            return None;
        }
        let to = to.clone();
        let mk = move |_: Option<Body>| {
            Some(Op::SetAttr {
                path: to.clone(),
                expect: Expect::Is(ver),
                perm,
                mtime_ns,
            })
        };
        match self.send(&mk, None, self.commit_deadline(0)) {
            Ok(Reply::Done { meta }) => Some(meta),
            _ => {
                self.lose();
                self.say(NoticeKind::Refused, &st.path());
                None
            }
        }
    }

    fn simple(&self, path: &RelPath, op: Op) -> Result<Meta, Refusal> {
        self.simple_behind(path, op, None, &[])
    }

    fn simple_behind(
        &self,
        path: &RelPath,
        mut op: Op,
        shown: Option<&Meta>,
        mut made: &[Ticket],
    ) -> Result<Meta, Refusal> {
        let (mut tries, mut asked, mut late) = (0, 0, false);
        loop {
            let (mut on, mut other) = (None, None);
            if let Op::Remove { expect, .. } | Op::SetAttr { expect, .. } = &op
                && *expect == Expect::Any
            {
                match self.still_there(path, shown, std::mem::take(&mut made)) {
                    Err(e) if e.refused => other = e.current,
                    r => on = r?,
                }
            }
            let sending = op.clone();
            let mk = move |_: Option<Body>| Some(sending.clone());
            let limit = self.commit_deadline(0);
            let sent = match other {
                Some(m) => Ok(Heard::known(m, None)),
                None => self.send_told(&mk, None, limit, std::mem::take(&mut made), on),
            };
            let sent = sent.map_err(Refusal::err)?;
            let (reply, resent, heard_on) = (sent.reply, sent.resent, sent.on);
            late |= resent;
            match reply.map_err(Refusal::err)? {
                Reply::Done { meta } => return Ok(meta),
                // it went on another link than the one where the host said what is there, and took nothing
                Reply::Conflict { .. } if on.is_some() && heard_on != on => {
                    ask_again(&mut asked)?;
                }
                Reply::Conflict { current, inline } => {
                    if let Op::Remove { expect, .. } | Op::SetAttr { expect, .. } = &mut op
                        && let Some(e) = numbered_anew(*expect, shown, current.as_ref())
                    {
                        *expect = e;
                        continue;
                    }
                    // what a save from here left there, and nobody heard of
                    if let Op::Remove { expect, .. } | Op::SetAttr { expect, .. } = &mut op
                        && let Some(v) = self.own_at(path, current.as_ref(), *expect)
                        && *expect != Expect::Is(v)
                    {
                        *expect = Expect::Is(v);
                        continue;
                    }
                    // a mode is the file's, whatever somebody saved in it just then. what they saved has its own date. one
                    // that was sent twice can have been set the first time, and what is there now be what they set after
                    if let Op::SetAttr {
                        expect,
                        perm: Some(_),
                        mtime_ns,
                        ..
                    } = &mut op
                        && !late
                        && tries < MODE_TRIES
                        && shown.is_some_and(|m| m.kind == Kind::File)
                        && let Some(v) = current.as_ref().and_then(Meta::version)
                    {
                        (*expect, *mtime_ns) = (Expect::Is(v), None);
                        tries += 1;
                        continue;
                    }
                    return Err(self.refuse_path(path, current, inline));
                }
                Reply::Blob { .. } | Reply::Blobs { .. } | Reply::Hashes { .. } => {
                    return Err(Refusal::err(libc::EIO));
                }
            }
        }
    }

    pub fn remove(
        &self,
        path: &RelPath,
        expect: Expect,
        shown: Option<&Meta>,
    ) -> Result<Meta, Refusal> {
        self.remove_made(path, expect, shown, &[])
    }

    // `made`: the unanswered creation of the link it takes away
    pub fn remove_made(
        &self,
        path: &RelPath,
        expect: Expect,
        shown: Option<&Meta>,
        made: &[Ticket],
    ) -> Result<Meta, Refusal> {
        let op = Op::Remove {
            path: path.clone(),
            expect,
        };
        let out = self.simple_behind(path, op, shown, made);
        if out.is_ok() {
            self.removed(path, expect);
        }
        out
    }

    pub fn setattr(
        &self,
        path: &RelPath,
        expect: Expect,
        shown: Option<&Meta>,
        perm: Option<u16>,
        mtime_ns: Option<i64>,
    ) -> Result<Meta, Refusal> {
        let op = Op::SetAttr {
            path: path.clone(),
            expect,
            perm,
            mtime_ns,
        };
        self.simple_behind(path, op, shown, &[])
    }

    pub fn mkdir(&self, path: &RelPath, perm: u16) -> Result<Meta, i32> {
        self.simple(
            path,
            Op::Mk {
                path: path.clone(),
                what: Mk::Dir { perm },
            },
        )
        .map_err(|e| if e.refused { libc::EEXIST } else { e.errno })
    }

    pub fn symlink(&self, path: &RelPath, target: &LinkTarget) -> Result<Meta, i32> {
        self.simple(
            path,
            Op::Mk {
                path: path.clone(),
                what: Mk::Symlink {
                    target: target.clone(),
                },
            },
        )
        .map_err(|e| if e.refused { libc::EEXIST } else { e.errno })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::cache::{CacheConfig, Done, Remote};
    use crate::guest::tree::{GTree, NodeId};
    use crate::net::rpc::ChunkSink;
    use crate::proto::{Change, ReqId, Seq, VerKey};
    use crate::tui::feed::{By, What};
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Script {
        replies: Mutex<VecDeque<Result<Reply, RpcError>>>,
        ops: Mutex<Vec<Op>>,
        // while set, a request is logged and its answer withheld until answer() gives it
        hold: AtomicBool,
        held: Mutex<VecDeque<Done>>,
        // done as the next requests go out, one for each
        meanwhile: Mutex<VecDeque<Meanwhile>>,
    }

    type Meanwhile = Box<dyn FnOnce() + Send>;

    impl Script {
        fn next(&self, op: Op) -> Result<Reply, RpcError> {
            lock(&self.ops).push(op);
            let meanwhile = lock(&self.meanwhile).pop_front();
            if let Some(f) = meanwhile {
                f();
            }
            lock(&self.replies)
                .pop_front()
                .unwrap_or(Err(RpcError::Closed))
        }

        fn answer(&self, r: Result<Reply, RpcError>) {
            let d = lock(&self.held).pop_front().expect("nothing held");
            d(r);
        }
    }

    impl Remote for Script {
        fn call(&self, op: Op, _d: Instant) -> Result<Reply, RpcError> {
            self.next(op)
        }
        fn call_stream(
            &self,
            op: Op,
            _s: Box<dyn ChunkSink>,
            _d: Instant,
        ) -> Result<Reply, RpcError> {
            self.next(op)
        }
        fn submit(&self, op: Op, done: Done) -> Result<ReqId, RpcError> {
            if self.hold.load(Ordering::SeqCst) {
                // logged last, so a counted request is already held
                lock(&self.held).push_back(done);
                lock(&self.ops).push(op);
                return Ok(1);
            }
            done(self.next(op));
            Ok(1)
        }
        fn submit_stream(
            &self,
            op: Op,
            _s: Box<dyn ChunkSink>,
            done: Done,
        ) -> Result<ReqId, RpcError> {
            done(self.next(op));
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

    struct Rig {
        d: Dir,
        cache: Arc<BlobCache>,
        script: Arc<Script>,
        w: Writer,
        notes: Arc<Mutex<Vec<Notice>>>,
        rows: Arc<Mutex<Vec<Entry>>>,
    }

    fn rig(tag: &str) -> Rig {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "proj-write-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        let slot = RemoteSlot::new();
        let script = Arc::new(Script::default());
        slot.set(Some(script.clone() as Arc<dyn Remote>));
        let (landed, _) = crossbeam_channel::unbounded();
        let pipe = Pipe::new(slot.clone(), landed).unwrap();
        let cache = Arc::new(
            BlobCache::open(
                &CacheConfig {
                    dir: p.clone(),
                    cap: Some(1 << 30),
                },
                slot,
            )
            .unwrap(),
        );
        let notes = Arc::new(Mutex::new(Vec::new()));
        let n = notes.clone();
        let rows = Arc::new(Mutex::new(Vec::new()));
        let f = rows.clone();
        let w = Writer::new(
            cache.clone(),
            pipe,
            Arc::new(move |x: Notice| lock(&n).push(x)),
        )
        .with_feed(Arc::new(move |e: Entry| lock(&f).push(e)));
        Rig {
            d: Dir(p),
            cache,
            script,
            w,
            notes,
            rows,
        }
    }

    fn ver(b: &[u8]) -> Version {
        Version {
            hash: *blake3::hash(b).as_bytes(),
            size: b.len() as u64,
        }
    }

    fn meta(v: Version) -> Meta {
        Meta {
            kind: Kind::File,
            perm: 0o644,
            size: v.size,
            mtime_ns: 1,
            ctime_ns: 1,
            hash: Some(v.hash),
            link: None,
            git_ro: false,
        }
    }

    fn files(p: &Path) -> usize {
        std::fs::read_dir(p).map_or(0, |d| {
            d.filter_map(Result::ok)
                .map(|e| {
                    if e.path().is_dir() {
                        files(&e.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
    }

    fn staged(fd: &OwnedFd) -> Vec<u8> {
        let len = sys::stat_key(fd.as_fd()).unwrap().size;
        read_len(fd.as_fd(), len, 1 << 20).unwrap()
    }

    fn open_edit(r: &Rig, p: &RelPath, base: &[u8], ours: &[u8]) -> (u32, Arc<OwnedFd>) {
        let vb = ver(base);
        r.cache.insert_bytes(&vb.hash, base, Some(p)).unwrap();
        let (id, fd) =
            r.w.open_for_write(OpenW {
                path: p,
                base: Some(vb),
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            })
            .unwrap();
        assert_eq!(staged(&fd), base);
        overwrite(fd.as_fd(), ours).unwrap();
        (id, fd)
    }

    #[test]
    fn a_refused_delete_is_remembered_once_and_not_for_long() {
        let (mut q, now) = (VecDeque::new(), Instant::now());
        let p = |i: usize| RelPath::new(&format!("f{i}")).unwrap();
        remember(&mut q, p(0), now);
        remember(&mut q, p(0), now);
        assert!(take(&mut q, &p(0), now));
        assert!(!take(&mut q, &p(0), now));
        remember(&mut q, p(1), now);
        assert!(!take(&mut q, &p(1), now + REFUSED_KEPT));
        for i in 0..REFUSED_MAX + 5 {
            remember(&mut q, p(i), now);
        }
        assert_eq!(q.len(), REFUSED_MAX);
        assert!(!take(&mut q, &p(4), now) && take(&mut q, &p(5), now));
        remember(&mut q, p(0), now + REFUSED_KEPT);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn what_is_written_while_a_save_is_merged_is_saved_after_it() {
        let r = held_rig("merge-late");
        r.w.keep_copies(true);
        let p = RelPath::new("f").unwrap();
        let text = |first: &str, mid: &str, last: &str| {
            format!("{first}\nb\nc\nd\n{mid}\nf\ng\nh\n{last}\n").into_bytes()
        };
        let (base, ours) = (text("a", "e", "i"), text("A", "e", "i"));
        let (theirs, merged) = (text("a", "e", "I"), text("A", "e", "I"));
        let (late, all) = (text("A", "E", "i"), text("A", "E", "I"));
        let (id, fd) = open_edit(&r, &p, &base, &ours);
        let conflict = |b: &[u8]| {
            Ok(Reply::Conflict {
                current: Some(meta(ver(b))),
                inline: Some(Bytes(b.to_vec())),
            })
        };
        let done = |b: &[u8]| Ok(Reply::Done { meta: meta(ver(b)) });
        let kept = |own: &[u8], now: &[u8]| {
            Ok(Flushed::Committed {
                meta: meta(ver(now)),
                merged: true,
                anew: None,
                own: Some(ver(own)),
            })
        };
        std::thread::scope(|s| {
            let save = s.spawn(|| r.w.flush(id, true));
            until("the save", || sent(&r) == 1);
            overwrite(fd.as_fd(), &late).unwrap();
            r.script.hold.store(false, Ordering::SeqCst);
            lock(&r.script.replies).push_back(done(&merged));
            r.script.answer(conflict(&theirs));
            assert_eq!(save.join().unwrap(), kept(&ours, &merged));
        });
        assert_eq!(staged(&fd), late, "what its programs wrote");
        assert!(r.cache.contains(&ver(&ours).hash));

        let replies = [conflict(&merged), done(&all)];
        lock(&r.script.replies).extend(replies);
        assert_eq!(r.w.flush(id, false), kept(&late, &all));
        let ops = lock(&r.script.ops);
        assert!(matches!(&ops[3], Op::Commit { new, .. } if *new == ver(&all)));
    }

    fn lines(first: &str, mid: &str, last: &str, many: usize) -> Vec<u8> {
        let all = (0..many).map(|i| match i {
            0 => first.to_owned(),
            _ if i == many / 2 => mid.to_owned(),
            _ if i == many - 1 => last.to_owned(),
            _ => format!("line {i}"),
        });
        all.map(|l| l + "\n").collect::<String>().into_bytes()
    }

    fn conflict_with(b: &[u8]) -> Result<Reply, RpcError> {
        Ok(Reply::Conflict {
            current: Some(meta(ver(b))),
            inline: Some(Bytes(b.to_vec())),
        })
    }

    fn taken(b: &[u8]) -> Result<Reply, RpcError> {
        Ok(Reply::Done { meta: meta(ver(b)) })
    }

    // the host has another version, which is fetched, and gives it when asked
    fn conflict_far(b: &[u8]) -> [Result<Reply, RpcError>; 2] {
        let current = Some(meta(ver(b)));
        let body = Body::Inline(Bytes(b.to_vec()));
        let blob = Reply::Blob {
            meta: meta(ver(b)),
            body,
        };
        let inline = None;
        [Ok(Reply::Conflict { current, inline }), Ok(blob)]
    }

    // a line in the middle is written while the save of the first one is under way, and somebody else changed the last
    #[test]
    fn nothing_written_during_a_merge_is_lost() {
        let all = [9, 9000].map(|many| [false, true].map(|keeps| (many, keeps)));
        for ((many, keeps), at) in all.into_iter().flatten().flat_map(|c| [(c, 0), (c, 1)]) {
            let r = rig("merge-meanwhile");
            r.w.keep_copies(keeps);
            let p = RelPath::new("f").unwrap();
            let of = |first, mid, last| lines(first, mid, last, many);
            let (base, theirs) = (of("a", "b", "c"), of("a", "b", "C"));
            let (id, fd) = open_edit(&r, &p, &base, &of("A", "b", "c"));
            written_as(&r, at, &fd, of("A", "BBBB", "c"));
            let all = of("A", "BBBB", "C");
            // what the host is sent of the merges is what it answers with
            lock(&r.script.replies).extend(conflict_far(&theirs));
            lock(&r.script.replies).push_back(taken(&all));
            assert!(r.w.flush(id, true).is_ok());
            assert_eq!(saved_after(&r, id, &of("A", "b", "C"), &all), ver(&all));
            assert_eq!(r.w.flush(id, false), Ok(Flushed::Clean));
        }
    }

    // the same for one that is renamed over the file as an editor does
    #[test]
    fn nothing_written_while_a_rename_is_merged_is_lost() {
        let all = [9, 9000].map(|many| [false, true].map(|keeps| (many, keeps)));
        let when = |c| [(c, 0), (c, 1), (c, 2)];
        for ((many, keeps), at) in all.into_iter().flatten().flat_map(when) {
            let r = rig("rename-meanwhile");
            r.w.keep_copies(keeps);
            let (p, to) = (RelPath::new("f.tmp").unwrap(), RelPath::new("f").unwrap());
            let of = |first, mid, last| lines(first, mid, last, many);
            let (base, theirs) = (of("a", "b", "c"), of("a", "b", "C"));
            r.cache.insert_bytes(&ver(&base).hash, &base, None).unwrap();
            let (id, fd) = open_new(&r, &p, &of("A", "b", "c"));
            let late = of("A", "BBBB", "c");
            written_as(&r, at, &fd, late.clone());
            let all = of("A", "BBBB", "C");
            lock(&r.script.replies).extend(conflict_far(&theirs));
            lock(&r.script.replies).push_back(taken(&all));
            let out = r.w.rename(RenameReq {
                from: &p,
                to: &to,
                from_expect: Expect::Absent,
                to_expect: Expect::Is(ver(&base)),
                staging: Some(id),
                local: None,
                discard: false,
                meta: None,
                over: None,
                inside: None,
                made: &[],
            });
            assert!(out.unwrap().merged);
            let holds = staged(&fd);
            assert!(
                holds == late || !keeps && holds == all,
                "{many} {keeps} {at}"
            );
            assert_eq!(saved_after(&r, id, &of("A", "b", "C"), &all), ver(&all));
            assert_eq!(r.w.flush(id, false), Ok(Flushed::Clean));
        }
    }

    // written into the copy as the request of this number goes out
    fn written_as(r: &Rig, at: usize, fd: &Arc<OwnedFd>, late: Vec<u8>) {
        let copy = fd.clone();
        let mut then = lock(&r.script.meanwhile);
        then.extend((0..at).map(|_| Box::new(|| ()) as Meanwhile));
        then.push_back(Box::new(move || overwrite(copy.as_fd(), &late).unwrap()));
    }

    // what the host has once the copy is saved again, if that was still to be done
    fn saved_after(r: &Rig, id: u32, merged: &[u8], all: &[u8]) -> Version {
        let sent = || match lock(&r.script.ops).last() {
            Some(Op::Commit { new, .. }) => *new,
            Some(Op::Rename { body: Some(b), .. }) => b.0,
            o => panic!("unexpected {o:?}"),
        };
        if sent() != ver(all) {
            assert_eq!(sent(), ver(merged));
            lock(&r.script.replies).extend([conflict_with(merged), taken(all)]);
            assert!(r.w.flush(id, false).is_ok());
        }
        sent()
    }

    #[test]
    fn a_queued_merge_that_fails_is_made_again_from_the_same_base() {
        for keeps in [false, true] {
            let r = held_rig("requeue-fails");
            r.w.keep_copies(keeps);
            let p = RelPath::new("f").unwrap();
            let of = |first, last| lines(first, "b", last, 9);
            let (base, ours, theirs) = (of("a", "c"), of("A", "c"), of("a", "C"));
            let merged = of("A", "C");
            let (id, _fd) = open_new(&r, &p, &ours);
            assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(&ours))));
            until("the commit in the pipe", || sent(&r) == 1);
            r.cache.insert_bytes(&ver(&base).hash, &base, None).unwrap();
            {
                let e = r.w.entry(id).unwrap();
                let mut st = lock(&e);
                let p = st.pending.as_mut().unwrap();
                (p.base, p.was) = (Expect::Is(ver(&base)), Expect::Is(ver(&base)));
            }
            r.script.answer(conflict_with(&theirs));
            assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(&merged))));
            until("the merge in the pipe", || sent(&r) == 2);
            r.script.answer(Err(RpcError::Wire(WireErr::Io)));
            assert_eq!(r.w.flush(id, false), Err(Refusal::err(libc::EIO)));

            r.script.hold.store(false, Ordering::SeqCst);
            // the copy that took the merge in goes over what that was made with
            let replies = match keeps {
                true => vec![conflict_with(&theirs), taken(&merged)],
                false => vec![taken(&merged)],
            };
            lock(&r.script.replies).extend(replies);
            let out = r.w.flush(id, false);
            assert!(
                matches!(out, Ok(Flushed::Committed { .. })),
                "{keeps}: {out:?}"
            );
            assert!(lock(&r.script.replies).is_empty());
        }
    }

    #[test]
    fn only_an_answer_that_settles_a_save_overtakes_what_the_host_said_before() {
        let of = |first, last| lines(first, "b", last, 9);
        let theirs = || conflict_with(&of("a", "C"));
        let failed = || Err(RpcError::Wire(WireErr::Io));
        let ends = [
            (vec![taken(&of("A", "c"))], true),
            (vec![theirs(), taken(&of("A", "C"))], true),
            // the same line, which is refused
            (vec![conflict_with(&of("X", "c"))], true),
            (vec![failed()], false),
            (vec![theirs(), failed()], false),
        ];
        for (n, (replies, settles)) in ends.into_iter().enumerate() {
            let r = rig("settles");
            let p = RelPath::new("f").unwrap();
            let (id, _fd) = open_edit(&r, &p, &of("a", "c"), &of("A", "c"));
            r.w.bind(id, 7);
            lock(&r.script.replies).extend(replies);
            let out = r.w.flush(id, false);
            assert!(lock(&r.script.replies).is_empty(), "{n}: {out:?}");
            assert_eq!(r.w.take_heard(7).is_some(), settles, "{n}: {out:?}");
        }
    }

    // the copy that is left as it was knows nothing of the merge, and the host has that
    #[test]
    fn a_line_changed_again_after_its_merge_landed_unheard_is_not_refused() {
        changed_after_its_merge(false);
    }

    // nor is what that was merged with lost, when what was merged had landed unheard as well
    #[test]
    fn a_line_changed_again_after_two_saves_were_lost_leaves_the_others_as_they_are() {
        changed_after_its_merge(true);
    }

    fn changed_after_its_merge(both: bool) {
        let r = held_rig("merge-unheard");
        r.w.keep_copies(true);
        let p = RelPath::new("f").unwrap();
        let of = |first, last| lines(first, "b", last, 9);
        let (id, fd) = open_edit(&r, &p, &of("a", "c"), &of("A", "c"));
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.flush(id, true));
            until("the save", || sent(&r) == 1);
            r.script.answer(conflict_with(&of("a", "C")));
            until("the merge", || sent(&r) == 2);
            // the link drops, and once more after that was sent again
            let drops = || {
                r.script.answer(Err(RpcError::Closed));
                let next = r.script.clone() as Arc<dyn Remote>;
                r.cache.remote().set(Some(next));
            };
            drops();
            until("the merge again", || sent(&r) == 3);
            drops();
            assert!(h.join().unwrap().is_err());
        });
        // what became of it is asked behind it
        until("the question", || sent(&r) == 4);
        r.script.answer(is_gone());
        r.script.hold.store(false, Ordering::SeqCst);
        assert_eq!(staged(&fd), of("A", "c"));
        overwrite(fd.as_fd(), &of("AA", "c")).unwrap();
        if both {
            let over = Expect::Is(ver(&of("a", "c")));
            r.w.note_unheard(&p, ver(&of("A", "c")), Some(over));
        }
        for there in [of("A", "C"), of("a", "C")] {
            let e = r.w.entry(id).unwrap();
            let was = lock(&e).base;
            lock(&r.script.replies).extend([conflict_with(&there), taken(&of("AA", "C"))]);
            let out = r.w.flush(id, false);
            assert!(matches!(out, Ok(Flushed::Committed { .. })), "{out:?}");
            let Some(Op::Commit { new, .. }) = lock(&r.script.ops).last().cloned() else {
                panic!("nothing sent");
            };
            assert_eq!(new, ver(&of("AA", "C")));
            let mut st = lock(&e);
            (st.base, st.synced) = (was, None);
        }
    }

    // the tree has it as saved already, so it is told what the host has instead
    #[test]
    fn a_queued_save_the_host_failed_is_not_what_the_file_is_shown_as() {
        let r = held_rig("queued-fails");
        let p = RelPath::new("f").unwrap();
        let (landed, ours) = (b"landed\n", b"ours\n");
        let (id, _fd) = open_new(&r, &p, ours);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(ours))));
        until("the commit in the pipe", || sent(&r) == 1);
        {
            let e = r.w.entry(id).unwrap();
            let mut st = lock(&e);
            let p = st.pending.as_mut().unwrap();
            (p.base, p.was) = (Expect::Is(ver(landed)), Expect::Is(ver(landed)));
        }
        r.script.hold.store(false, Ordering::SeqCst);
        let there = Reply::Blob {
            meta: meta(ver(landed)),
            body: Body::Empty,
        };
        lock(&r.script.replies).extend([Err(RpcError::Wire(WireErr::Io)), Ok(there)]);
        r.script.answer(Err(RpcError::Wire(WireErr::Io)));
        assert_eq!(r.w.flush(id, false), Err(Refusal::err(libc::EIO)));
        let out = r.w.release(id).unwrap().unwrap_err();
        let now = out.current.as_ref().and_then(Meta::version);
        assert_eq!((out.refused, now), (true, Some(ver(landed))));
    }

    // a queued save that somebody else's changes were merged into is not what the copy holds
    #[test]
    fn a_merge_that_waits_in_the_queue_leaves_the_copy_as_it_was_closed() {
        let r = held_rig("requeue-keeps");
        r.w.keep_copies(true);
        let p = RelPath::new("f").unwrap();
        let of = |first, mid, last| lines(first, mid, last, 9);
        let (base, ours, theirs) = (of("a", "b", "c"), of("A", "b", "c"), of("a", "b", "C"));
        let (merged, late, all) = (of("A", "b", "C"), of("A", "B", "c"), of("A", "B", "C"));
        let (id, fd) = open_new(&r, &p, &ours);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(&ours))));
        until("the commit in the pipe", || sent(&r) == 1);
        // an earlier send of it landed
        r.cache.insert_bytes(&ver(&base).hash, &base, None).unwrap();
        let e = r.w.entry(id).unwrap();
        lock(&e).pending.as_mut().unwrap().base = Expect::Is(ver(&base));
        r.script.answer(conflict_with(&theirs));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(&merged))));
        until("the merge in the pipe", || sent(&r) == 2);
        assert_eq!(staged(&fd), ours);
        assert!(r.w.mixed(id));

        // what is written then goes into it, and a rename waits for the answer
        overwrite(fd.as_fd(), &late).unwrap();
        {
            let mut st = lock(&e);
            let p = st.pending.take().unwrap();
            let snap = r.cache.snapshot(st.fd.as_fd()).unwrap();
            let both = r.w.merge_again(&p, snap).unwrap();
            assert_eq!(both.1, ver(&all));
            st.pending = Some(p);
        }
        let to = RelPath::new("g").unwrap();
        let rename = r.w.rename(RenameReq {
            from: &p,
            to: &to,
            from_expect: Expect::Is(ver(&merged)),
            to_expect: Expect::Absent,
            staging: Some(id),
            local: None,
            discard: false,
            meta: None,
            over: None,
            inside: None,
            made: &[],
        });
        assert_eq!(rename.map(|_| ()), Err(Refusal::err(libc::EAGAIN)));

        r.script.hold.store(false, Ordering::SeqCst);
        lock(&r.script.replies).extend([conflict_with(&merged), taken(&all)]);
        r.script.answer(taken(&merged));
        let out = r.w.flush(id, false).unwrap();
        let Flushed::Committed { own, meta: m, .. } = out else {
            panic!("unexpected {out:?}");
        };
        assert_eq!((own, m.version()), (Some(ver(&late)), Some(ver(&all))));
        assert_eq!(staged(&fd), late);
    }

    #[test]
    fn a_mode_a_merged_rename_still_owed_is_set_on_the_merge() {
        for keeps in [false, true] {
            let r = rig("rename-owes");
            r.w.keep_copies(keeps);
            let (p, to) = (RelPath::new("f.tmp").unwrap(), RelPath::new("f").unwrap());
            let of = |first, last| lines(first, "b", last, 9);
            let (base, ours, theirs) = (of("a", "c"), of("A", "c"), of("a", "C"));
            let merged = of("A", "C");
            r.cache.insert_bytes(&ver(&base).hash, &base, None).unwrap();
            let (id, fd) = open_new(&r, &p, &ours);
            let e = r.w.entry(id).unwrap();
            lock(&e).want_perm = Some(0o600);
            let answers = [conflict_with(&theirs), taken(&merged), taken(&merged)];
            lock(&r.script.replies).extend(answers);
            let out = r.w.rename(RenameReq {
                from: &p,
                to: &to,
                from_expect: Expect::Absent,
                to_expect: Expect::Is(ver(&base)),
                staging: Some(id),
                local: None,
                discard: false,
                meta: None,
                over: None,
                inside: None,
                made: &[],
            });
            assert!(out.unwrap().merged);
            let ops = lock(&r.script.ops);
            let set = ops.last().unwrap();
            assert!(
                matches!(set, Op::SetAttr { expect, .. } if *expect == Expect::Is(ver(&merged))),
                "{set:?}"
            );
            assert_eq!(staged(&fd), if keeps { ours } else { merged });
        }
    }

    #[test]
    fn conflict_merges_and_recommits_on_the_new_base() {
        let r = rig("merge");
        let p = RelPath::new("src/lib.rs").unwrap();
        let (base, ours, theirs) = (
            b"one\ntwo\nthree\nfour\n",
            b"ONE\ntwo\nthree\nfour\n",
            b"one\ntwo\nthree\nFOUR\n",
        );
        let merged = b"ONE\ntwo\nthree\nFOUR\n";
        let (id, fd) = open_edit(&r, &p, base, ours);
        let (vb, vt, vm) = (ver(base), ver(theirs), ver(merged));
        lock(&r.script.replies).push_back(Ok(Reply::Conflict {
            current: Some(meta(vt)),
            inline: Some(Bytes(theirs.to_vec())),
        }));
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(vm) }));

        assert_eq!(
            r.w.flush(id, false),
            Ok(Flushed::Committed {
                own: None,
                meta: meta(vm),
                merged: true,
                anew: None
            })
        );
        {
            let ops = lock(&r.script.ops);
            assert_eq!(ops.len(), 2);
            match &ops[0] {
                Op::Commit { base, new, .. } => {
                    assert_eq!((*base, *new), (Expect::Is(vb), ver(ours)))
                }
                o => panic!("unexpected {o:?}"),
            }
            match &ops[1] {
                Op::Commit {
                    base, new, body, ..
                } => {
                    assert_eq!((*base, *new), (Expect::Is(vt), vm));
                    assert_eq!(*body, Body::Inline(Bytes(merged.to_vec())));
                }
                o => panic!("unexpected {o:?}"),
            }
        }
        assert_eq!(staged(&fd), merged);
        assert!(r.cache.contains(&vm.hash) && r.cache.contains(&vt.hash));
        assert_eq!(
            *lock(&r.notes),
            vec![Notice {
                kind: NoticeKind::Merged,
                path: p.clone()
            }]
        );
        assert_eq!(r.w.release(id), None);
        assert_eq!(lock(&r.script.ops).len(), 2);
        assert_eq!(files(&r.d.0.join("tmp")), 0);
    }

    #[test]
    fn unmergeable_conflict_is_refused_and_leaves_nothing() {
        let r = rig("refuse");
        let p = RelPath::new("notes.txt").unwrap();
        let (base, ours, theirs) = (
            b"one\ntwo\nthree\n",
            b"one\nours\nthree\n",
            b"one\ntheirs\nthree\n",
        );
        let (id, fd) = open_edit(&r, &p, base, ours);
        let vt = ver(theirs);
        lock(&r.script.replies).push_back(Ok(Reply::Conflict {
            current: Some(meta(vt)),
            inline: Some(Bytes(theirs.to_vec())),
        }));

        assert_eq!(
            r.w.flush(id, false),
            Err(Refusal {
                own: None,
                errno: libc::ECANCELED,
                refused: true,
                current: Some(meta(vt)),
                over: None,
            })
        );
        assert_eq!(lock(&r.script.ops).len(), 1);
        assert_eq!(
            *lock(&r.notes),
            vec![Notice {
                kind: NoticeKind::Refused,
                path: p.clone()
            }]
        );
        assert!(r.cache.contains(&vt.hash));
        assert!(!r.cache.contains(&ver(ours).hash));
        assert_eq!(staged(&fd), theirs);
        assert_eq!(files(&r.d.0.join("tmp")), 0);
        assert_eq!(files(&r.d.0.join("blobs")), 2);

        assert_eq!(
            r.w.flush(id, false).map_err(|e| e.errno),
            Err(libc::ECANCELED)
        );
        assert_eq!(r.w.release(id), None);
        assert_eq!(lock(&r.script.ops).len(), 1);
        assert_eq!(
            *lock(&r.notes),
            vec![Notice {
                kind: NoticeKind::Refused,
                path: p
            }]
        );
        assert_eq!(files(&r.d.0.join("tmp")), 0);
        assert_eq!(files(&r.d.0.join("blobs")), 2);
    }

    #[test]
    fn repeated_conflicts_stop_at_the_retry_bound() {
        let r = rig("bound");
        let p = RelPath::new("a.txt").unwrap();
        let (id, _fd) = open_edit(
            &r,
            &p,
            b"a\nb\nc\nd\ne\nf\ng\nh\ni\n",
            b"A\nb\nc\nd\ne\nf\ng\nh\ni\n",
        );
        let rounds: [&[u8]; 4] = [
            b"a\nb\nc\nd\ne\nf\ng\nh\nI\n",
            b"a\nb\nc\nd\ne\nf\nG\nh\nI\n",
            b"a\nb\nc\nd\nE\nf\nG\nh\nI\n",
            b"a\nb\nC\nd\nE\nf\nG\nh\nI\n",
        ];
        for t in rounds {
            lock(&r.script.replies).push_back(Ok(Reply::Conflict {
                current: Some(meta(ver(t))),
                inline: Some(Bytes(t.to_vec())),
            }));
        }
        let e = r.w.flush(id, false).unwrap_err();
        assert!(e.refused && e.errno == libc::ECANCELED);
        assert_eq!(lock(&r.script.ops).len(), MERGE_TRIES as usize + 1);
        assert_eq!(files(&r.d.0.join("tmp")), 0);
    }

    // a rename that took a pipelined create's answer must not leave the last release waiting out its deadline
    #[test]
    fn ready_sees_an_answer_already_taken() {
        let c = Cell::default();
        c.put(Err(RpcError::Closed));
        assert!(c.wait(Instant::now()).is_some());
        let t = Instant::now();
        c.ready(t + Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    // busy means the host caught its own writer mid-flight and changed nothing: the save goes again
    #[test]
    fn busy_commit_is_sent_again_not_surfaced() {
        let r = rig("busy");
        let p = RelPath::new("busy.txt").unwrap();
        let (base, ours) = (b"one\ntwo\n", b"ONE\ntwo\n");
        let (id, _fd) = open_edit(&r, &p, base, ours);
        let (vb, vo) = (ver(base), ver(ours));
        for _ in 0..2 {
            lock(&r.script.replies).push_back(Err(RpcError::Wire(WireErr::Busy)));
        }
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(vo) }));
        assert_eq!(
            r.w.flush(id, false),
            Ok(Flushed::Committed {
                own: None,
                meta: meta(vo),
                merged: false,
                anew: None
            })
        );
        let ops = lock(&r.script.ops);
        assert_eq!(ops.len(), 3);
        for op in ops.iter() {
            match op {
                Op::Commit { base: b, new, .. } => assert_eq!((*b, *new), (Expect::Is(vb), vo)),
                o => panic!("unexpected {o:?}"),
            }
        }
    }

    // the pipelined create of a new file is replayed the same way once its busy answer arrives
    #[test]
    fn busy_pipelined_create_is_sent_again() {
        let r = rig("busynew");
        let p = RelPath::new("new.txt").unwrap();
        let (id, fd) =
            r.w.open_for_write(OpenW {
                path: &p,
                base: None,
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            })
            .unwrap();
        let body = b"fresh\n";
        overwrite(fd.as_fd(), body).unwrap();
        let v = ver(body);
        lock(&r.script.replies).push_back(Err(RpcError::Wire(WireErr::Busy)));
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(v) }));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        assert_eq!(
            r.w.release(id),
            Some(Ok(Flushed::Committed {
                own: None,
                meta: meta(v),
                merged: false,
                anew: None
            }))
        );
        let ops = lock(&r.script.ops);
        assert_eq!(ops.len(), 2);
        assert!(ops.iter().all(|o| matches!(o, Op::Commit {
            base: Expect::Absent,
            new,
            ..
        } if *new == v)));
    }

    fn held_truncate(r: &Rig, p: &RelPath, base: &[u8]) -> u32 {
        let vb = ver(base);
        r.cache.insert_bytes(&vb.hash, base, Some(p)).unwrap();
        let (id, fd) =
            r.w.open_for_write(OpenW {
                path: p,
                base: Some(vb),
                perm: 0o644,
                trunc: true,
                staging: None,
                over: None,
            })
            .unwrap();
        r.w.defer(id);
        assert!(staged(&fd).is_empty());
        id
    }

    #[test]
    fn held_truncate_folds_into_the_next_write() {
        let r = rig("hold");
        let p = RelPath::new("out.txt").unwrap();
        let base = b"old\ncontent\n";
        let id = held_truncate(&r, &p, base);
        let (again, fd) =
            r.w.open_for_write(OpenW {
                path: &p,
                base: Some(ver(base)),
                perm: 0o644,
                trunc: false,
                staging: Some(id),
                over: None,
            })
            .unwrap();
        assert_eq!(again, id);
        overwrite(fd.as_fd(), b"new\n").unwrap();
        let vn = ver(b"new\n");
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(vn) }));
        assert_eq!(
            r.w.flush(id, false),
            Ok(Flushed::Committed {
                own: None,
                meta: meta(vn),
                merged: false,
                anew: None
            })
        );
        assert_eq!(r.w.end_deferred(id), None);
        assert_eq!(r.w.release(id), None);
        assert!(r.w.staging_fd(id).is_none());
        let ops = lock(&r.script.ops);
        assert_eq!(ops.len(), 1, "the truncate and the write are one commit");
        match &ops[0] {
            Op::Commit { base: b, new, .. } => assert_eq!((*b, *new), (Expect::Is(ver(base)), vn)),
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn held_truncate_alone_commits_empty_and_cancel_sends_nothing() {
        let r = rig("hold-alone");
        let p = RelPath::new("log.txt").unwrap();
        let id = held_truncate(&r, &p, b"some lines\n");
        let ve = ver(b"");
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(ve) }));
        assert_eq!(
            r.w.end_deferred(id),
            Some(Ok(Flushed::Committed {
                own: None,
                meta: meta(ve),
                merged: false,
                anew: None
            }))
        );
        assert!(r.w.staging_fd(id).is_none());
        match &lock(&r.script.ops)[..] {
            [Op::Commit { new, body, .. }] => assert_eq!((*new, body), (ve, &Body::Empty)),
            o => panic!("unexpected {o:?}"),
        }

        let q = RelPath::new("gone.txt").unwrap();
        let id = held_truncate(&r, &q, b"x\n");
        r.w.cancel_deferred(id);
        assert!(r.w.staging_fd(id).is_none());
        assert_eq!(r.w.end_deferred(id), None);
        assert_eq!(lock(&r.script.ops).len(), 1);
    }

    #[test]
    fn large_commit_reads_the_staging_file_in_place() {
        let r = rig("in-place");
        let p = RelPath::new("big.bin").unwrap();
        let base: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let ours: Vec<u8> = (0..300_000u32).map(|i| (i % 241) as u8).collect();
        let (id, fd) = open_edit(&r, &p, &base, &ours);
        let vo = ver(&ours);
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(vo) }));
        assert_eq!(
            r.w.flush(id, false),
            Ok(Flushed::Committed {
                own: None,
                meta: meta(vo),
                merged: false,
                anew: None
            })
        );
        match &lock(&r.script.ops)[..] {
            [Op::Commit { new, body, .. }] => {
                assert_eq!((*new, body), (vo, &Body::Stream { len: vo.size }))
            }
            o => panic!("unexpected {o:?}"),
        }
        assert_eq!(files(&r.d.0.join("tmp")), 0, "no snapshot copy was made");
        assert!(!r.cache.contains(&vo.hash));
        assert_eq!(r.w.release(id), None);
        assert!(
            r.cache.contains(&vo.hash),
            "the released staging file became the blob"
        );
        let b = r.cache.get(&vo.hash).unwrap();
        assert_eq!(b.read_all(1 << 20).unwrap(), ours);
        assert_eq!(staged(&fd), ours);
        assert_eq!(lock(&r.script.ops).len(), 1);
    }

    #[test]
    fn resolve_decisions() {
        fn s(b: &[u8]) -> Option<&[u8]> {
            Some(b)
        }
        assert_eq!(
            resolve(s(b"a\nb\nc\n"), s(b"A\nb\nc\n"), s(b"a\nb\nC\n")),
            Resolve::Merged(b"A\nb\nC\n".to_vec())
        );
        assert_eq!(resolve(s(b"a\n"), s(b"b\n"), s(b"c\n")), Resolve::Refuse);
        assert_eq!(resolve(s(b"a\0"), s(b"b\0"), s(b"a\0")), Resolve::Refuse);
        assert_eq!(resolve(None, s(b"x\n"), s(b"y\n")), Resolve::Refuse);
        assert_eq!(resolve(s(b""), s(b"x\n"), None), Resolve::Refuse);
    }

    fn pending_meta(size: u64) -> Meta {
        Meta {
            hash: None,
            size,
            ..meta(ver(b""))
        }
    }

    fn tree_with(m: Meta, host_ver: Seq) -> (GTree, NodeId) {
        let mut t = GTree::new();
        t.set_version(9, 1);
        let p = RelPath::new("a.rs").unwrap();
        let up = Change::Upsert {
            path: p.clone(),
            meta: m,
            ver: host_ver,
        };
        t.apply(&up, &mut Vec::new());
        let id = t.resolve(&p).unwrap();
        (t, id)
    }

    #[test]
    fn dest_expect_holds_a_pending_file_to_its_host_entry() {
        let (t, id) = tree_with(pending_meta(7), 5);
        let key = VerKey {
            index: 9,
            ver: 5,
            size: 7,
        };
        assert_eq!(dest_expect(t.get(id), 9), Expect::Ver(key));
        assert_eq!(node_expect(t.get(id).unwrap(), 9), Expect::Ver(key));
    }

    #[test]
    fn dest_expect_prefers_the_version_last_served_over_a_pending_one() {
        let (mut t, id) = tree_with(pending_meta(7), 5);
        let served = ver(b"served");
        t.get_mut(id).unwrap().read_ver = Some(served);
        assert_eq!(dest_expect(t.get(id), 9), Expect::Is(served));
    }

    #[test]
    fn dest_expect_keeps_its_meaning_for_known_and_absent_nodes() {
        let v = ver(b"known");
        let (mut t, id) = tree_with(meta(v), 5);
        assert_eq!(dest_expect(t.get(id), 9), Expect::Is(v));
        assert_eq!(dest_expect(None, 9), Expect::Absent);
        t.get_mut(id).unwrap().vis = Vis::PendingDelete;
        assert_eq!(dest_expect(t.get(id), 9), Expect::Absent);
        let (t, id) = tree_with(
            Meta {
                kind: Kind::Dir,
                hash: None,
                ..meta(v)
            },
            5,
        );
        assert_eq!(dest_expect(t.get(id), 9), Expect::Dir);
    }

    #[test]
    fn a_file_only_this_guest_has_is_not_held_to_a_host_version() {
        let (t, id) = tree_with(pending_meta(0), 0);
        assert_eq!(dest_expect(t.get(id), 9), Expect::Any);
    }

    #[test]
    fn simple_mutations_reach_the_host_in_call_order() {
        let r = rig("order");
        let d = RelPath::new("d").unwrap();
        let l = RelPath::new("l").unwrap();
        let f = RelPath::new("f").unwrap();
        for _ in 0..4 {
            lock(&r.script.replies).push_back(Ok(Reply::Done {
                meta: meta(ver(b"")),
            }));
        }
        r.w.mkdir(&d, 0o755).unwrap();
        r.w.symlink(&l, &LinkTarget::new("d").unwrap()).unwrap();
        let v = Expect::Is(ver(b""));
        r.w.setattr(&f, v, None, Some(0o600), None).unwrap();
        r.w.remove(&f, v, None).unwrap();
        match &lock(&r.script.ops)[..] {
            [
                Op::Mk {
                    what: Mk::Dir { .. },
                    ..
                },
                Op::Mk {
                    what: Mk::Symlink { .. },
                    ..
                },
                Op::SetAttr { .. },
                Op::Remove { .. },
            ] => {}
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn a_busy_mutation_is_sent_again_before_the_next_one() {
        let r = rig("busy-mk");
        let d = RelPath::new("d").unwrap();
        let f = RelPath::new("f").unwrap();
        lock(&r.script.replies).push_back(Err(RpcError::Wire(WireErr::Busy)));
        for _ in 0..2 {
            lock(&r.script.replies).push_back(Ok(Reply::Done {
                meta: meta(ver(b"")),
            }));
        }
        r.w.mkdir(&d, 0o755).unwrap();
        r.w.remove(&f, Expect::Is(ver(b"")), None).unwrap();
        match &lock(&r.script.ops)[..] {
            [Op::Mk { .. }, Op::Mk { .. }, Op::Remove { .. }] => {}
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn a_link_is_asked_about_before_it_is_deleted_or_replaced() {
        let l = RelPath::new("l").unwrap();
        let link = |to: &str| Meta {
            kind: Kind::Symlink,
            hash: None,
            link: Some(LinkTarget::new(to).unwrap()),
            ..meta(ver(b""))
        };
        let has = |m: Meta| {
            Ok(Reply::Conflict {
                current: Some(m),
                inline: None,
            })
        };
        // whether what the host has there is still what is shown here
        for (there, same) in [
            (link("t"), true),
            (link("other"), false),
            (meta(ver(b"theirs")), false),
        ] {
            for replaced in [false, true] {
                let r = rig("link-asked");
                let done = Ok(Reply::Done { meta: link("t") });
                lock(&r.script.replies).extend([has(there.clone()), done]);
                let shown = link("t");
                let ok = if replaced {
                    let f = RelPath::new("f").unwrap();
                    r.w.rename(RenameReq {
                        from: &f,
                        to: &l,
                        from_expect: Expect::Is(ver(b"f")),
                        to_expect: Expect::Any,
                        staging: None,
                        local: None,
                        discard: false,
                        meta: None,
                        over: Some(&shown),
                        inside: None,
                        made: &[],
                    })
                    .is_ok()
                } else {
                    r.w.remove(&l, Expect::Any, Some(&shown)).is_ok()
                };
                assert_eq!(ok, same);
                let ops = lock(&r.script.ops);
                let first = matches!(&ops[0], Op::Remove { path, expect: NOTHING } if *path == l);
                assert!(first, "{ops:?}");
                let blind = |op: &Op| {
                    matches!(
                        op,
                        Op::Remove {
                            expect: Expect::Any,
                            ..
                        } | Op::Rename {
                            to_expect: Expect::Any,
                            ..
                        }
                    )
                };
                assert_eq!(ops.iter().any(blind), same, "{ops:?}");
            }
        }
    }

    fn link_meta(to: &str) -> Meta {
        Meta {
            kind: Kind::Symlink,
            hash: None,
            link: Some(LinkTarget::new(to).unwrap()),
            ..meta(ver(b""))
        }
    }

    fn conflict(m: Meta) -> Result<Reply, RpcError> {
        Ok(Reply::Conflict {
            current: Some(m),
            inline: None,
        })
    }

    // the next connection, once the host is lost with what it was asked last
    fn next_link(r: &Rig, last: &Script) -> Arc<Script> {
        let next = Arc::new(Script::default());
        next.hold.store(true, Ordering::SeqCst);
        let slot = r.cache.remote();
        slot.set(Some(next.clone() as Arc<dyn Remote>));
        last.answer(Err(RpcError::Closed));
        until("it again", || lock(&next.ops).len() == 1);
        next
    }

    fn move_link<'a>(
        from: &'a RelPath,
        to: &'a RelPath,
        ends: [Option<&'a Meta>; 2],
    ) -> RenameReq<'a> {
        RenameReq {
            from,
            to,
            from_expect: Expect::Any,
            to_expect: ends[1].map_or(Expect::Absent, |_| Expect::Any),
            staging: None,
            local: None,
            discard: false,
            meta: ends[0],
            over: ends[1],
            inside: None,
            made: &[],
        }
    }

    #[test]
    fn what_the_host_said_of_a_link_counts_on_that_connection_only() {
        let (l, m) = (RelPath::new("l").unwrap(), RelPath::new("m").unwrap());
        let (from, to) = (link_meta("one"), link_meta("two"));
        let asks =
            |op: &Op, p: &RelPath| matches!(op, Op::Remove { path, expect: NOTHING } if path == p);
        let r = held_rig("link-two-ends");
        std::thread::scope(|s| {
            let mv = s.spawn(|| r.w.rename(move_link(&l, &m, [Some(&from), Some(&to)])));
            until("the first end", || sent(&r) == 1);
            r.script.answer(conflict(from.clone()));
            until("the other end", || sent(&r) == 2);
            let next = next_link(&r, &r.script);
            for (n, m) in [&to, &from, &to].into_iter().enumerate() {
                until("a question", || lock(&next.ops).len() == n + 1);
                next.answer(conflict(m.clone()));
            }
            until("the rename", || lock(&next.ops).len() == 4);
            next.answer(Ok(Reply::Done { meta: from.clone() }));
            assert!(mv.join().unwrap().is_ok());
            let ops = lock(&next.ops);
            assert!(
                asks(&ops[0], &m) && asks(&ops[1], &l) && asks(&ops[2], &m),
                "{ops:?}"
            );
        });
        let r = held_rig("link-gone-between");
        std::thread::scope(|s| {
            let rm = s.spawn(|| r.w.remove(&l, Expect::Any, Some(&from)));
            until("the question", || sent(&r) == 1);
            r.script.answer(conflict(from.clone()));
            until("the delete", || sent(&r) == 2);
            // sent again it takes nothing, and what is there by now is somebody else's
            let next = next_link(&r, &r.script);
            let theirs = meta(ver(b"theirs"));
            for n in 1..=2 {
                until("a question", || lock(&next.ops).len() == n);
                assert!(asks(&lock(&next.ops)[n - 1], &l));
                next.answer(conflict(theirs.clone()));
            }
            assert_eq!(rm.join().unwrap().unwrap_err().current, Some(theirs));
        });
    }

    #[test]
    fn a_link_refused_for_one_like_it_is_not_sent_again() {
        let (l, m) = (RelPath::new("l").unwrap(), RelPath::new("m").unwrap());
        let r = rig("link-like-it");
        let link = link_meta("one");
        lock(&r.script.replies).extend([conflict(link.clone()), conflict(link.clone())]);
        let e =
            r.w.rename(move_link(&l, &m, [Some(&link), None]))
                .err()
                .unwrap();
        assert!(e.refused && sent(&r) == 2, "{e:?} after {}", sent(&r));
    }

    #[test]
    fn work_is_counted_in_while_somebody_looks_whether_a_creation_shows() {
        let r = rig("settled-count");
        let w = &r.w;
        std::thread::scope(|s| {
            let made = || {
                let (tx, rx) = crossbeam_channel::bounded(1);
                // as whoever holds the tree does, which is looked at here
                s.spawn(move || {
                    w.recheck();
                    let _ = tx.send(());
                });
                assert!(rx.recv_timeout(JOB_WAIT).is_ok(), "it waits for this");
                None
            };
            assert_eq!(w.await_settled(made), Ok(()));
        });
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn sent(r: &Rig) -> usize {
        lock(&r.script.ops).len()
    }

    fn held_rig(tag: &str) -> Rig {
        let r = rig(tag);
        r.script.hold.store(true, Ordering::SeqCst);
        r
    }

    // a new file the guest made: no host version, content written through the staging copy
    fn open_new(r: &Rig, p: &RelPath, body: &[u8]) -> (u32, Arc<OwnedFd>) {
        let (id, fd) =
            r.w.open_for_write(OpenW {
                path: p,
                base: None,
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            })
            .unwrap();
        overwrite(fd.as_fd(), body).unwrap();
        (id, fd)
    }

    fn done_for(v: Version) -> Result<Reply, RpcError> {
        Ok(Reply::Done { meta: meta(v) })
    }

    fn committed(v: Version) -> Option<Result<Flushed, Refusal>> {
        Some(Ok(Flushed::Committed {
            meta: meta(v),
            merged: false,
            anew: None,
            own: None,
        }))
    }

    const JOB_WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn sync_counts_parked_closes_and_deletes_and_only_files_the_host_lacks() {
        let r = held_rig("counts");
        let p = RelPath::new("new.txt").unwrap();
        let body = b"fresh\n";
        let (id, _fd) = open_new(&r, &p, body);
        let v = ver(body);
        assert!(r.w.is_dirty(id));
        assert_eq!(r.w.unanswered(), 0);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        until("the commit in the pipe", || sent(&r) == 1);
        assert!(r.w.is_dirty(id), "the host has not answered");

        assert_eq!(r.w.release_async(id, 7), None);
        assert!(!r.w.is_dirty(id), "a parked close counts as unanswered");
        let deletes = ["a", "b", "c"].map(|n| {
            r.w.reserve_delete(&RelPath::new(n).unwrap())
                .unwrap()
                .sent()
        });
        assert_eq!(r.w.unanswered(), 4);
        for key in deletes {
            r.w.delete_done(key);
        }
        assert_eq!(r.w.unanswered(), 1);

        let jobs = r.w.jobs();
        r.script.answer(done_for(v));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        assert_eq!(r.w.settle_parked(id), committed(v));
        assert_eq!(r.w.unanswered(), 0);

        let q = RelPath::new("open.txt").unwrap();
        let (open, fd) = open_new(&r, &q, body);
        assert_eq!(r.w.flush(open, false), Ok(Flushed::Sent(v)));
        until("the second commit in the pipe", || sent(&r) == 2);
        r.script.answer(done_for(v));
        assert!(r.w.flush(open, false).is_ok());
        assert!(!r.w.is_dirty(open), "a clean file that is still open");
        overwrite(fd.as_fd(), b"changed\n").unwrap();
        assert!(r.w.is_dirty(open));
    }

    #[test]
    fn closing_a_new_file_does_not_wait_for_the_host() {
        let r = held_rig("park");
        let p = RelPath::new("new.txt").unwrap();
        let body = b"fresh\n";
        let (id, _fd) = open_new(&r, &p, body);
        let v = ver(body);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        until("the commit in the pipe", || sent(&r) == 1);

        assert_eq!(r.w.release_async(id, 7), None);
        assert_eq!(lock(&r.script.held).len(), 1, "the host has not answered");
        assert!(
            r.w.staging_fd(id).is_some(),
            "the settler still needs the entry"
        );
        assert_eq!(r.w.parked_node(id), Some(7));
        assert!(!r.w.drain(Instant::now() + Duration::from_millis(20)));
        let jobs = r.w.jobs();
        assert!(jobs.try_recv().is_err());

        r.script.answer(done_for(v));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        assert_eq!(r.w.settle_parked(id), committed(v));
        assert!(r.w.staging_fd(id).is_none());
        assert!(r.cache.contains(&v.hash));
        assert!(r.w.drain(Instant::now()));
        assert_eq!(sent(&r), 1);
        assert!(lock(&r.notes).is_empty());
    }

    #[test]
    fn closing_an_empty_new_file_sends_its_commit_and_returns() {
        let r = held_rig("park-empty");
        let p = RelPath::new("touched").unwrap();
        let (id, _fd) = open_new(&r, &p, b"");
        let v = ver(b"");
        assert_eq!(r.w.release_async(id, 3), Some(Ok(Flushed::Sent(v))));
        until("the commit in the pipe", || sent(&r) == 1);
        assert_eq!(r.w.parked_node(id), Some(3));
        assert!(r.w.staging_fd(id).is_some());

        let jobs = r.w.jobs();
        r.script.answer(done_for(v));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        assert_eq!(r.w.settle_parked(id), committed(v));
        assert!(r.w.staging_fd(id).is_none());
        assert_eq!(sent(&r), 1);
    }

    #[test]
    fn a_late_conflict_that_cannot_merge_rolls_back_with_one_notice() {
        let r = held_rig("park-refuse");
        let p = RelPath::new("clash.txt").unwrap();
        let ours = b"mine\n";
        let theirs = b"th\0eirs";
        let (id, _fd) = open_new(&r, &p, ours);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(ours))));
        until("the commit in the pipe", || sent(&r) == 1);
        assert_eq!(r.w.release_async(id, 7), None);

        let (jobs, vt) = (r.w.jobs(), ver(theirs));
        r.script.answer(Ok(Reply::Conflict {
            current: Some(meta(vt)),
            inline: Some(Bytes(theirs.to_vec())),
        }));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        assert_eq!(
            r.w.settle_parked(id),
            Some(Err(Refusal {
                own: None,
                errno: libc::ECANCELED,
                refused: true,
                current: Some(meta(vt)),
                over: None,
            }))
        );
        assert_eq!(
            *lock(&r.notes),
            vec![Notice {
                kind: NoticeKind::Refused,
                path: p
            }]
        );
        assert!(r.w.staging_fd(id).is_none());
        assert!(!r.cache.contains(&ver(ours).hash));
        assert!(r.cache.contains(&vt.hash));
        assert!(r.w.drain(Instant::now()));
        assert_eq!(sent(&r), 1, "a refused create is not sent again");
        assert_eq!(r.w.settle_parked(id), None);
    }

    #[test]
    fn fsync_waits_for_the_host_after_a_new_file_closes() {
        let r = held_rig("park-fsync");
        let p = RelPath::new("synced.txt").unwrap();
        let body = b"fresh\n";
        let (id, _fd) = open_new(&r, &p, body);
        let v = ver(body);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        until("the commit in the pipe", || sent(&r) == 1);
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.flush(id, true));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished(), "fsync returned before the host answered");
            r.script.answer(done_for(v));
            assert_eq!(
                h.join().unwrap(),
                Ok(Flushed::Committed {
                    own: None,
                    meta: meta(v),
                    merged: false,
                    anew: None
                })
            );
        });
    }

    #[test]
    fn an_edit_of_an_existing_file_still_waits_at_close() {
        let r = held_rig("park-edit");
        let p = RelPath::new("lib.rs").unwrap();
        let (base, ours) = (b"one\ntwo\n", b"ONE\ntwo\n");
        let (id, _fd) = open_edit(&r, &p, base, ours);
        let vo = ver(ours);
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.release_async(id, 5));
            until("the commit in the pipe", || sent(&r) == 1);
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                !h.is_finished(),
                "the close returned before the host answered"
            );
            r.script.answer(done_for(vo));
            assert_eq!(h.join().unwrap(), committed(vo));
        });
        assert_eq!(r.w.parked_node(id), None);
        assert!(r.w.staging_fd(id).is_none());
    }

    #[test]
    fn a_new_file_changed_after_its_commit_was_sent_still_waits_at_close() {
        let r = held_rig("park-changed");
        let p = RelPath::new("grows.txt").unwrap();
        let (first, second) = (b"fresh\n", b"other\n");
        let (id, fd) = open_new(&r, &p, first);
        let (v1, v2) = (ver(first), ver(second));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v1)));
        until("the first commit", || sent(&r) == 1);
        overwrite(fd.as_fd(), second).unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.release_async(id, 9));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished());
            r.script.answer(done_for(v1));
            until("the second commit", || sent(&r) == 2);
            r.script.answer(done_for(v2));
            assert_eq!(h.join().unwrap(), committed(v2));
        });
        assert_eq!(r.w.parked_node(id), None);
    }

    #[test]
    fn a_reopen_after_a_parked_close_reuses_the_staging_copy() {
        let r = held_rig("park-reopen");
        let p = RelPath::new("again.txt").unwrap();
        let body = b"fresh\n";
        let (id, _fd) = open_new(&r, &p, body);
        let v = ver(body);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        until("the commit in the pipe", || sent(&r) == 1);
        assert_eq!(r.w.release_async(id, 7), None);

        let (again, fd) =
            r.w.open_for_write(OpenW {
                path: &p,
                base: None,
                perm: 0o644,
                trunc: false,
                staging: Some(id),
                over: None,
            })
            .unwrap();
        assert_eq!(again, id);
        assert_eq!(staged(&fd), body);
        assert_eq!(r.w.parked_node(id), None);
        assert!(r.w.drain(Instant::now()), "the reopen took the close back");

        let jobs = r.w.jobs();
        r.script.answer(done_for(v));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        assert_eq!(r.w.settle_parked(id), None);
        assert!(r.w.staging_fd(id).is_some(), "the reopened handle keeps it");

        assert_eq!(r.w.release(id), committed(v));
        assert!(r.w.staging_fd(id).is_none());
        assert_eq!(sent(&r), 1);
    }

    fn set_mtime(fd: &OwnedFd, ns: i64) {
        let t = crate::sys::fs::Timespec {
            tv_sec: ns.div_euclid(1_000_000_000),
            tv_nsec: ns.rem_euclid(1_000_000_000) as _,
        };
        let ts = crate::sys::fs::Timestamps {
            last_access: t,
            last_modification: t,
        };
        crate::sys::fs::futimens(fd, &ts).unwrap();
    }

    fn attrs(v: Version, perm: u16, mtime_ns: i64) -> Option<Result<Flushed, Refusal>> {
        Some(Ok(Flushed::Committed {
            own: None,
            meta: Meta {
                perm,
                mtime_ns,
                ..meta(v)
            },
            merged: false,
            anew: None,
        }))
    }

    const WHEN: i64 = 1_700_000_000_123_456_789;

    #[test]
    fn a_chmod_and_utimes_before_the_first_commit_ride_in_it() {
        let r = rig("attr-fresh");
        let p = RelPath::new("t.txt").unwrap();
        let body = b"data\n";
        let (id, fd) = open_new(&r, &p, body);
        let v = ver(body);
        set_mtime(&fd, WHEN);
        assert_eq!(
            r.w.attr_new(id, (5, 1), setting(Some(0o600), Some(WHEN))),
            Attr::Folded
        );
        assert_eq!(sent(&r), 0, "recording the change sends nothing");

        lock(&r.script.replies).push_back(done_for(v));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        assert_eq!(r.w.release(id), attrs(v, 0o600, WHEN));
        match &lock(&r.script.ops)[..] {
            [Op::Commit { perm, mtime_ns, .. }] => {
                assert_eq!((*perm, *mtime_ns), (Some(0o600), Some(WHEN)))
            }
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn an_mtime_older_than_a_later_write_is_not_stamped() {
        let r = rig("attr-stale");
        let p = RelPath::new("t.txt").unwrap();
        let (id, fd) = open_new(&r, &p, b"one\n");
        set_mtime(&fd, WHEN);
        assert_eq!(
            r.w.attr_new(id, (5, 1), setting(None, Some(WHEN))),
            Attr::Folded
        );
        overwrite(fd.as_fd(), b"two\n").unwrap();
        lock(&r.script.replies).push_back(done_for(ver(b"two\n")));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(b"two\n"))));
        until("the commit", || sent(&r) == 1);
        match &lock(&r.script.ops)[..] {
            [Op::Commit { mtime_ns, .. }] => assert_eq!(*mtime_ns, None),
            o => panic!("unexpected {o:?}"),
        }
    }

    #[test]
    fn a_chmod_after_the_close_is_queued_behind_the_commit_without_waiting() {
        let r = held_rig("attr-parked");
        let p = RelPath::new("t.txt").unwrap();
        let body = b"data\n";
        let (id, _fd) = open_new(&r, &p, body);
        let v = ver(body);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        until("the commit", || sent(&r) == 1);
        assert_eq!(r.w.release_async(id, 7), None);

        assert_eq!(
            r.w.attr_new(id, (7, 3), setting(Some(0o600), None)),
            Attr::Queued,
            "the host has not answered the commit"
        );
        until("the setattr", || sent(&r) == 2);
        match &lock(&r.script.ops)[..] {
            [
                Op::Commit { .. },
                Op::SetAttr {
                    expect,
                    perm,
                    mtime_ns,
                    ..
                },
            ] => assert_eq!(
                (*expect, *perm, *mtime_ns),
                (Expect::Is(v), Some(0o600), None)
            ),
            o => panic!("unexpected {o:?}"),
        }

        let jobs = r.w.jobs();
        r.script.answer(done_for(v));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        r.script.answer(done_for(v));
        let landed = Job::Landed {
            at: SentFor {
                node: 7,
                born: 3,
                path: p.clone(),
            },
            set: Some(AttrSet {
                expect: Expect::Is(v),
                ..setting(Some(0o600), None)
            }),
            what: Landing::Done(meta(v).ctime_ns),
        };
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(landed));
        assert_eq!(r.w.settle_parked(id), attrs(v, 0o600, 1));
        assert!(!r.w.drain(Instant::now()), "the setattr is not settled yet");
        r.w.landed_done();
        assert!(r.w.drain(Instant::now()));
    }

    fn setting(perm: Option<u16>, mtime_ns: Option<i64>) -> AttrSet {
        AttrSet {
            expect: Expect::Any,
            perm,
            mtime_ns,
            was: Was::default(),
        }
    }

    #[test]
    fn attr_new_leaves_an_edit_and_a_changed_file_to_the_caller() {
        let r = held_rig("attr-sync");
        let p = RelPath::new("edit.txt").unwrap();
        let (id, _fd) = open_edit(&r, &p, b"one\n", b"two\n");
        assert_eq!(
            r.w.attr_new(id, (5, 1), setting(Some(0o600), None)),
            Attr::Sync
        );
        assert_eq!(
            r.w.attr_new(9999, (5, 1), setting(Some(0o600), None)),
            Attr::Sync
        );

        let q = RelPath::new("new.txt").unwrap();
        let (nid, nfd) = open_new(&r, &q, b"fresh\n");
        assert_eq!(r.w.flush(nid, false), Ok(Flushed::Sent(ver(b"fresh\n"))));
        until("the commit", || sent(&r) == 1);
        overwrite(nfd.as_fd(), b"changed since\n").unwrap();
        assert_eq!(
            r.w.attr_new(nid, (6, 1), setting(Some(0o600), None)),
            Attr::Sync
        );
        assert_eq!(sent(&r), 1, "nothing was queued for either");
    }

    #[test]
    fn abandon_drops_a_parked_entry_and_fails_an_open_one() {
        let r = held_rig("abandon");
        let (p, q) = (
            RelPath::new("parked.txt").unwrap(),
            RelPath::new("open.txt").unwrap(),
        );
        let (a, _fa) = open_new(&r, &p, b"a\n");
        assert_eq!(r.w.flush(a, false), Ok(Flushed::Sent(ver(b"a\n"))));
        until("the commit", || sent(&r) == 1);
        assert_eq!(r.w.release_async(a, 7), None);
        let (b, _fb) = open_new(&r, &q, b"b\n");

        assert!(!r.w.drain(Instant::now()));
        r.w.abandon(&[a, b]);
        assert!(r.w.drain(Instant::now()), "the parked close is given up");
        assert!(r.w.staging_fd(a).is_none());
        assert_eq!(r.w.parked_node(a), None);
        assert!(
            r.w.staging_fd(b).is_some(),
            "an open handle keeps its entry"
        );
        assert_eq!(
            r.w.flush(b, false).map_err(|e| e.errno),
            Err(libc::ECANCELED)
        );
        assert_eq!(r.w.release(b), None);
        assert!(r.w.staging_fd(b).is_none());
        assert_eq!(sent(&r), 1);
    }

    #[test]
    fn landing_says_what_the_host_said() {
        let wire = |w| Err(RpcError::Wire(w));
        let v = ver(b"");
        assert_eq!(Landing::of(done_for(v)), Landing::Done(meta(v).ctime_ns));
        let conflict = Ok(Reply::Conflict {
            current: None,
            inline: None,
        });
        assert_eq!(Landing::of(conflict), Landing::Conflict(None));
        assert_eq!(Landing::of(wire(WireErr::Ignored)), Landing::Ignored);
        assert_eq!(
            Landing::of(wire(WireErr::TooLarge)),
            Landing::Failed(libc::EFBIG)
        );
        assert_eq!(Landing::of(wire(WireErr::NotFound)), Landing::Gone);
        for e in [WireErr::Exists, WireErr::Denied] {
            assert_eq!(Landing::of(wire(e)), Landing::Failed(libc::EIO));
        }
        assert_eq!(
            Landing::of(Err(RpcError::Closed)),
            Landing::Failed(libc::EIO)
        );
        assert_eq!(
            Landing::of(Err(RpcError::Timeout)),
            Landing::Failed(libc::EIO)
        );
    }

    #[test]
    fn a_refused_git_claim_is_ebusy_whether_the_op_waited_or_landed_late() {
        let w = RpcError::Wire(WireErr::GitClaimed);
        assert_eq!(rpc_errno(&w), libc::EBUSY);
        assert_eq!(wire_errno(WireErr::GitClaimed), libc::EBUSY);
        assert_eq!(Landing::of(Err(w)), Landing::Failed(libc::EBUSY));
    }

    #[test]
    fn a_lost_save_is_known_on_the_host_only_until_somebody_else_saved_there() {
        let r = held_rig("lost-save");
        let (f, g) = (RelPath::new("f").unwrap(), RelPath::new("g").unwrap());
        let [was, first, second, other] = [1, 2, 3, 4].map(|b| Version {
            hash: [b; 32],
            size: 1,
        });
        let is = Expect::Is;
        r.w.note_unheard(&f, first, None);
        assert!(
            r.w.may_be_ours(first) && !r.w.left_here(&f, first, is(was)),
            "moved"
        );
        r.w.note_unheard(&f, first, Some(is(was)));
        assert!(r.w.left_here(&f, first, is(was)));
        assert!(!r.w.left_here(&g, first, is(was)) && !r.w.left_here(&f, second, is(was)));
        assert!(!r.w.left_here(&f, first, is(other)), "they put it back");
        // the next one is lost as well, and either may have landed
        r.w.note_unheard(&f, second, Some(is(was)));
        assert!(r.w.left_here(&f, first, is(second)) && r.w.left_here(&f, second, is(was)));
        // it is answered after all: what is there from then on came later
        r.w.made(&f, Some(second));
        assert!(!r.w.left_here(&f, first, is(second)));
        r.w.moved(&f, &g, &|_| false);
        assert!(r.w.left_here(&g, first, is(was)) && !r.w.left_here(&f, first, is(was)));

        // it can still land on what it was to replace, and the host telling of anything else says that it did or cannot
        r.w.told_of(&g, Some(was), false);
        assert!(r.w.left_here(&g, first, is(was)));
        // what went out before that word may meet it yet
        let aim = r.w.aim(&g);
        r.w.told_of(&g, Some(first), false);
        drop(aim);
        assert!(r.w.left_here(&g, first, is(was)));
        r.w.told_of(&g, Some(first), true);
        assert!(r.w.left_here(&g, first, is(was)));
        r.w.made(&g, Some(other));
        assert!(!r.w.left_here(&g, first, is(was)), "somebody put it back");
        assert!(r.w.may_be_ours(first));
        r.w.note_unheard(&g, second, Some(is(was)));
        r.w.told_of(&g, Some(other), false);
        assert!(!r.w.left_here(&g, second, is(was)));
        // the second of two that were sent one after the other
        let h = RelPath::new("h").unwrap();
        r.w.note_unheard(&h, first, Some(Expect::Absent));
        r.w.note_unheard(&h, second, Some(is(first)));
        assert!(r.w.left_here(&h, second, Expect::Absent));
        assert!(!r.w.left_here(&h, second, is(was)) && !r.w.left_here(&h, other, Expect::Absent));
    }

    // the host never answered for it, so it is asked, and somebody else can have made a file there
    #[test]
    fn a_file_the_host_is_not_known_to_have_is_replaced_and_deleted_only_as_what_was_saved_here() {
        let r = rig("blind-file");
        let (t, x) = (RelPath::new("t").unwrap(), RelPath::new("x").unwrap());
        let (ours, theirs) = (meta(ver(b"ours")), meta(ver(b"theirs")));
        let (other, lost) = (ver(b"earlier"), pending_meta(4));
        r.w.note_unheard(&x, other, Some(Expect::Absent));
        for b in [&b"t"[..], b"theirs"] {
            r.cache.insert_bytes(&ver(b).hash, b, None).unwrap();
        }
        let asked = |op: &Op| matches!(op, Op::Remove { expect, .. } if *expect == NOTHING);
        let ops = || std::mem::take(&mut *lock(&r.script.ops));
        let replies = |all: &[Meta]| {
            let mut q = lock(&r.script.replies);
            q.clear();
            q.extend(all.iter().cloned().map(conflict));
        };
        for shown in [&ours, &lost] {
            replies(std::slice::from_ref(&theirs));
            let e = r.w.remove(&x, Expect::Any, Some(shown)).unwrap_err();
            assert_eq!((e.refused, e.current), (true, Some(theirs.clone())));
            assert!(matches!(&ops()[..], [op] if asked(op)));

            replies(std::slice::from_ref(&theirs));
            let to = RenameReq {
                from_expect: Expect::Is(ver(b"t")),
                ..move_link(&t, &x, [None, Some(shown)])
            };
            let e = r.w.rename(to).err().unwrap();
            assert_eq!((e.refused, e.current), (true, Some(theirs.clone())));
            assert!(!ops().iter().any(|op| matches!(op, Op::Rename { .. })));

            replies(std::slice::from_ref(&theirs));
            let e = r.w.rename(move_link(&x, &t, [Some(shown), None]));
            assert_eq!(e.err(), Some(Refusal::err(REFUSED)));
            assert!(matches!(&ops()[..], [op] if asked(op)));
        }
        // what is there is what a save from here left, or what is in view
        for there in [&ours, &meta(other)] {
            replies(std::slice::from_ref(there));
            lock(&r.script.replies).push_back(Ok(Reply::Done { meta: ours.clone() }));
            r.w.remove(&x, Expect::Any, Some(&ours)).unwrap();
            assert_eq!(ops().len(), 2);
        }
        // a mode is the file's, whoever saved it, and a date is not
        replies(std::slice::from_ref(&theirs));
        lock(&r.script.replies).push_back(Ok(Reply::Done {
            meta: theirs.clone(),
        }));
        let set =
            r.w.setattr(&x, Expect::Any, Some(&lost), Some(0o600), Some(9));
        assert!(set.is_ok());
        let sent = ops();
        assert!(
            matches!(&sent[1], Op::SetAttr { expect, perm: Some(0o600), mtime_ns: None, .. }
                if *expect == Expect::Is(ver(b"theirs"))),
            "{sent:?}"
        );
    }

    // the save before this got no answer, and the host may have that or what it was to replace
    #[test]
    fn what_a_lost_save_left_is_moved_deleted_and_given_a_mode_like_what_it_was_to_replace() {
        let r = rig("over-lost");
        let (x, y) = (RelPath::new("x").unwrap(), RelPath::new("y").unwrap());
        let (was, lost) = (ver(b"was"), ver(b"lost"));
        let over = Expect::Is(was);
        let shown = meta(lost);
        let last = || lock(&r.script.ops).last().cloned().unwrap();
        let plan = || {
            r.w.note_unheard(&x, lost, Some(over));
            let done = Ok(Reply::Done { meta: meta(lost) });
            lock(&r.script.replies).extend([conflict(meta(lost)), done]);
        };
        plan();
        let set = r.w.setattr(&x, over, Some(&shown), None, Some(9));
        assert!(set.is_ok());
        let op = last();
        assert!(
            matches!(&op, Op::SetAttr { expect, mtime_ns: Some(9), .. } if *expect == Expect::Is(lost)),
            "{op:?}"
        );
        plan();
        let req = RenameReq {
            from_expect: over,
            ..move_link(&x, &y, [Some(&shown), None])
        };
        assert!(r.w.rename(req).is_ok());
        let op = last();
        assert!(
            matches!(&op, Op::Rename { from_expect, body: None, .. } if *from_expect == Expect::Is(lost)),
            "{op:?}"
        );
        plan();
        assert!(r.w.remove(&x, over, Some(&shown)).is_ok());
        let op = last();
        assert!(
            matches!(&op, Op::Remove { expect, .. } if *expect == Expect::Is(lost)),
            "{op:?}"
        );
    }

    #[test]
    fn a_save_the_host_failed_does_not_hide_that_the_one_before_it_landed() {
        let r = held_rig("failed-after-lost");
        let p = RelPath::new("f").unwrap();
        let (id, fd) = open_new(&r, &p, b"two\n");
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(b"two\n"))));
        until("the save", || sent(&r) == 1);
        // it took the place of one that got no answer
        let e = r.w.entry(id).unwrap();
        lock(&e).pending.as_mut().unwrap().maybe = vec![ver(b"one\n")];
        r.script.answer(Err(RpcError::Wire(WireErr::Io)));
        assert_eq!(r.w.flush(id, false), Err(Refusal::err(libc::EIO)));
        r.script.hold.store(false, Ordering::SeqCst);
        overwrite(fd.as_fd(), b"three\n").unwrap();
        lock(&r.script.replies).extend([conflict(meta(ver(b"one\n"))), taken(b"three\n")]);
        let mut out = r.w.flush(id, false);
        while let Ok(Flushed::Sent(_)) = out {
            out = r.w.flush(id, true);
        }
        assert!(matches!(out, Ok(Flushed::Committed { .. })), "{out:?}");
        let last = lock(&r.script.ops).last().cloned();
        let Some(Op::Commit { base, new, .. }) = last else {
            panic!("unexpected {last:?}");
        };
        assert_eq!((base, new), (Expect::Is(ver(b"one\n")), ver(b"three\n")));
    }

    #[test]
    fn a_rename_after_a_refused_save_takes_away_what_that_was_to_replace() {
        let r = held_rig("mv-refused-save");
        let (p, to) = (RelPath::new("f").unwrap(), RelPath::new("g").unwrap());
        let (was, ours) = (b"was\n", b"ours\n");
        let (id, _fd) = open_new(&r, &p, ours);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(ours))));
        until("the save", || sent(&r) == 1);
        let e = r.w.entry(id).unwrap();
        let over = Expect::Is(ver(was));
        lock(&e).pending.as_mut().unwrap().was = over;
        r.script.hold.store(false, Ordering::SeqCst);
        let gone = Err(RpcError::Wire(WireErr::NotFound));
        lock(&r.script.replies).extend([gone, taken(ours)]);
        r.script.answer(Err(RpcError::Wire(WireErr::Io)));
        let req = RenameReq {
            staging: Some(id),
            from_expect: Expect::Absent,
            ..move_link(&p, &to, [None, None])
        };
        assert!(r.w.rename(req).is_ok());
        let last = lock(&r.script.ops).last().cloned();
        let Some(Op::Rename {
            from_expect, body, ..
        }) = last
        else {
            panic!("unexpected {last:?}");
        };
        assert_eq!(from_expect, over);
        assert!(body.is_some_and(|(v, _)| v == ver(ours)));
    }

    #[test]
    fn what_goes_on_top_of_a_lost_save_is_what_the_file_holds_by_then() {
        let r = held_rig("lost-newer");
        let p = RelPath::new("f").unwrap();
        let (id, fd) = open_new(&r, &p, b"one\n");
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(b"one\n"))));
        until("the first", || sent(&r) == 1);
        overwrite(fd.as_fd(), b"one\ntwo\n").unwrap();
        let lost = ver(b"zero\n");
        r.w.note_unheard(&p, lost, Some(Expect::Absent));
        r.script.answer(Ok(Reply::Conflict {
            current: Some(meta(lost)),
            inline: None,
        }));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(b"one\ntwo\n"))));
        until("the second", || sent(&r) == 2);
        let last = lock(&r.script.ops).last().cloned();
        let Some(Op::Commit { base, new, .. }) = last else {
            panic!("unexpected {last:?}");
        };
        assert_eq!((base, new), (Expect::Is(lost), ver(b"one\ntwo\n")));
    }

    #[test]
    fn a_mode_is_not_sent_again_over_one_set_since() {
        let was = Was {
            attrs: Some((0o644, 5)),
            ..Was::default()
        };
        let mode = |perm, sets| AttrSet {
            was: Was {
                sets: (sets, 0),
                ..was
            },
            ..setting(Some(perm), None)
        };
        let now = |sets| Was {
            sets: (sets, 0),
            ..was
        };
        let first = mode(0o600, 1);
        for shown in [0o600, 0o644] {
            assert_eq!(first.still(now(1), shown, 5).perm, Some(0o600));
        }
        assert_eq!(first.still(now(1), 0o640, 5).perm, None, "by the host");
        assert_eq!(first.still(now(2), 0o644, 5).perm, None, "by a program");
        let both = first.then(mode(0o640, 2)).unwrap();
        assert_eq!(both.still(now(2), 0o644, 5).perm, Some(0o640));

        // a date is of the content it was set for, and a mode of the file
        let mut date = setting(None, Some(9));
        date.was = Was {
            sets: (1, 1),
            ..was
        };
        let both = first.then(date).unwrap();
        assert_eq!((both.perm, both.mtime_ns), (Some(0o600), Some(9)));
        let mut saved = Was {
            sets: (1, 1),
            ..was
        };
        assert_eq!(both.still(saved, 0o600, 9), both);
        saved.ver = Some(ver(b"later"));
        let left = both.still(saved, 0o600, 9);
        assert_eq!((left.perm, left.mtime_ns), (Some(0o600), None));
        date.was.others = 1;
        assert_eq!(first.then(date), None, "it was somebody else's by then");
    }

    #[test]
    fn mk_async_returns_before_the_host_answers_and_tells_the_settler() {
        let r = held_rig("mk-async");
        let d = RelPath::new("d").unwrap();
        let jobs = r.w.jobs();
        r.w.mk_async(&d, Mk::Dir { perm: 0o755 }, (4, 2)).unwrap();
        until("the mk", || sent(&r) == 1);
        assert!(jobs.try_recv().is_err(), "nothing answered yet");
        assert!(!r.w.drain(Instant::now() + Duration::from_millis(20)));

        r.script.answer(Err(RpcError::Wire(WireErr::Exists)));
        let want = Job::Landed {
            at: SentFor {
                node: 4,
                born: 2,
                path: d.clone(),
            },
            set: None,
            what: Landing::Failed(libc::EIO),
        };
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(want));
        r.w.landed_done();
        assert!(r.w.drain(Instant::now()));
    }

    fn unlink_of(r: &Rig, p: &RelPath) -> Unlink {
        Unlink {
            key: r.w.reserve_delete(p).unwrap().sent(),
            path: p.clone(),
            expect: Expect::Any,
            ours: Vec::new(),
            shown: None,
            stand: (9, 1),
            retried: false,
            quiet: false,
        }
    }

    #[test]
    fn a_delete_is_answered_to_the_settler_and_counts_until_it_is_done() {
        let r = held_rig("rm-async");
        let p = RelPath::new("d/f").unwrap();
        let jobs = r.w.jobs();
        let unlink = unlink_of(&r, &p);
        r.w.remove_async(unlink.clone()).unwrap();
        until("the remove", || sent(&r) == 1);
        assert!(jobs.try_recv().is_err(), "nothing answered yet");
        assert!(r.w.deleting());
        assert!(!r.w.drain(Instant::now() + Duration::from_millis(20)));

        let dir = RelPath::new("d").unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.await_deletes(&dir));
            let other = RelPath::new("d2").unwrap();
            assert_eq!(r.w.await_deletes(&other), Ok(()));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished());
            r.script.answer(done_for(ver(b"")));
            let want = Job::Removed {
                unlink: unlink.clone(),
                what: Removal::Done,
            };
            assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(want));
            r.w.delete_done(unlink.key);
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        assert!(!r.w.deleting());
        assert!(r.w.drain(Instant::now()));
    }

    #[test]
    fn a_slot_given_back_unsent_frees_the_queue() {
        let r = rig("rm-slots");
        let p = RelPath::new("f").unwrap();
        let mut held: Vec<_> = (0..DELETES_MAX)
            .map(|_| r.w.reserve_delete(&p).unwrap())
            .collect();
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.reserve_delete(&p).map(|_| ()));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished(), "the queue was full");
            drop(held.pop());
            assert_eq!(h.join().unwrap(), Ok(()));
        });
        drop(held);
        assert!(r.w.drain(Instant::now()));
    }

    #[test]
    fn a_directory_is_renamed_while_a_save_in_it_is_still_going_out() {
        let r = held_rig("move-upload");
        let p = RelPath::new("d/f").unwrap();
        let (id, _fd) = open_edit(&r, &p, b"old\n", b"new\n");
        r.w.bind(id, 7);
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.flush(id, false));
            until("the save", || sent(&r) == 1);
            let began = Instant::now();
            let [d, e] = ["d", "e"].map(|p| RelPath::new(p).unwrap());
            r.w.moved(&d, &e, &|node| node == 7);
            assert!(began.elapsed() < JOB_WAIT / 2, "waited for the save");
            assert!(!h.is_finished());
            r.script.answer(done_for(ver(b"new\n")));
            assert!(h.join().unwrap().is_ok());
        });
        let e = r.w.entry(id).unwrap();
        assert_eq!(lock(&e).path().as_str(), "e/f");
    }

    #[test]
    fn what_waits_for_deletes_stops_when_the_session_ends() {
        let r = held_rig("rm-closed");
        let p = RelPath::new("d/f").unwrap();
        let patient = Duration::from_secs(60);
        r.w.limit(patient, patient);
        r.w.reserve_delete(&p).unwrap().sent();
        let began = Instant::now();
        std::thread::scope(|s| {
            let h = s.spawn(|| r.w.await_deletes(&RelPath::new("d").unwrap()));
            std::thread::sleep(Duration::from_millis(50));
            r.cache.remote().close();
            assert_eq!(h.join().unwrap(), Err(libc::EIO));
        });
        assert!(began.elapsed() < patient / 4);
    }

    #[test]
    fn with_no_link_the_wait_for_deletes_is_over_for_all_of_them_at_once() {
        let r = held_rig("rm-away");
        let limit = Duration::from_millis(300);
        r.w.limit(limit, limit);
        let names: Vec<RelPath> = (0..20)
            .map(|i| RelPath::new(&format!("f{i}")).unwrap())
            .collect();
        for p in &names {
            r.w.reserve_delete(p).unwrap().sent();
        }
        std::thread::sleep(limit);
        r.cache.remote().set(None);
        let began = Instant::now();
        for p in &names {
            assert_eq!(r.w.await_deletes(p), Err(libc::EIO));
        }
        assert!(began.elapsed() < limit * 3, "each of them waited");
    }

    #[test]
    fn a_close_with_no_link_says_which_content_took_the_queued_ones_place() {
        let r = held_rig("park-latest");
        r.cache.remote().set(None);
        let p = RelPath::new("new.txt").unwrap();
        let (id, fd) = open_new(&r, &p, b"first");
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(b"first"))));
        overwrite(fd.as_fd(), b"second").unwrap();
        let v = ver(b"second");
        assert_eq!(r.w.release_async(id, 7), Some(Ok(Flushed::Sent(v))));
        assert_eq!(r.w.parked_node(id), Some(7));
        assert_eq!(r.w.unanswered_versions(id), [v]);
    }

    #[test]
    fn a_waiting_save_with_somebody_elses_text_in_it_is_not_this_guests_to_take_back() {
        let r = held_rig("mixed");
        let (p, theirs) = (RelPath::new("new.txt").unwrap(), b"theirs\n");
        let (id, _fd) = open_new(&r, &p, b"");
        assert_eq!(r.w.release_async(id, 7), Some(Ok(Flushed::Sent(ver(b"")))));
        assert_eq!(r.w.unanswered_versions(id), [ver(b"")]);
        assert!(!r.w.mixed(id));

        let jobs = r.w.jobs();
        until("the commit", || sent(&r) == 1);
        r.script.answer(Ok(Reply::Conflict {
            current: Some(meta(ver(theirs))),
            inline: Some(Bytes(theirs.to_vec())),
        }));
        assert_eq!(jobs.recv_timeout(JOB_WAIT), Ok(Job::Settle(id)));
        assert_eq!(r.w.settle_parked(id), Some(Ok(Flushed::Sent(ver(theirs)))));
        assert!(r.w.mixed(id));
        assert!(r.w.unanswered_versions(id).is_empty());
        r.cache.remote().set(None);
        assert!(!r.w.forget_unsent(id));
        assert!(!r.w.rename_unsent(id, &RelPath::new("other.txt").unwrap()));
    }

    #[test]
    fn a_removal_says_what_the_host_said() {
        let wire = |w| Removal::of(Err(RpcError::Wire(w)));
        let kept = |current| Removal::Kept {
            current,
            inline: None,
        };
        let conflict = |current| {
            Removal::of(Ok(Reply::Conflict {
                current,
                inline: None,
            }))
        };
        assert_eq!(Removal::of(done_for(ver(b""))), Removal::Done);
        assert_eq!(wire(WireErr::NotFound), Removal::Missing);
        assert_eq!(conflict(None), Removal::Missing);
        let m = meta(ver(b"theirs"));
        assert_eq!(conflict(Some(m.clone())), kept(Some(m)));
        assert_eq!(wire(WireErr::NotEmpty), Removal::NotEmpty);
        assert_eq!(wire(WireErr::Denied), kept(None));
        assert_eq!(wire(WireErr::GitClaimed), kept(None));
        assert_eq!(Removal::of(Err(RpcError::Closed)), kept(None));
        assert_eq!(Removal::of(Err(RpcError::Timeout)), kept(None));
    }

    #[test]
    fn a_commit_of_an_edit_reaches_the_feed_with_both_versions() {
        let r = rig("feed-edit");
        let p = RelPath::new("busy.txt").unwrap();
        let (base, ours) = (b"one\ntwo\n", b"ONE\ntwo\n");
        let (id, _fd) = open_edit(&r, &p, base, ours);
        let (vb, vo) = (ver(base), ver(ours));
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(vo) }));
        assert!(r.w.flush(id, false).is_ok());
        let rows = lock(&r.rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].what, What::Modified);
        assert_eq!(rows[0].by, By::Local);
        assert_eq!(rows[0].path, p);
        assert_eq!(
            (rows[0].old, rows[0].new, rows[0].size, rows[0].merged),
            (Some(vb.hash), Some(vo.hash), vo.size, false)
        );
    }

    #[test]
    fn a_merged_commit_is_flagged_and_based_on_the_hosts_version() {
        let r = rig("feed-merge");
        let p = RelPath::new("src/lib.rs").unwrap();
        let (base, ours, theirs) = (
            b"one\ntwo\nthree\nfour\n",
            b"ONE\ntwo\nthree\nfour\n",
            b"one\ntwo\nthree\nFOUR\n",
        );
        let merged = b"ONE\ntwo\nthree\nFOUR\n";
        let (id, _fd) = open_edit(&r, &p, base, ours);
        let (vt, vm) = (ver(theirs), ver(merged));
        lock(&r.script.replies).push_back(Ok(Reply::Conflict {
            current: Some(meta(vt)),
            inline: Some(Bytes(theirs.to_vec())),
        }));
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(vm) }));
        assert!(r.w.flush(id, false).is_ok());
        let rows = lock(&r.rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].what, What::Modified);
        assert!(rows[0].merged);
        assert_eq!((rows[0].old, rows[0].new), (Some(vt.hash), Some(vm.hash)));
    }

    #[test]
    fn a_new_file_reaches_the_feed_as_added_once_the_host_took_it() {
        let r = rig("feed-new");
        let p = RelPath::new("new.txt").unwrap();
        let (id, fd) =
            r.w.open_for_write(OpenW {
                path: &p,
                base: None,
                perm: 0o644,
                trunc: false,
                staging: None,
                over: None,
            })
            .unwrap();
        let body = b"fresh\n";
        overwrite(fd.as_fd(), body).unwrap();
        let v = ver(body);
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(v) }));
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(v)));
        assert!(r.w.release(id).is_some());
        let rows = lock(&r.rows);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].what, rows[0].old), (What::Added, None));
        assert_eq!((rows[0].new, rows[0].size), (Some(v.hash), v.size));
    }

    #[test]
    fn a_refused_edit_leaves_no_row() {
        let r = rig("feed-refused");
        let p = RelPath::new("notes.txt").unwrap();
        let (base, ours, theirs) = (
            b"one\ntwo\nthree\n",
            b"one\nours\nthree\n",
            b"one\ntheirs\nthree\n",
        );
        let (id, _fd) = open_edit(&r, &p, base, ours);
        lock(&r.script.replies).push_back(Ok(Reply::Conflict {
            current: Some(meta(ver(theirs))),
            inline: Some(Bytes(theirs.to_vec())),
        }));
        assert!(r.w.flush(id, false).is_err());
        assert!(lock(&r.rows).is_empty());
    }

    fn is_gone() -> Result<Reply, RpcError> {
        Ok(Reply::Conflict {
            current: None,
            inline: None,
        })
    }

    // each commit's expectation and mode
    fn commits(r: &Rig) -> Vec<(Expect, Option<u16>)> {
        let ops = lock(&r.script.ops);
        let of = |op: &Op| match op {
            Op::Commit { base, perm, .. } => Some((*base, *perm)),
            _ => None,
        };
        ops.iter().filter_map(of).collect()
    }

    #[test]
    fn a_save_over_a_file_that_is_gone_makes_it_anew() {
        let (base, ours) = (b"one\n", b"two\n");
        let p = RelPath::new("notes.txt").unwrap();
        let r = rig("save-gone");
        let (id, _fd) = open_edit(&r, &p, base, ours);
        let done = Ok(Reply::Done {
            meta: meta(ver(ours)),
        });
        lock(&r.script.replies).extend([is_gone(), done]);
        assert!(r.w.flush(id, false).is_ok());
        let all = commits(&r);
        assert!(matches!(
            all[..],
            [(Expect::Is(_), None), (Expect::Absent, Some(_))]
        ));

        // or one that waits in the queue, for which an earlier send had landed
        let r = held_rig("queued-gone");
        let (id, _fd) = open_new(&r, &p, ours);
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(ours))));
        until("the commit in the pipe", || sent(&r) == 1);
        let e = r.w.entry(id).unwrap();
        lock(&e).pending.as_mut().unwrap().base = Expect::Is(ver(base));
        r.script.answer(is_gone());
        assert_eq!(r.w.flush(id, false), Ok(Flushed::Sent(ver(ours))));
        until("it again", || sent(&r) == 2);
        assert_eq!(commits(&r).last().map(|c| c.0), Some(Expect::Absent));
    }

    // it comes from a folder the host does not have, so nothing is left to move there
    #[test]
    fn an_ignored_file_moved_onto_a_file_that_is_gone_is_made_there_with_its_mode() {
        let (from, to) = (RelPath::new("out/a").unwrap(), RelPath::new("b").unwrap());
        let r = rig("local-gone");
        let (_id, fd) = open_new(&r, &to, b"mine\n");
        let done = Ok(Reply::Done {
            meta: meta(ver(b"mine\n")),
        });
        lock(&r.script.replies).extend([is_gone(), done]);
        let req = RenameReq {
            from_expect: Expect::Absent,
            to_expect: Expect::Is(ver(b"was\n")),
            local: Some((fd.as_fd(), 0o750)),
            ..move_link(&from, &to, [None, None])
        };
        assert!(r.w.rename(req).is_ok());
        let over = Expect::Is(ver(b"was\n"));
        assert_eq!(commits(&r), [(over, None), (Expect::Absent, Some(0o750))]);
    }

    #[test]
    fn a_rename_onto_a_name_that_is_free_by_then_goes_on() {
        let (a, b) = (RelPath::new("a").unwrap(), RelPath::new("b").unwrap());
        let unhashed = Expect::Ver(VerKey {
            index: 9,
            ver: 5,
            size: 4,
        });
        for over in [unhashed, Expect::Is(ver(b"was\n")), Expect::Dir] {
            let r = rig("mv-free");
            let gone = Ok(Reply::Conflict {
                current: None,
                inline: None,
            });
            lock(&r.script.replies).extend([gone, taken(b"a\n")]);
            let req = RenameReq {
                from_expect: Expect::Is(ver(b"a\n")),
                to_expect: over,
                discard: true,
                ..move_link(&a, &b, [None, None])
            };
            assert!(r.w.rename(req).is_ok(), "{over:?}");
            let ops = lock(&r.script.ops);
            let sent = ops.iter().filter_map(|op| match op {
                Op::Rename { to_expect, .. } => Some(*to_expect),
                _ => None,
            });
            assert!(sent.eq([over, Expect::Absent]));
            assert!(r.w.take_left().is_empty(), "the source is not taken off");
        }
    }

    #[test]
    fn a_remove_and_a_rename_reach_the_feed_only_when_the_host_agreed() {
        let r = rig("feed-rm");
        let f = RelPath::new("f").unwrap();
        let v = ver(b"gone\n");
        lock(&r.script.replies).push_back(Ok(Reply::Conflict {
            current: None,
            inline: None,
        }));
        assert!(r.w.remove(&f, Expect::Is(v), None).is_err());
        assert!(lock(&r.rows).is_empty());

        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(v) }));
        r.w.remove(&f, Expect::Is(v), None).unwrap();
        lock(&r.script.replies).push_back(Ok(Reply::Done { meta: meta(v) }));
        let to = RelPath::new("g").unwrap();
        r.w.rename(RenameReq {
            from: &f,
            to: &to,
            from_expect: Expect::Is(v),
            to_expect: Expect::Absent,
            staging: None,
            local: None,
            discard: false,
            meta: None,
            over: None,
            inside: None,
            made: &[],
        })
        .unwrap();
        let rows = lock(&r.rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].what, What::Removed);
        assert_eq!((rows[0].old, rows[0].size), (Some(v.hash), v.size));
        assert_eq!(rows[0].path, f);
        assert_eq!(rows[1].what, What::Renamed);
        assert_eq!(rows[1].by, By::Local);
        assert_eq!(rows[1].path, to);
        assert_eq!(rows[1].from, Some(f));
    }
}
