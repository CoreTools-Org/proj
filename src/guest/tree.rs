use super::write::Was;
use crate::ignore::rules::Class;
use crate::proto::{
    Change, DEPTH_MAX, Expect, Hash32, IndexId, Kind, Meta, Name, RelPath, Seq, SnapEntry, VerKey,
    Version, check_snapshot_part,
};
#[cfg(target_os = "linux")]
use crate::sys::fd::OwnedFd;
use rustc_hash::FxHashMap;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU32, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Arc, Weak};
use std::{
    borrow::Borrow,
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

pub type NodeId = u64;
pub const ROOT: NodeId = 1;
pub const DETACHED: NodeId = 0;
// what a kernel that asks again right away has long given up by
const LEFT_DIRS_MAX: usize = 1024;
const WENT: Duration = Duration::from_secs(1);
#[cfg(target_os = "linux")]
const LASTS_MAX: usize = 64;
const SENT_MAX: usize = 8;
const SNAP_MAX: usize = 1 << 24;
// what a new version of a file is called until the kernel has moved it over the old one
pub const NEW_PREFIX: &str = ".proj-new~";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GDomain {
    Synced,
    GitRo,
    Local,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Vis {
    Live,
    PendingCreate,
    PendingDelete,
}

pub type Children = HashMap<Name, NodeId, rustc_hash::FxBuildHasher>;

// a guest-only fifo or socket: the kernel serves it, the tree only names it
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Special {
    #[default]
    None,
    Fifo,
    Socket,
}

pub struct GNode {
    pub parent: NodeId,
    pub name: Name,
    pub meta: Meta,
    // the host index seq of the entry this node last came from; 0 when unknown
    pub ver: Seq,
    pub domain: GDomain,
    pub vis: Vis,
    pub r#gen: u64,
    // bumped under the read lock so lookups and readdirplus never take the write lock
    pub nlookup: AtomicU64,
    pub open: AtomicU32,
    // read-only opens of the version the kernel shows; only with none left may it move to another one
    pub cached: AtomicU32,
    // counts the times it moved without waiting for them: the ones left behind hold back no later version
    pub round: u32,
    // the host changed this file while mounted, so a version of it may be replaced before it is fetched
    pub edited: bool,
    pub read_ver: Option<Version>,
    // the blob the kernel page cache may hold for this inode; another one means the next open drops it
    pub page: Option<Hash32>,
    // the version that page cache was loaded for; sizes and cached reads come from it until the kernel drops it
    pub shown: Option<Version>,
    // the kernel may still have the size of the version before: with a writeback cache until a truncate begun after this
    // one was shown returns, elsewhere on linux until the size has been asked for once
    pub size_gen: u32,
    pub size_pending: bool,
    // the kernel is still to be told of a change of the host's, which waits while the file is written here
    pub owed: bool,
    // what the host keeps instead of a save from here is to take the name, whoever still writes to this one
    ceded: bool,
    // what a save that failed had written, for whoever still has this one open as another takes its name
    pub lost: Option<Box<Version>>,
    // the last save of it failed: what that was to go over, which the next one goes over instead of what it holds
    pub over: Option<Expect>,
    // it is shown to hold what was sent from here, and the host has said nothing of it since
    pub unheard: bool,
    // what was saved here last, and over what: word of any of it can come after the answer to a later one
    sent: Vec<Version>,
    // the first of the versions of this file that each had a node of their own
    first: Option<(NodeId, u64)>,
    // someone here is part way through a change of it and goes on with this node after, so a new version that would take
    // its place waits
    pub turn: AtomicBool,
    pub held: Option<Box<Held>>,
    // the injector's create has been answered but its open has not returned: the size in that answer may still reach the
    // kernel
    pub making: bool,
    pub staging: Option<u32>,
    // errno of a commit that failed after its last handle closed, for the next flush, fsync or write; 0 when none
    pub werr: i32,
    // what took its name is still to be shown, and until then this is what stands there for the kernel
    stands_in: bool,
    // a program found it under its name before the kernel was shown it there, so that is what the kernel has
    found: AtomicBool,
    // made here and not answered for by the host: the pipe ticket of an mk (0 until the push returns), 0 for a file.
    // host removes and sweeps leave the entry alone
    pub unacked: Option<u64>,
    // how often somebody else's content took the place of what was here
    pub others: u32,
    // the same as a rename from here gave it its name
    pub put: Option<u32>,
    // what the host said of the name while the entry was left alone
    pub word: Option<Word>,
    pub renaming: Renaming,
    pub attrs: u32,
    // how often programs set its mode, and its times
    pub sets: (u32, u32),
    // how many of those are still to find where the host moved the file
    pub astray: u32,
    // the date the kernel was last told, or gave it as it closed it; 0 for none
    pub dated: AtomicI64,
    // and the length with it
    sized: AtomicU64,
    // the kernel can have noted both at a close: it is told no other but while the file is held open
    pub noted: AtomicBool,
    // and the host has another by now
    pub stale: AtomicBool,
    // the mode and times the host told of while one of those was on its way there
    pub said: Option<Box<Meta>>,
    // a guest's own file whose name another took, for whoever found it just before
    #[cfg(target_os = "linux")]
    last: Option<Arc<OwnedFd>>,
    pub special: Special,
    pub children: Option<Children>,
}

// a reader of a file that was being written when it opened it, which reads the writer's copy until that ends
#[derive(Default)]
pub struct Seat(AtomicU64);

impl Seat {
    const UNCOUNTED: u64 = u64::MAX;

    pub fn left(&self) -> bool {
        self.0.load(Relaxed) != 0
    }

    // the round of readers it was counted in when the copy ended: see GNode::cached
    pub fn round(&self) -> Option<u32> {
        let v = self.0.load(Relaxed);
        (v != Self::UNCOUNTED).then(|| u32::try_from(v.checked_sub(1)?).ok())?
    }

    fn leave(&self, round: Option<u32>) {
        let v = round.map_or(Self::UNCOUNTED, |r| u64::from(r) + 1);
        self.0.store(v, Relaxed);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stood {
    node: NodeId,
    born: u64,
    ver: Seq,
    waits: bool,
    leaving: bool,
    hash: Option<Hash32>,
}

pub type Standing = Option<Stood>;

// a rename sent from here that the host has yet to answer, and what it told of the old name meanwhile
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Renaming {
    #[default]
    No,
    Sent,
    // that it is gone, which may be this very rename
    Gone,
    // and there again since
    Remade,
    Told,
}

// what a name is to show, with the size where the host decides it
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Showing {
    pub id: NodeId,
    pub dir: bool,
    pub size: Option<u64>,
}

// what a file that is replaced leaves to the one that has its name from then on
struct Left {
    at: (NodeId, u64),
    line: (NodeId, u64),
    attrs: u32,
    sets: (u32, u32),
    astray: u32,
    others: u32,
    put: Option<u32>,
    said: Option<Box<Meta>>,
    over: Option<Expect>,
    sent: Vec<Version>,
}

impl Left {
    fn of(id: NodeId, n: &GNode) -> Self {
        Self {
            at: (id, n.r#gen),
            line: n.line(id),
            attrs: n.attrs,
            sets: n.sets,
            astray: n.astray,
            others: n.others,
            put: n.put,
            said: n.said.clone(),
            over: n.over,
            sent: n.sent.clone(),
        }
    }
}

// a file and the one that took its name, each with its generation
struct Went {
    old: (NodeId, u64),
    new: (NodeId, u64),
    at: Instant,
}

#[derive(Debug)]
pub struct Held {
    pub now: Meta,
    ver: Seq,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub at: Instant,
    pub holds: Option<(Meta, Seq)>,
    // told on a new link before anything was sent on it, so nothing answered until then is newer
    pub sure: bool,
}

impl Word {
    // heard before the answer that made the entry `mine`, it may still be newer: an older host can send the two the
    // wrong way round. both times are the host's
    pub fn may_follow(&self, mine: &Meta) -> bool {
        let Some((m, _)) = &self.holds else {
            return true;
        };
        let same = m.size == mine.size && m.ctime_ns == mine.ctime_ns;
        m.kind == Kind::File
            && mine.kind == Kind::File
            && m.ctime_ns >= mine.ctime_ns
            && if m.hash.is_some() {
                m.version() != mine.version()
            } else {
                !same
            }
    }

    pub fn new(holds: Option<(Meta, Seq)>, sure: bool) -> Self {
        Self {
            at: Instant::now(),
            holds,
            sure,
        }
    }

    fn gone(&self) -> bool {
        self.holds.is_none()
    }
}

impl GNode {
    fn fresh(parent: NodeId, name: Name, meta: Meta, domain: GDomain, vis: Vis) -> Self {
        let children = (meta.kind == Kind::Dir).then(Children::default);
        Self {
            parent,
            name,
            meta,
            ver: 0,
            domain,
            vis,
            r#gen: 0,
            nlookup: AtomicU64::new(0),
            open: AtomicU32::new(0),
            cached: AtomicU32::new(0),
            round: 0,
            edited: false,
            read_ver: None,
            page: None,
            shown: None,
            size_gen: 0,
            size_pending: false,
            making: false,
            owed: false,
            ceded: false,
            lost: None,
            over: None,
            unheard: false,
            sent: Vec::new(),
            first: None,
            turn: AtomicBool::new(false),
            held: None,
            staging: None,
            werr: 0,
            stands_in: false,
            found: AtomicBool::new(false),
            unacked: None,
            others: 0,
            put: None,
            word: None,
            renaming: Renaming::No,
            attrs: 0,
            sets: (0, 0),
            astray: 0,
            dated: AtomicI64::new(0),
            sized: AtomicU64::new(0),
            noted: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            said: None,
            #[cfg(target_os = "linux")]
            last: None,
            special: Special::None,
            children,
        }
    }

    // an entry the host may have as well: both sides made the same, or files whose content it will merge
    fn agrees(&self, meta: &Meta) -> bool {
        self.meta.kind == meta.kind && (meta.kind != Kind::Symlink || self.meta.link == meta.link)
    }

    pub fn is_dir(&self) -> bool {
        self.meta.kind == Kind::Dir
    }

    // the host has nothing there any more, whatever it said before
    fn gone_there(&mut self, sure: bool) {
        self.word = Some(Word::new(None, sure));
        self.said = None;
    }

    pub fn was(&self) -> Was {
        let known = self.unacked.is_none();
        Was {
            others: self.others,
            ver: self.meta.version(),
            sets: self.sets,
            attrs: known.then_some((self.meta.perm, self.meta.mtime_ns)),
        }
    }

    fn redate(&mut self) {
        // a kernel that forgot the file has noted nothing of it
        if *self.nlookup.get_mut() == 0 && *self.open.get_mut() == 0 {
            *self.noted.get_mut() = false;
        }
        if *self.noted.get_mut() {
            *self.stale.get_mut() = true;
        } else {
            *self.dated.get_mut() = 0;
        }
    }

    // a write gives it another date, and so does the next
    pub fn loosen(&self) {
        self.noted.store(false, Relaxed);
        self.stale.store(false, Relaxed);
    }

    // the date and length the kernel is told
    pub fn told(&self, (date, size): (i64, u64)) -> (i64, u64) {
        let told = self.dated.load(Acquire);
        if told != 0 && self.noted.load(Relaxed) {
            return (told, self.sized.load(Relaxed));
        }
        // whoever finds the date finds the length that goes with it
        self.sized.store(size, Relaxed);
        if told != date {
            self.dated.store(date, Release);
        }
        (date, size)
    }

    // the last the host told of it, shown here or not yet
    pub fn latest(&self) -> (&Meta, Seq) {
        let held = self.held.as_deref();
        held.map_or((&self.meta, self.ver), |h| (&h.now, h.ver))
    }

    // what is to be shown as the turn on it ends
    pub fn waits_for_turn(&self) -> bool {
        self.ceded || (self.held.is_some() || self.owed) && self.staging.is_none()
    }

    // an answer is what the host has there now, so what it told of before is overtaken
    pub fn answered(&mut self, meta: Meta) {
        self.saved(self.meta.version());
        self.saved(meta.version());
        (self.meta, self.held, self.over) = (meta, None, None);
        self.unheard = false;
    }

    // a save of it is on its way
    pub fn sends(&mut self, v: Version) {
        self.saved(self.meta.version());
        (self.meta.hash, self.meta.size) = (Some(v.hash), v.size);
        self.unheard = true;
    }

    // somebody else changed it, so what it had before is theirs if it has that again
    pub fn theirs(&mut self) {
        self.others = self.others.wrapping_add(1);
        self.sent.clear();
    }

    // what a failed save was to go over matters only while nothing newer is known of the host
    pub fn goes_over(&self, was: Option<Expect>) -> Option<Expect> {
        let ours = self.unheard || self.unacked.is_some();
        was.filter(|_| ours).or(self.over)
    }

    pub fn saved(&mut self, v: Option<Version>) {
        if let Some(v) = v.filter(|v| !self.sent.contains(v)) {
            if self.sent.len() >= SENT_MAX {
                self.sent.remove(0);
            }
            self.sent.push(v);
        }
    }

    // the same for every node that was a version of one file
    pub fn line(&self, id: NodeId) -> (NodeId, u64) {
        self.first.unwrap_or((id, self.r#gen))
    }

    // the length the kernel noted as it closed it
    fn closed_at(&self) -> Option<u64> {
        let known = self.noted.load(Relaxed) && self.dated.load(Relaxed) != 0;
        known.then(|| self.sized.load(Relaxed))
    }

    // it is told with that length whatever it holds
    fn may_hold(&self, v: &Version) -> bool {
        self.closed_at().is_none_or(|s| s == v.size)
    }

    // what the host has is about to take its name
    pub fn gives_way(&self) -> bool {
        self.ceded
    }

    // what the host has of it, where that is still to take its name
    pub fn there(&self) -> (&Meta, Seq) {
        let theirs = self.held.as_deref().filter(|_| self.ceded);
        theirs.map_or((&self.meta, self.ver), |h| (&h.now, h.ver))
    }

    // the one version the kernel's i_size and page cache describe
    pub fn kernel_ver(&self) -> Option<Version> {
        match (self.page, self.shown) {
            (Some(_), Some(v)) if self.meta.kind == Kind::File => Some(v),
            _ => self.meta.version(),
        }
    }

    // the kernel has yet to take over the size and content of the host's latest version
    pub fn behind(&self) -> bool {
        self.meta.kind == Kind::File
            && (self.size_pending || self.kernel_ver() != self.meta.version())
    }

    // only just before the kernel drops this inode's attributes and pages
    pub fn show_current(&mut self) {
        if self.shown.is_some() {
            self.shown = self.meta.version();
            self.page = self.meta.hash;
        }
    }

    pub fn kernel_size(&self) -> u64 {
        match (self.page, self.shown) {
            (Some(_), Some(v)) if self.meta.kind == Kind::File => v.size,
            _ => self.meta.size,
        }
    }

    pub fn attached(&self) -> bool {
        self.parent != DETACHED
    }

    // a file whose content hash the host has not computed yet
    pub fn is_pending(&self) -> bool {
        self.meta.kind == Kind::File && self.meta.hash.is_none()
    }

    pub fn ver_key(&self, index: IndexId) -> Option<VerKey> {
        self.is_pending().then_some(VerKey {
            index,
            ver: self.ver,
            size: self.meta.size,
        })
    }

    // what a host operation on this node must find; a file is never matched with Any
    pub fn expect(&self, index: IndexId) -> Expect {
        self.expect_of(index, (&self.meta, self.ver))
    }

    // the same for a change of what the host has, whatever is in view here yet
    pub fn expect_there(&self, index: IndexId) -> Expect {
        self.expect_of(index, self.there())
    }

    fn expect_of(&self, index: IndexId, (meta, ver): (&Meta, Seq)) -> Expect {
        match meta.kind {
            Kind::Dir => Expect::Dir,
            Kind::Symlink => Expect::Any,
            Kind::File => match meta.version() {
                Some(v) => Expect::Is(v),
                None => Expect::Ver(VerKey {
                    index,
                    ver,
                    size: meta.size,
                }),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Synth {
    Create {
        parent: NodeId,
        name: Name,
        dir: bool,
    },
    Modify {
        node: NodeId,
    },
    Attrib {
        node: NodeId,
    },
    Delete {
        parent: NodeId,
        name: Name,
        dir: bool,
    },
    Move {
        from_parent: NodeId,
        from: Name,
        to_parent: NodeId,
        to: Name,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    InvalInode(NodeId),
    // the last reader of an older version's page cache let go: move it to the current one
    Reshow(NodeId),
    InvalEntry(NodeId, Name),
    Synth(Synth),
    Warm(NodeId, Hash32),
    // like Warm for a file whose hash is not known yet
    WarmPending(NodeId),
    Unpin(Hash32),
    ConflictPending(NodeId),
    LocalDiscarded(RelPath),
    // guest-only entries under this directory may now belong on the host
    Promote(RelPath),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refuse {
    ReadOnly,
    Invalid,
}

// children maps are keyed by Name but probed with the &str the kernel hands us
impl Borrow<str> for Name {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

pub fn domain_of(meta: &Meta) -> GDomain {
    if meta.git_ro {
        GDomain::GitRo
    } else {
        GDomain::Synced
    }
}

// where a path the guest creates lives: host-synced, guest-only overlay, or refused
pub fn domain_for_new(parent: GDomain, class: Class) -> Result<GDomain, Refuse> {
    match (parent, class) {
        (GDomain::GitRo, _) | (_, Class::GitRo) => Err(Refuse::ReadOnly),
        (_, Class::Internal) => Err(Refuse::Invalid),
        (GDomain::Local, _) | (_, Class::Ignored) => Ok(GDomain::Local),
        (GDomain::Synced, Class::Synced) => Ok(GDomain::Synced),
    }
}

// which of the changes missed while away say something of a name that a later one makes past; walked
// through, a name that was something else for a moment would take the place of what is open there now
pub fn outdated(changes: &[Change]) -> Vec<bool> {
    let mut last: FxHashMap<&RelPath, Option<Kind>> = FxHashMap::default();
    let mut out = vec![false; changes.len()];
    if changes.iter().any(|c| matches!(c, Change::Rename { .. })) {
        return out;
    }
    for (c, past) in changes.iter().zip(&mut out).rev() {
        match c {
            Change::Upsert { path, meta, .. } => {
                let dir = meta.kind == Kind::Dir;
                *past = last
                    .get(path)
                    .is_some_and(|end| !(dir && *end == Some(Kind::Dir)));
                last.entry(path).or_insert(Some(meta.kind));
            }
            // a directory made again starts empty, so its removal still counts
            Change::Remove { path } => {
                let end = last.entry(path).or_insert(None);
                *past = end.is_some_and(|k| k != Kind::Dir);
            }
            Change::Rename { .. } => {}
        }
    }
    out
}

// whether `path` holds git's objects, or none when it is not git's own
fn holds_objects(path: &RelPath) -> Option<bool> {
    let mut rest = path.components();
    rest.find(|c| c.ends_with(".git"))?;
    let kind = rest.find(|c| matches!(*c, "objects" | "refs" | "logs"));
    Some(kind == Some("objects"))
}

// where in a batch a kernel that keeps names has to have seen what came before: git writes objects, then the ref that
// names them, then deletes what either took over
pub fn pauses(changes: &[Change]) -> Vec<usize> {
    let (mut objects, mut names) = (true, true);
    let mut out = Vec::new();
    for (i, c) in changes.iter().enumerate() {
        let (path, gone) = match c {
            Change::Upsert { path, .. } | Change::Rename { to: path, .. } => (path, false),
            Change::Remove { path } => (path, true),
        };
        let Some(object) = holds_objects(path) else {
            continue;
        };
        if if gone { names } else { objects && !object } {
            out.push(i);
            (objects, names) = (false, false);
        }
        objects |= object && !gone;
        names |= !gone;
    }
    out
}

fn idx(id: NodeId) -> Option<usize> {
    usize::try_from(id.checked_sub(1)?).ok()
}

pub fn dir_meta(perm: u16) -> Meta {
    Meta {
        kind: Kind::Dir,
        perm,
        size: 0,
        mtime_ns: 0,
        ctime_ns: 0,
        hash: None,
        link: None,
        git_ro: false,
    }
}

struct Slot {
    node: Option<GNode>,
    r#gen: u64,
    mark: u32,
    local_loaded: AtomicBool,
}

// the stand-in for an entry whose delete the host has not answered: host changes land on it, the kernel never sees it
#[derive(Clone, Copy)]
struct Buried {
    id: NodeId,
    // how often the host spoke of the path since: a done delete may not be the last word
    told: u32,
}

// what the host said of a name being deleted, to tell whether it spoke of it again
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spoken {
    told: u32,
    kids: usize,
}

impl Spoken {
    pub fn touched(self) -> bool {
        self.told > 0 || self.kids > 0
    }
}

pub struct GTree {
    slots: Vec<Slot>,
    free: Vec<usize>,
    index: IndexId,
    seq: Seq,
    attached: u64,
    mounted: bool,
    // old kernel-visible location of a host rename until the injector replays it
    ghosts: FxHashMap<(NodeId, Name), NodeId>,
    moving: FxHashMap<NodeId, (NodeId, Name)>,
    // keyed by the moving node; the injector finds the replaced kernel-known node so the replay unlinks it
    shadows: FxHashMap<NodeId, Option<(NodeId, u64)>>,
    // files another took the place of a moment ago: the kernel may still open one by the name they had
    went: VecDeque<Went>,
    // replaced while a mode or time set on them was on its way to the host, and what the answer is for by now
    heirs: FxHashMap<(NodeId, u64), (NodeId, u64)>,
    // the host told of an entry that a mode or time set here has yet to find
    pub astray_told: bool,
    // the ones that are held open since, oldest first
    #[cfg(target_os = "linux")]
    lasts: VecDeque<(NodeId, u64)>,
    // left in a directory that was moved here after the host had said it was gone
    unsure: Vec<Stood>,
    snap: Option<Vec<NodeId>>,
    // commits the host acknowledged on the current link; a snapshot taken before them must not revert them
    acked: rustc_hash::FxHashSet<NodeId>,
    // the latest names of directories the host moved: what was sent for one before may have gone astray
    left_dirs: VecDeque<RelPath>,
    epoch: u32,
    deferred: Vec<Effect>,
    stack: Vec<NodeId>,
    // overlay hard links: the names of a node beyond its own parent and name
    links: FxHashMap<NodeId, Vec<(NodeId, Name)>>,
    // moves with every node change, so a listing taken while it holds still is current
    stamp: u64,
    // the host runs the git claim: it stamps .git entries writable, so they are told apart by path instead
    git_claim: bool,
    // the kernel keeps a name it asked for, there or not, until told. the injector asks for each one it is about to make,
    // and git would be told that a pack it has just seen listed is not there, so .git names are not made through it
    keeps_names: bool,
    // told to, it still keeps them, as macos 27.0 does: .git is changed through the injector then, as any other folder
    deaf: bool,
    // a file the kernel knows is never changed: its new version is another file moved over it
    replaces: bool,
    seats: FxHashMap<NodeId, Vec<Weak<Seat>>>,
    buried: FxHashMap<(NodeId, Name), Buried>,
    // entries made here and not answered for, behind an entry of another kind the host has at their name;
    // kept out of the children maps. the host may still turn out to be telling of the past
    aside: FxHashMap<(NodeId, Name), NodeId>,
    // between a new link and the last of what it tells of the time before it
    catching_up: bool,
}

impl Default for GTree {
    fn default() -> Self {
        Self::new()
    }
}

impl GTree {
    pub fn new() -> Self {
        let root = GNode {
            parent: ROOT,
            name: Name::new("root").expect("static name"),
            meta: dir_meta(0o755),
            ver: 0,
            domain: GDomain::Synced,
            vis: Vis::Live,
            r#gen: 1,
            nlookup: AtomicU64::new(1),
            open: AtomicU32::new(0),
            cached: AtomicU32::new(0),
            round: 0,
            edited: false,
            read_ver: None,
            page: None,
            shown: None,
            size_gen: 0,
            size_pending: false,
            making: false,
            owed: false,
            ceded: false,
            lost: None,
            over: None,
            unheard: false,
            sent: Vec::new(),
            first: None,
            turn: AtomicBool::new(false),
            held: None,
            staging: None,
            werr: 0,
            stands_in: false,
            found: AtomicBool::new(false),
            unacked: None,
            others: 0,
            put: None,
            word: None,
            renaming: Renaming::No,
            attrs: 0,
            sets: (0, 0),
            astray: 0,
            dated: AtomicI64::new(0),
            sized: AtomicU64::new(0),
            noted: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            said: None,
            #[cfg(target_os = "linux")]
            last: None,
            special: Special::None,
            children: Some(Children::default()),
        };
        Self {
            slots: vec![Slot {
                node: Some(root),
                r#gen: 1,
                mark: 0,
                local_loaded: AtomicBool::new(false),
            }],
            free: Vec::new(),
            index: 0,
            seq: 0,
            attached: 0,
            mounted: false,
            ghosts: FxHashMap::default(),
            moving: FxHashMap::default(),
            shadows: FxHashMap::default(),
            went: VecDeque::new(),
            heirs: FxHashMap::default(),
            astray_told: false,
            #[cfg(target_os = "linux")]
            lasts: VecDeque::new(),
            unsure: Vec::new(),
            snap: None,
            acked: rustc_hash::FxHashSet::default(),
            left_dirs: VecDeque::new(),
            epoch: 0,
            deferred: Vec::new(),
            stack: Vec::new(),
            links: FxHashMap::default(),
            stamp: 0,
            git_claim: false,
            keeps_names: cfg!(target_os = "macos"),
            deaf: false,
            replaces: false,
            seats: FxHashMap::default(),
            buried: FxHashMap::default(),
            aside: FxHashMap::default(),
            catching_up: false,
        }
    }

    pub fn set_git_claim(&mut self, on: bool) {
        self.git_claim = on;
    }

    pub fn git_claim(&self) -> bool {
        self.git_claim
    }

    // a synced entry named .git, or anywhere below one, keeps the git domain when the claim stamps it writable
    fn place(&self, parent: NodeId, name: &str, domain: GDomain) -> GDomain {
        let git = self.git_claim
            && domain == GDomain::Synced
            && (name.eq_ignore_ascii_case(".git")
                || self.get(parent).is_some_and(|p| p.domain == GDomain::GitRo));
        if git { GDomain::GitRo } else { domain }
    }

    fn made_by_injector(&self, parent: NodeId, name: &str, domain: GDomain) -> bool {
        !self.keeps_names || self.deaf || self.place(parent, name, domain) != GDomain::GitRo
    }

    // a seat at the copy a file is being written in, for as long as it is
    pub fn sit(&mut self, id: NodeId) -> Arc<Seat> {
        let seat = Arc::new(Seat::default());
        let at = self.seats.entry(id).or_default();
        at.retain(|s| s.strong_count() > 0);
        at.push(Arc::downgrade(&seat));
        seat
    }

    // nobody writes the file any more: its readers go on with what it is now, and the kernel is told what it was not
    pub fn end_copy(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        let seats = self.seats.remove(&id).unwrap_or_default();
        let Some(n) = self.get_mut(id) else { return };
        n.staging = None;
        // counted as readers of what was written, if that is what the file holds
        let ver = n.meta.version().filter(|v| n.read_ver == Some(*v));
        for s in seats.iter().filter_map(Weak::upgrade) {
            s.leave(ver.map(|_| n.round));
            if let Some(v) = ver {
                (n.page, n.shown) = (Some(v.hash), Some(v));
                *n.cached.get_mut() += 1;
            }
        }
        if std::mem::take(&mut n.owed) {
            self.show_owed(id, fx);
        }
        self.end_turn(id, fx);
    }

    fn show_owed(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if self.replaces {
            self.show_theirs(id, fx);
        } else {
            self.host_won(id, fx);
        }
    }

    // what the host did to the file during a change made here
    pub fn end_turn(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        let Some(n) = self.get_mut(id) else { return };
        if *n.turn.get_mut() || n.staging.is_some() && !n.ceded {
            return;
        }
        let ceded = std::mem::take(&mut n.ceded);
        let (held, owed) = (n.held.take(), std::mem::take(&mut n.owed));
        if !n.attached() {
            return;
        }
        let (parent, name) = (n.parent, n.name.clone());
        if ceded {
            if let Some(h) = held.filter(|_| self.child(parent, name.as_str()) == Some(id))
                && let Some(new) = self.replace(id, h.now, true, fx)
                && let Some(n) = self.get_mut(new)
            {
                n.ver = h.ver;
            }
            return;
        }
        if let Some(h) = held
            && self.child(parent, name.as_str()) == Some(id)
            && self.upsert_at(parent, name.as_str(), h.now, h.ver, fx) != Some(id)
        {
            return;
        }
        if owed {
            self.show_owed(id, fx);
        }
    }

    // what was written here went nowhere: the file has what it had before, and the kernel has pages and a length of the
    // copy yet
    pub fn save_failed(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if let Some(n) = self.get_mut(id) {
            n.page = None;
        }
        if self.replaces {
            self.show_theirs(id, fx);
        } else {
            fx.push(Effect::InvalInode(id));
        }
    }

    // the host has what was saved here, and nothing it told of before that is to be shown any more
    pub fn answered(&mut self, id: NodeId, meta: Meta) {
        let replaces = self.replaces;
        if let Some(n) = self.get_mut(id) {
            n.answered(meta);
            n.owed &= !replaces;
        }
    }

    // the host keeps `theirs` and not what was saved here: that is another file under the name, at once or when the turn
    // on this one ends. this one stays as its programs have it, and holds `own`. false where files are not replaced
    pub fn cede(
        &mut self,
        id: NodeId,
        own: Option<Version>,
        theirs: Meta,
        fx: &mut Vec<Effect>,
    ) -> bool {
        let (replaces, takes) = (self.replaces, self.gives_name(id));
        let Some(n) = self.get_mut(id) else {
            return false;
        };
        // another has the name by now, and only whoever has this one open can still ask for it
        let passed = replaces && own.is_some() && !n.attached();
        if !takes && !passed {
            return false;
        }
        if let Some(v) = own {
            (n.meta.hash, n.meta.size) = (Some(v.hash), v.size);
        }
        if passed {
            return true;
        }
        let ver = n.latest().1;
        n.held = Some(Box::new(Held { now: theirs, ver }));
        (n.ceded, n.owed) = (true, false);
        self.end_turn(id, fx);
        true
    }

    // on proj's own macos volume; `forgets`: the kernel drops the names it is told to
    pub fn replace_files(&mut self, forgets: bool) {
        self.replaces = true;
        self.deaf = !forgets;
    }

    pub fn by_injector(&self, domain: GDomain) -> bool {
        domain == GDomain::Synced || self.deaf && domain == GDomain::GitRo
    }

    pub fn replaces(&self) -> bool {
        self.replaces
    }

    fn replaceable(&self, id: NodeId) -> bool {
        self.replaceable_after(id) && self.get(id).is_some_and(|n| n.staging.is_none())
    }

    // a file the host deleted meanwhile is not brought back by what it had before
    fn gives_name(&self, id: NodeId) -> bool {
        self.replaceable_after(id) && self.get(id).is_some_and(|n| n.vis != Vis::PendingDelete)
    }

    // once nobody writes to it any more
    fn replaceable_after(&self, id: NodeId) -> bool {
        self.replaces
            && self.mounted
            && !self.has_links(id)
            && self.reachable(id)
            && self.get(id).is_some_and(|n| {
                n.meta.kind == Kind::File
                    && self.by_injector(n.domain)
                    && n.vis != Vis::PendingCreate
                    && n.unacked.is_none()
                    && n.nlookup.load(Relaxed) > 0
            })
    }

    // the new version under the file's name, as an editor saves it: moved there from a name of its own. whoever has
    // the old one open keeps it. `content`: it is somebody else's, not only another number or mode
    fn replace(
        &mut self,
        id: NodeId,
        meta: Meta,
        content: bool,
        fx: &mut Vec<Effect>,
    ) -> Option<NodeId> {
        let n = self.get(id)?;
        let (parent, name) = (n.parent, n.name.clone());
        let domain = n.domain;
        let (read_ver, ver) = (n.read_ver, n.ver);
        let left = Left::of(id, n);
        let over = self.shown_at(id);
        self.detach_at(id, parent, name.as_str(), fx);
        let new = self.insert(parent, name, meta, domain, Vis::Live);
        let n = self.get_mut(new)?;
        (n.edited, n.read_ver, n.ver) = (true, read_ver, ver);
        self.hand_on(left, new, content);
        self.move_in(new, over, fx);
        Some(new)
    }

    // what a file had on its way to the host and was known by is its next version's
    fn hand_on(&mut self, left: Left, new: NodeId, content: bool) {
        let Some(n) = self.get_mut(new) else { return };
        (n.attrs, n.sets, n.astray) = (left.attrs, left.sets, left.astray);
        n.others = left.others.wrapping_add(u32::from(content));
        (n.first, n.put) = (Some(left.line), left.put);
        n.said = left.said.filter(|_| !content);
        n.over = left.over.filter(|_| !content);
        if !content {
            n.sent = left.sent;
        }
        let heir = (new, n.r#gen);
        if left.attrs > 0 || left.astray > 0 {
            let mut past = self.heirs.values_mut();
            let mine = past.by_ref().filter(|h| **h == left.at);
            mine.for_each(|h| *h = heir);
            self.heirs.insert(left.at, heir);
        }
        if self.acked.remove(&left.at.0) {
            self.acked.insert(new);
        }
    }

    // what the kernel has at a file's name as that is replaced: the one before it, while it was still to be shown there.
    // a move over anything else is one the kernel never makes and never gives up either
    fn shown_at(&self, id: NodeId) -> Option<(NodeId, u64)> {
        let n = self.get(id)?;
        if !self.moving.contains_key(&id) || n.found.load(Relaxed) {
            return Some((id, n.r#gen));
        }
        self.shadows.get(&id).copied().flatten()
    }

    // the node an answer for this one goes to: a new version of the file takes over what is still on its way
    pub fn heir_of(&self, old: (NodeId, u64)) -> (NodeId, u64) {
        self.heirs.get(&old).copied().unwrap_or(old)
    }

    // once nothing is on its way for it any more
    pub fn end_heirs(&mut self, of: (NodeId, u64)) {
        let waits = |n: &GNode| n.r#gen == of.1 && n.attached() && (n.attrs > 0 || n.astray > 0);
        if !self.get(of.0).is_some_and(waits) {
            self.heirs.retain(|_, h| *h != of);
        }
    }

    pub fn path_born(&self, (id, born): (NodeId, u64)) -> Option<RelPath> {
        self.get(id).filter(|n| n.r#gen == born)?;
        self.rel_path(id)
    }

    // whether a program has the file under its name already, before the kernel made its move there
    #[cfg(target_os = "macos")]
    pub fn is_found(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|n| n.found.load(Relaxed))
    }

    fn nameless(&self, (id, born): (NodeId, u64)) -> bool {
        self.get(id)
            .is_some_and(|n| n.r#gen == born && !n.attached())
    }

    // a program was given what is at this name
    pub fn found(&self, parent: NodeId, name: &str) {
        let waits = |id: &NodeId| self.shadows.contains_key(id);
        if let Some(n) = self
            .child(parent, name)
            .filter(waits)
            .and_then(|id| self.get(id))
        {
            n.found.store(true, Relaxed);
        }
    }

    // has the kernel find an entry under a name of its own, and move it from there to the one it has
    fn move_in(&mut self, id: NodeId, over: Option<(NodeId, u64)>, fx: &mut Vec<Effect>) {
        let stamp = self.stamp;
        let Some(n) = self.get_mut(id) else { return };
        let (parent, to) = (n.parent, n.name.clone());
        let Ok(from) = Name::new(&format!("{NEW_PREFIX}{id:x}.{stamp:x}")) else {
            return;
        };
        *n.found.get_mut() = false;
        self.ghosts.insert((parent, from.clone()), id);
        self.moving.insert(id, (parent, from.clone()));
        self.shadow(id, over);
        fx.push(Effect::InvalInode(parent));
        fx.push(Effect::Synth(Synth::Move {
            from_parent: parent,
            from,
            to_parent: parent,
            to,
        }));
    }

    // where the kernel has an entry, which differs from its place here during a pending move
    #[cfg(any(target_os = "macos", test))]
    pub fn visible_at(&self, id: NodeId) -> Option<(NodeId, Name)> {
        let here = |n: &GNode| (n.parent, n.name.clone());
        let n = self.get(id).filter(|n| n.attached())?;
        Some(self.moving.get(&id).cloned().unwrap_or_else(|| here(n)))
    }

    // the kernel has a file at a length it no longer has: it knows none of the same file under another number
    #[cfg(any(target_os = "macos", test))]
    pub fn show_anew(&mut self, id: NodeId, fx: &mut Vec<Effect>) -> Option<NodeId> {
        let meta = self.get(id).map(|n| n.meta.clone());
        if self.replaceable(id)
            && let Some(meta) = meta
        {
            return self.replace(id, meta, false, fx);
        }
        fx.push(Effect::Synth(Synth::Modify { node: id }));
        None
    }

    // the kernel shows something else where this is: `has`, if that is a file
    #[cfg(any(target_os = "macos", test))]
    pub fn show_again(&mut self, id: NodeId, has: Option<NodeId>, fx: &mut Vec<Effect>) {
        if !self.moving.contains_key(&id) && !self.has_links(id) {
            let has = has.and_then(|h| Some((h, self.get(h)?.r#gen)));
            self.move_in(id, has, fx);
        }
    }

    // what the kernel is to show at a name; None while a change there is still on its way to it
    #[cfg(any(target_os = "macos", test))]
    pub fn showing(&self, parent: NodeId, name: &Name) -> Option<Option<Showing>> {
        let Some(id) = self.child(parent, name.as_str()) else {
            let left = self.ghosts.contains_key(&(parent, name.clone()));
            return (!left).then_some(None);
        };
        let n = self.get(id)?;
        if n.vis != Vis::Live || n.making || self.moving.contains_key(&id) {
            return None;
        }
        // of a file changed here the kernel knows best
        let ours = n.staging.is_some() || n.unacked.is_some() || n.domain == GDomain::Local;
        let size = n.meta.kind == Kind::File && !ours && !n.turn.load(Relaxed);
        Some(Some(Showing {
            id,
            dir: n.is_dir(),
            size: size.then(|| n.kernel_size()),
        }))
    }

    // the names an event was about
    #[cfg(any(target_os = "macos", test))]
    pub fn names_in(&self, s: &Synth) -> Vec<(NodeId, Name)> {
        let mut at = match s {
            Synth::Create { parent, name, .. } | Synth::Delete { parent, name, .. } => {
                vec![(*parent, name.clone())]
            }
            Synth::Move {
                from_parent,
                from,
                to_parent,
                to,
            } => vec![(*from_parent, from.clone()), (*to_parent, to.clone())],
            Synth::Modify { node } | Synth::Attrib { node } => {
                let n = self.get(*node).filter(|n| n.attached());
                n.map(|n| (n.parent, n.name.clone())).into_iter().collect()
            }
        };
        at.retain(|(_, n)| !n.as_str().starts_with(NEW_PREFIX));
        at
    }

    // every name the kernel has asked for
    #[cfg(any(target_os = "macos", test))]
    pub fn known_names(&self) -> Vec<(NodeId, Name)> {
        let below_root = self.slots.iter().skip(1);
        below_root
            .filter_map(|s| s.node.as_ref())
            .filter(|n| n.attached() && n.nlookup.load(Relaxed) > 0)
            .map(|n| (n.parent, n.name.clone()))
            .collect()
    }

    // whether git renames a new version over the old: a new inode, so no open shares an old reader's pages or size
    fn renews(&self, id: NodeId, meta: &Meta) -> bool {
        self.mounted
            && !self.deaf
            && meta.kind == Kind::File
            && (meta.git_ro || self.git_claim)
            && !self.moving.contains_key(&id)
            && self.get(id).is_some_and(|n| {
                n.domain == GDomain::GitRo
                    && (n.nlookup.load(Relaxed) > 0 || n.open.load(Relaxed) > 0)
            })
    }

    fn renew(
        &mut self,
        id: NodeId,
        meta: Meta,
        content: bool,
        fx: &mut Vec<Effect>,
    ) -> Option<NodeId> {
        let n = self.get(id)?;
        let (parent, name, was, domain) = (n.parent, n.name.clone(), n.vis, n.domain);
        let left = Left::of(id, n);
        let show = was == Vis::Live && self.reachable(id);
        self.detach_at(id, parent, name.as_str(), fx);
        fx.push(Effect::InvalEntry(parent, name.clone()));
        fx.push(Effect::InvalInode(parent));
        let vis = if was == Vis::PendingCreate {
            Vis::PendingCreate
        } else {
            Vis::Live
        };
        let new = self.insert(parent, name, meta, domain, vis);
        self.gone(left.at, new);
        self.hand_on(left, new, content);
        self.get_mut(new)?.edited = true;
        if show {
            fx.push(Effect::Synth(Synth::Modify { node: new }));
        }
        Some(new)
    }

    // a program that runs keeps its file from being resized, so the host's new version of it is another file here too
    #[cfg(target_os = "linux")]
    pub fn leave_running(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        let Some(n) = self.get(id).filter(|n| {
            n.attached()
                && n.vis == Vis::Live
                && n.meta.kind == Kind::File
                && n.staging.is_none()
                && n.unacked.is_none()
                && !n.turn.load(Relaxed)
        }) else {
            return;
        };
        if self.has_links(id) || self.moving.contains_key(&id) {
            return;
        }
        let (meta, ver, read_ver) = (n.meta.clone(), n.ver, n.read_ver);
        if let Some(new) = self.renew(id, meta, false, fx)
            && let Some(n) = self.get_mut(new)
        {
            (n.ver, n.read_ver) = (ver, read_ver);
        }
    }

    fn gone(&mut self, old: (NodeId, u64), to: NodeId) {
        while self.went.front().is_some_and(|w| w.at.elapsed() > WENT) {
            self.went.pop_front();
        }
        if let Some(new) = self.get(to).map(|n| (to, n.r#gen)) {
            let at = Instant::now();
            self.went.push_back(Went { old, new, at });
        }
    }

    // the kernel forgets such a file soon after, and this ends with it
    #[cfg(target_os = "linux")]
    pub fn keep_last(&mut self, id: NodeId, file: OwnedFd) {
        let Some(n) = self.get_mut(id).filter(|n| !n.attached()) else {
            return;
        };
        n.last = Some(Arc::new(file));
        let born = n.r#gen;
        self.lasts.push_back((id, born));
        if self.lasts.len() > LASTS_MAX
            && let Some((id, born)) = self.lasts.pop_front()
            && let Some(n) = self.get_mut(id).filter(|n| n.r#gen == born)
        {
            n.last = None;
        }
    }

    #[cfg(target_os = "linux")]
    pub fn last_of(&self, id: NodeId) -> Option<Arc<OwnedFd>> {
        self.get(id)?.last.clone()
    }

    // a program's question for the name can pass for the injector's, so there is something in its place at any time
    fn nobody(&mut self, id: NodeId) -> Option<(NodeId, u64)> {
        let file = |n: &&GNode| self.replaces && n.meta.kind == Kind::File;
        let n = self.get(id).filter(file)?;
        let same = GNode::fresh(DETACHED, n.name.clone(), n.meta.clone(), n.domain, n.vis);
        let old = self.alloc(same);
        self.get(old).map(|n| (old, n.r#gen))
    }

    fn shadow(&mut self, id: NodeId, over: Option<(NodeId, u64)>) {
        let over = over.filter(|&old| self.nameless(old));
        let over = over.or_else(|| self.nobody(id));
        let before = self.shadows.insert(id, over).flatten();
        self.stand_in_for(before.filter(|_| before != over), false);
        self.stand_in_for(over, true);
    }

    fn unshadow(&mut self, id: NodeId) {
        if let Some(Some(old)) = self.shadows.remove(&id) {
            self.gone(old, id);
            self.stand_in_for(Some(old), false);
        }
    }

    // the kernel may have forgotten it by then, and asks what the name has as it moves the new one there
    fn stand_in_for(&mut self, old: Option<(NodeId, u64)>, on: bool) {
        let Some((id, g)) = old else { return };
        let Some(n) = self.get_mut(id).filter(|n| n.r#gen == g) else {
            return;
        };
        n.stands_in = on;
        if !on {
            self.reap(id);
        }
    }

    // the file that has the name this one had: since a moment ago, or the kernel is still to be told. what took the
    // name can have been replaced itself by now
    pub fn taken_by(&self, id: NodeId) -> Option<NodeId> {
        let mut at = (id, self.get(id)?.r#gen);
        let (mut known, mut since) = (None, 0);
        while let Some(next) = self.next_there(at, &mut since) {
            at = next;
            let n = self.get(at.0).filter(|n| n.r#gen == at.1);
            known = n.map(|_| at.0).or(known);
            if n.is_some_and(GNode::attached) {
                break;
            }
        }
        known
    }

    pub fn was_replaced(&self, id: NodeId) -> bool {
        self.get(id)
            .is_some_and(|n| self.next_there((id, n.r#gen), &mut 0).is_some())
    }

    // `since` is how many of the replacements are behind it: one with two names can be replaced by a file it replaced
    fn next_there(&self, old: (NodeId, u64), since: &mut usize) -> Option<(NodeId, u64)> {
        let shown = self.shadows.iter().find(|(_, s)| **s == Some(old));
        let shown = shown.and_then(|(&new, _)| Some((new, self.get(new)?.r#gen)));
        shown.or_else(|| {
            let mut later = self.went.iter().enumerate().skip(*since);
            let near = |(_, w): &(usize, &Went)| w.old == old && w.at.elapsed() < WENT;
            let (i, w) = later.find(near)?;
            *since = i + 1;
            Some(w.new)
        })
    }

    // the same for one that nothing refers to any more, while its number has not been given to another: its generation
    pub fn went_with_its_name(&self, id: NodeId) -> Option<u64> {
        let near = |w: &&Went| w.old.0 == id && w.at.elapsed() < WENT;
        let last = || self.went.iter().rev().find(near);
        self.get(id).is_none().then(last)?.map(|w| w.old.1)
    }

    #[cfg(any(target_os = "macos", test))]
    fn shadowed_by(&self, old: NodeId) -> Option<NodeId> {
        let was = Some((old, self.get(old)?.r#gen));
        self.shadows
            .iter()
            .find_map(|(&new, s)| (*s == was).then_some(new))
    }

    // the move that is to show the kernel what took this file's place
    #[cfg(any(target_os = "macos", test))]
    pub fn due_move(&self, old: NodeId) -> Option<Synth> {
        let new = self.shadowed_by(old)?;
        let (from_parent, from) = self.moving.get(&new)?.clone();
        let n = self.get(new)?;
        Some(Synth::Move {
            from_parent,
            from,
            to_parent: n.parent,
            to: n.name.clone(),
        })
    }

    // the entry whose move from this name the kernel has not asked for yet
    #[cfg(target_os = "macos")]
    pub fn ghost(&self, parent: NodeId, name: &Name) -> Option<NodeId> {
        self.ghosts.get(&(parent, name.clone())).copied()
    }

    // what the host has at an entry is not what was written here. a writeback cache ignores the size told with it, so
    // only the injected truncate gives the kernel the host's
    pub fn host_won(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if let Some(n) = self.get_mut(id) {
            n.theirs();
            n.redate();
        }
        self.show_theirs(id, fx);
    }

    fn show_theirs(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        // a file is not given another length while it is written to: that would come after its close
        let (replaces, takes) = (self.replaces, self.gives_name(id));
        if let Some(n) = self.get_mut(id)
            && (replaces && n.staging.is_some() || takes && *n.turn.get_mut())
        {
            n.owed = true;
            return;
        }
        // one the host has yet to answer for has nothing else to show until it is asked
        if replaces
            && let Some(n) = self.get_mut(id)
            && (n.unacked.is_some() || n.over == Some(Expect::Absent))
            && let Some(v) = n.lost.take().filter(|v| n.may_hold(v))
        {
            (n.meta.hash, n.meta.size) = (Some(v.hash), v.size);
            fx.push(Effect::InvalInode(id));
            fx.push(Effect::Synth(Synth::Modify { node: id }));
            return;
        }
        if takes && let Some(n) = self.get_mut(id) {
            let mut meta = n.meta.clone();
            // it can have been shown as saved already
            if let Some(Expect::Is(v)) = n.over {
                (meta.hash, meta.size) = (Some(v.hash), v.size);
            }
            // whoever finds the old one yet is not given this under the length of what it was
            let sized = n.closed_at();
            let lost = n.lost.take().map(|v| *v).filter(|v| n.may_hold(v));
            let own = n.read_ver.filter(|v| meta.version() != Some(*v));
            if let Some(own) = lost.or(own.filter(|v| n.may_hold(v))) {
                (n.meta.hash, n.meta.size) = (Some(own.hash), own.size);
            } else if let Some(sized) = sized.filter(|s| *s != meta.size) {
                (n.meta.hash, n.meta.size) = (None, sized);
            }
            if self.replace(id, meta, false, fx).is_some() {
                return;
            }
        }
        fx.push(Effect::InvalInode(id));
        fx.push(Effect::Synth(Synth::Modify { node: id }));
    }

    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    pub fn index_id(&self) -> IndexId {
        self.index
    }

    pub fn seq(&self) -> Seq {
        self.seq
    }

    pub fn set_version(&mut self, index: IndexId, seq: Seq) {
        self.index = index;
        self.seq = seq;
    }

    pub fn files(&self) -> u64 {
        self.attached
    }

    pub fn is_empty(&self) -> bool {
        self.attached == 0
    }

    // once mounted, host changes produce kernel invalidations and injected events
    pub fn set_mounted(&mut self, on: bool) {
        self.mounted = on;
    }

    pub fn mounted(&self) -> bool {
        self.mounted
    }

    pub fn set_root_meta(&mut self, perm: u16, mtime_ns: i64) {
        if let Some(r) = self.get_mut(ROOT) {
            r.meta.perm = perm;
            r.meta.mtime_ns = mtime_ns;
            r.meta.ctime_ns = mtime_ns;
        }
    }

    pub fn get(&self, id: NodeId) -> Option<&GNode> {
        self.slots.get(idx(id)?)?.node.as_ref()
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut GNode> {
        self.stamp += 1;
        self.slots.get_mut(idx(id)?)?.node.as_mut()
    }

    pub fn child(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        self.get(parent)?.children.as_ref()?.get(name).copied()
    }

    fn hidden(&self, id: NodeId, n: &GNode) -> bool {
        n.vis == Vis::PendingCreate || self.moving.contains_key(&id)
    }

    // what a program finds at a name, watched for or not
    pub fn named(&self, parent: NodeId, name: &str) -> Option<(NodeId, &GNode)> {
        self.lookup(parent, name).or_else(|| {
            let id = self.pending_create(parent, name)?;
            Some((id, self.get(id)?))
        })
    }

    // a host-created entry the injector has not announced yet, for a process that asks for it by name
    pub fn pending_create(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        let id = self.child(parent, name)?;
        let n = self.get(id)?;
        (n.vis == Vis::PendingCreate && !self.moving.contains_key(&id)).then_some(id)
    }

    pub fn lookup(&self, parent: NodeId, name: &str) -> Option<(NodeId, &GNode)> {
        self.lookup_as(parent, name, false)
    }

    pub fn lookup_as(&self, parent: NodeId, name: &str, inj: bool) -> Option<(NodeId, &GNode)> {
        if let Some(id) = self.child(parent, name)
            && let Some(n) = self.get(id)
        {
            if !self.hidden(id, n) || (!inj && self.moved_git(id, n)) {
                return Some((id, n));
            }
            match self.shadows.get(&id) {
                Some(_) if !inj || n.found.load(Relaxed) => return Some((id, n)),
                Some(&Some((r, g))) => {
                    if let Some(rn) = self.get(r)
                        && rn.r#gen == g
                        && !rn.attached()
                    {
                        return Some((r, rn));
                    }
                }
                _ => {}
            }
        }
        if self.ghosts.is_empty() {
            return None;
        }
        let key = (parent, Name::new(name).ok()?);
        let id = *self.ghosts.get(&key)?;
        self.get(id)
            .filter(|n| inj || !self.moved_git(id, n))
            .map(|n| (id, n))
    }

    // the kernel moves a file only over what it has at the name itself, which can be an older one than it was shown
    // last: what had the name, one after the other
    #[cfg(any(target_os = "macos", test))]
    pub fn once_there(&self, parent: NodeId, name: &str) -> Vec<(NodeId, u64)> {
        let now = self.child(parent, name);
        let Some((id, n)) = now.and_then(|id| Some((id, self.get(id)?))) else {
            return Vec::new();
        };
        let line = n.line(id);
        let mut all = vec![(id, n.r#gen)];
        let mut at = 0;
        while let Some(&new) = all.get(at) {
            let over = self.shadows.get(&new.0).copied().flatten();
            let went = self.went.iter().filter(|w| w.new == new).map(|w| w.old);
            for old in over.into_iter().chain(went) {
                if !all.contains(&old) {
                    all.push(old);
                }
            }
            at += 1;
        }
        for (i, s) in self.slots.iter().enumerate().skip(1) {
            let old = i as NodeId + 1;
            let of = |n: &&GNode| !n.attached() && n.line(old) == line;
            let n = s.node.as_ref().filter(of);
            if let Some(old) = n.map(|n| (old, n.r#gen))
                && !all.contains(&old)
            {
                all.push(old);
            }
        }
        let had = |i, g| {
            let n = self.get(i).filter(|n| n.r#gen == g);
            i == id || n.is_some_and(|n| n.nlookup.load(Relaxed) > 0)
        };
        all.retain(|&(i, g)| had(i, g));
        all
    }

    // git expects a rename in .git to show at once, so only the injector still finds the old name
    fn moved_git(&self, id: NodeId, n: &GNode) -> bool {
        !self.deaf && n.domain == GDomain::GitRo && self.moving.contains_key(&id)
    }

    // a .git listing as its lookups see it: changes as they arrive, not as the injector has replayed them
    pub fn list_now(&self, dir: NodeId, out: &mut Vec<(NodeId, Option<Name>)>) -> bool {
        if self.deaf {
            return self.list(dir, out);
        }
        let Some(kids) = self.get(dir).and_then(|d| d.children.as_ref()) else {
            return false;
        };
        out.reserve(kids.len());
        for (name, &id) in kids {
            if let Some(n) = self.get(id)
                && n.vis != Vis::PendingDelete
            {
                let alias = n.parent != dir || n.name != *name;
                out.push((id, alias.then(|| name.clone())));
            }
        }
        true
    }

    // kernel-visible children of dir; ghosts carry the name they are still visible under
    pub fn list(&self, dir: NodeId, out: &mut Vec<(NodeId, Option<Name>)>) -> bool {
        let Some(kids) = self.get(dir).and_then(|d| d.children.as_ref()) else {
            return false;
        };
        out.reserve(kids.len());
        let linked = !self.links.is_empty();
        for (name, &id) in kids {
            if let Some(n) = self.get(id)
                && (!self.hidden(id, n) || self.shadows.contains_key(&id))
            {
                let alias = linked && (n.parent != dir || n.name != *name);
                out.push((id, alias.then(|| name.clone())));
            }
        }
        for ((p, name), &id) in &self.ghosts {
            if *p == dir && !name.as_str().starts_with(NEW_PREFIX) {
                out.push((id, Some(name.clone())));
            }
        }
        true
    }

    // whether anything is in dir, counting what is not listed as the kernel is still to be told of it. none: not loaded
    pub fn holds_any(&self, dir: NodeId) -> Option<bool> {
        let kids = self.get(dir)?.children.as_ref()?;
        let ghost =
            |(p, name): &(NodeId, Name)| *p == dir && !name.as_str().starts_with(NEW_PREFIX);
        Some(!kids.is_empty() || self.ghosts.keys().any(ghost))
    }

    pub fn path_of(&self, id: NodeId, out: &mut String) -> bool {
        self.path_with(id, out, false)
    }

    // the path as the kernel currently sees it, which differs from path_of during a pending move
    pub fn visible_path_of(&self, id: NodeId, out: &mut String) -> bool {
        self.path_with(id, out, true)
    }

    fn path_with(&self, id: NodeId, out: &mut String, visible: bool) -> bool {
        out.clear();
        let mut chain: [Option<&Name>; DEPTH_MAX] = [None; DEPTH_MAX];
        let mut k = 0;
        let mut cur = id;
        while cur != ROOT {
            let Some(n) = self.get(cur) else { return false };
            if visible && n.vis == Vis::PendingCreate {
                return false;
            }
            let (parent, name) = match self.moving.get(&cur) {
                Some((p, nm)) if visible => (*p, nm),
                _ => (n.parent, &n.name),
            };
            if parent == DETACHED || k >= DEPTH_MAX {
                return false;
            }
            chain[k] = Some(name);
            k += 1;
            cur = parent;
        }
        for (i, name) in chain[..k].iter().rev().flatten().enumerate() {
            if i > 0 {
                out.push('/');
            }
            out.push_str(name.as_str());
        }
        true
    }

    pub fn rel_path(&self, id: NodeId) -> Option<RelPath> {
        let mut s = String::new();
        if !self.path_of(id, &mut s) {
            return None;
        }
        RelPath::new(&s).ok()
    }

    pub fn resolve(&self, p: &RelPath) -> Option<NodeId> {
        let mut cur = ROOT;
        for c in p.components() {
            cur = self.child(cur, c)?;
        }
        Some(cur)
    }

    fn resolve_parent<'a>(&self, p: &'a RelPath) -> Option<(NodeId, &'a str)> {
        let (dir, name) = p.split_last()?;
        let mut cur = ROOT;
        for c in dir.split('/').filter(|c| !c.is_empty()) {
            cur = self.host_child(cur, c)?;
        }
        Some((cur, name))
    }

    // where a change from the host lands: a visible entry, else the stand-in of one being deleted
    fn host_child(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        if let Some(id) = self.child(parent, name) {
            return Some(id);
        }
        if self.buried.is_empty() {
            return None;
        }
        let key = (parent, Name::new(name).ok()?);
        self.buried.get(&key).map(|b| b.id)
    }

    fn host_resolve(&self, p: &RelPath) -> Option<NodeId> {
        let mut cur = ROOT;
        for c in p.components() {
            cur = self.host_child(cur, c)?;
        }
        Some(cur)
    }

    // the host moved something here that was not known by its old name
    pub fn lacks(&self, p: &RelPath) -> bool {
        let up = self.resolve_parent(p).and_then(|(d, _)| self.get(d));
        up.is_some_and(|d| d.attached() && d.children.is_some()) && self.host_resolve(p).is_none()
    }

    // changes whenever a change to the path would find something else there
    pub fn standing(&self, p: &RelPath) -> Standing {
        self.stood(self.host_resolve(p)?)
    }

    fn stood(&self, id: NodeId) -> Standing {
        self.get(id).map(|n| Stood {
            node: id,
            born: n.r#gen,
            ver: n.latest().1,
            waits: n.unacked.is_some(),
            leaving: n.vis == Vis::PendingDelete,
            hash: n.latest().0.hash,
        })
    }

    pub fn is_buried(&self, id: NodeId) -> bool {
        !self.buried.is_empty()
            && self.get(id).is_some_and(|n| {
                self.buried
                    .get(&(n.parent, n.name.clone()))
                    .is_some_and(|b| b.id == id)
            })
    }

    // the entry leaves the kernel's view at once; the answer to its delete discards or unburies the stand-in
    pub fn bury(&mut self, id: NodeId, parent: NodeId, name: &str) -> Option<(NodeId, u64)> {
        let (up, key, meta, ver, domain) = self
            .get(id)
            .map(|n| (n.parent, n.name.clone(), n.meta.clone(), n.ver, n.domain))?;
        // the host spoke of the name already: a done delete may not be the last word
        let word = self.get(id).and_then(|n| n.word.clone());
        let touched = word.as_ref().is_some_and(|w| !w.gone());
        let (meta, ver) = word.and_then(|w| w.holds).unwrap_or((meta, ver));
        let domain = if touched {
            self.place(up, key.as_str(), domain_of(&meta))
        } else {
            domain
        };
        let names: Vec<Name> = self
            .buried
            .keys()
            .filter(|(p, _)| *p == id)
            .map(|(_, n)| n.clone())
            .collect();
        let kids: Vec<(Name, Buried)> = names
            .into_iter()
            .filter_map(|n| self.buried.remove(&(id, n.clone())).map(|b| (n, b)))
            .collect();
        self.remove_at(id, parent, name);
        let mut node = GNode::fresh(up, key.clone(), meta, domain, Vis::Live);
        node.ver = ver;
        let stand = self.alloc(node);
        self.attached += 1;
        let told = u32::from(touched);
        let entry = Buried { id: stand, told };
        self.buried.insert((up, key), entry);
        for (n, b) in kids {
            if let Some(k) = self.get_mut(b.id) {
                k.parent = stand;
            }
            self.buried.insert((stand, n), b);
        }
        self.get(stand).map(|n| (stand, n.r#gen))
    }

    // a stand-in for what the host has at a name this guest already gave up
    pub fn stand_in(&mut self, path: &RelPath, meta: Meta) -> Option<(NodeId, u64)> {
        let (dir, name) = path.split_last()?;
        let up = self.resolve(&RelPath::new(dir).ok()?)?;
        let key = (up, Name::new(name).ok()?);
        if self.host_child(up, name).is_some() {
            return None;
        }
        let domain = self.place(up, name, domain_of(&meta));
        let id = self.alloc(GNode::fresh(up, key.1.clone(), meta, domain, Vis::Live));
        self.attached += 1;
        self.buried.insert(key, Buried { id, told: 0 });
        self.get(id).map(|n| (id, n.r#gen))
    }

    // None once the stand-in is gone; else what the host said of the path since, and its latest word
    pub fn buried_state(&self, at: (NodeId, u64)) -> Option<(Spoken, Meta)> {
        let n = self.get(at.0).filter(|n| n.r#gen == at.1)?;
        let b = self.buried.get(&(n.parent, n.name.clone()))?;
        let stood = Spoken {
            told: b.told,
            kids: n.children.as_ref().map_or(0, Children::len),
        };
        (b.id == at.0).then(|| (stood, n.meta.clone()))
    }

    // where the host has what is being deleted, as far as it told. None with something new at the name by now
    pub fn buried_path(&self, at: (NodeId, u64)) -> Option<RelPath> {
        self.buried_state(at)?;
        let n = self.get(at.0)?;
        if self.child(n.parent, n.name.as_str()).is_some() {
            return None;
        }
        match n.parent {
            ROOT => RelPath::root().join(&n.name).ok(),
            up => self.rel_path(up)?.join(&n.name).ok(),
        }
    }

    pub fn unbury(&mut self, at: (NodeId, u64)) -> Option<(NodeId, Name)> {
        self.buried_state(at)?;
        let (parent, name) = self.get(at.0).map(|n| (n.parent, n.name.clone()))?;
        let open = self
            .get(parent)
            .is_some_and(|p| p.attached() && p.children.is_some())
            && self.child(parent, name.as_str()).is_none();
        if !open {
            self.remove(at.0);
            return None;
        }
        self.buried.remove(&(parent, name.clone()));
        if let Some(k) = self.get_mut(parent).and_then(|p| p.children.as_mut()) {
            k.insert(name.clone(), at.0);
        }
        Some((parent, name))
    }

    pub fn discard_buried(&mut self, at: (NodeId, u64)) {
        if self.buried_state(at).is_some() {
            self.remove(at.0);
        }
    }

    pub fn refresh_buried(&mut self, at: (NodeId, u64), mut meta: Meta) {
        let Some((_, old)) = self.buried_state(at) else {
            return;
        };
        if meta.hash.is_none() && meta.size == old.size {
            meta.hash = old.hash;
        }
        let ver = self.get(at.0).map_or(0, |n| n.ver);
        self.update_buried(at.0, meta, ver);
    }

    fn update_buried(&mut self, id: NodeId, mut meta: Meta, ver: Seq) {
        let Some((parent, name)) = self.get(id).map(|n| (n.parent, n.name.clone())) else {
            return;
        };
        let domain = self.place(parent, name.as_str(), domain_of(&meta));
        if meta.kind != Kind::Dir {
            let kids: Vec<NodeId> = self
                .get(id)
                .and_then(|n| n.children.as_ref())
                .map(|k| k.values().copied().collect())
                .unwrap_or_default();
            for k in kids {
                self.remove(k);
            }
        }
        if let Some(n) = self.get_mut(id) {
            if meta.hash.is_none() && ver != 0 && n.ver == ver && n.meta.size == meta.size {
                meta.hash = n.meta.hash;
            }
            if meta.kind != Kind::Dir {
                n.children = None;
            } else if n.children.is_none() {
                n.children = Some(Children::default());
            }
            n.domain = domain;
            n.meta = meta;
        }
        // even a change that looks like nothing may be the entry made again after the delete landed
        if let Some(b) = self.buried.get_mut(&(parent, name)) {
            b.told = b.told.wrapping_add(1).max(1);
        }
    }

    // the host renamed something onto a name being deleted: it waits in the stand-in, not beside it
    fn rename_into_buried(&mut self, id: NodeId, stand: NodeId, fx: &mut Vec<Effect>) {
        self.finish_move(id, fx);
        let Some((fp, fname, meta, ver)) = self
            .get(id)
            .map(|n| (n.parent, n.name.clone(), n.meta.clone(), n.ver))
        else {
            return;
        };
        self.update_buried(stand, meta, ver);
        let replaced: Vec<NodeId> = self
            .get(stand)
            .and_then(|n| n.children.as_ref())
            .map(|k| k.values().copied().collect())
            .unwrap_or_default();
        for k in replaced {
            self.remove(k);
        }
        let kids = self
            .get_mut(id)
            .and_then(|n| n.children.as_mut())
            .map(std::mem::take)
            .unwrap_or_default();
        for &k in kids.values() {
            if let Some(n) = self.get_mut(k) {
                n.parent = stand;
            }
        }
        if let Some(n) = self.get_mut(stand) {
            n.ver = ver;
            if n.children.is_some() {
                n.children = Some(kids);
            }
        }
        self.detach(id, fx);
        if self.mounted {
            fx.push(Effect::InvalEntry(fp, fname));
            fx.push(Effect::InvalInode(fp));
        }
    }

    // the host moved the entry away from under its pending delete: it shows where it went
    fn move_buried(&mut self, id: NodeId, tp: NodeId, tname: Name, fx: &mut Vec<Effect>) {
        let Some((fp, fname)) = self.get(id).map(|n| (n.parent, n.name.clone())) else {
            return;
        };
        self.buried.remove(&(fp, fname));
        if let Some(old) = self.child(tp, tname.as_str()) {
            self.detach_at(old, tp, tname.as_str(), fx);
        }
        if let Some(k) = self.get_mut(tp).and_then(|p| p.children.as_mut()) {
            k.insert(tname.clone(), id);
        }
        if let Some(n) = self.get_mut(id) {
            n.parent = tp;
            n.name = tname.clone();
        }
        if self.mounted {
            fx.push(Effect::InvalEntry(tp, tname));
            fx.push(Effect::InvalInode(tp));
        }
    }

    // attached all the way up with no hidden ancestor, so the kernel can reach it by path
    fn reachable(&self, mut id: NodeId) -> bool {
        for _ in 0..=DEPTH_MAX {
            if id == ROOT {
                return true;
            }
            let Some(n) = self.get(id) else { return false };
            if !n.attached() || n.vis == Vis::PendingCreate || self.is_buried(id) {
                return false;
            }
            id = self.moving.get(&id).map_or(n.parent, |(p, _)| *p);
        }
        false
    }

    pub fn local_loaded(&self, id: NodeId) -> bool {
        idx(id)
            .and_then(|i| self.slots.get(i))
            .is_some_and(|s| s.local_loaded.load(Relaxed))
    }

    pub fn set_local_loaded(&self, id: NodeId) {
        if let Some(s) = idx(id).and_then(|i| self.slots.get(i)) {
            s.local_loaded.store(true, Relaxed);
        }
    }

    // the next look at the directory reads its guest-only entries anew
    pub fn unload_local(&self, id: NodeId) {
        if let Some(s) = idx(id).and_then(|i| self.slots.get(i)) {
            s.local_loaded.store(false, Relaxed);
        }
    }

    fn alloc(&mut self, mut node: GNode) -> NodeId {
        self.stamp += 1;
        let mark = self.epoch;
        if let Some(i) = self.free.pop()
            && let Some(s) = self.slots.get_mut(i)
        {
            s.r#gen += 1;
            node.r#gen = s.r#gen;
            s.node = Some(node);
            s.mark = mark;
            *s.local_loaded.get_mut() = false;
            return i as NodeId + 1;
        }
        node.r#gen = 1;
        self.slots.push(Slot {
            node: Some(node),
            r#gen: 1,
            mark,
            local_loaded: AtomicBool::new(false),
        });
        self.slots.len() as NodeId
    }

    fn release_slot(&mut self, id: NodeId) {
        if id == ROOT {
            return;
        }
        self.stamp += 1;
        // the next file of this number was not made here
        self.acked.remove(&id);
        if let Some(i) = idx(id)
            && let Some(s) = self.slots.get_mut(i)
            && s.node.take().is_some()
        {
            self.free.push(i);
        }
    }

    // returns DETACHED when parent is not an attached directory; an existing child of that name is replaced
    pub fn insert(
        &mut self,
        parent: NodeId,
        name: Name,
        meta: Meta,
        domain: GDomain,
        vis: Vis,
    ) -> NodeId {
        if !self
            .get(parent)
            .is_some_and(|p| p.attached() && p.children.is_some())
        {
            return DETACHED;
        }
        let domain = self.place(parent, name.as_str(), domain);
        if let Some(old) = self.child(parent, name.as_str()) {
            let mut fx = std::mem::take(&mut self.deferred);
            self.detach_at(old, parent, name.as_str(), &mut fx);
            self.deferred = fx;
        }
        let node = GNode::fresh(parent, name.clone(), meta, domain, vis);
        let id = self.alloc(node);
        if let Some(kids) = self.get_mut(parent).and_then(|p| p.children.as_mut()) {
            kids.insert(name, id);
        }
        self.attached += 1;
        id
    }

    // a guest mkdir the host answered after its own copy of the directory arrived keeps that node and its contents
    pub fn insert_dir(
        &mut self,
        parent: NodeId,
        name: Name,
        meta: Meta,
        domain: GDomain,
    ) -> NodeId {
        let domain = self.place(parent, name.as_str(), domain);
        if let Some(id) = self.child(parent, name.as_str())
            && !self.moving.contains_key(&id)
            && let Some(n) = self.get_mut(id)
            && n.is_dir()
            && n.domain == domain
        {
            n.meta = meta;
            n.vis = Vis::Live;
            return id;
        }
        self.insert(parent, name, meta, domain, Vis::Live)
    }

    // unlinks id and its subtree; slots the kernel still references stay until forget
    fn detach(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if id == ROOT {
            return;
        }
        let (parent, name) = match self.get(id) {
            Some(n) if n.attached() => (n.parent, n.name.clone()),
            _ => return,
        };
        if let Some(kids) = self.get_mut(parent).and_then(|p| p.children.as_mut())
            && kids.get(name.as_str()) == Some(&id)
        {
            kids.remove(name.as_str());
        }
        if self.is_buried(id) {
            self.buried.remove(&(parent, name.clone()));
        }
        if self.is_aside(id) {
            self.aside.remove(&(parent, name));
        }
        let mut stack = std::mem::take(&mut self.stack);
        stack.clear();
        stack.push(id);
        while let Some(x) = stack.pop() {
            if let Some((p, name)) = self.moving.remove(&x) {
                self.ghosts.remove(&(p, name.clone()));
                self.unshadow(x);
                // the kernel has not heard of its move and never will
                if self.mounted && !name.as_str().starts_with(NEW_PREFIX) {
                    fx.push(Effect::InvalEntry(p, name));
                    fx.push(Effect::InvalInode(p));
                }
            }
            if !self.buried.is_empty() {
                let names: Vec<Name> = self
                    .buried
                    .keys()
                    .filter(|(p, _)| *p == x)
                    .map(|(_, n)| n.clone())
                    .collect();
                for n in names {
                    if let Some(b) = self.buried.remove(&(x, n)) {
                        stack.push(b.id);
                    }
                }
            }
            if !self.aside.is_empty() {
                self.aside.retain(|(p, _), id| {
                    let goes = *p == x;
                    if goes {
                        stack.push(*id);
                    }
                    !goes
                });
            }
            let Some(n) = self.get_mut(x) else { continue };
            if !n.attached() {
                continue;
            }
            n.parent = DETACHED;
            n.vis = Vis::Live;
            let kids = n.children.as_mut().map(std::mem::take);
            if *n.open.get_mut() == 0
                && let Some(v) = n.read_ver.take()
            {
                fx.push(Effect::Unpin(v.hash));
            }
            let free = *n.nlookup.get_mut() == 0 && *n.open.get_mut() == 0;
            self.attached = self.attached.saturating_sub(1);
            self.drop_links(x);
            if let Some(k) = kids {
                for (name, kid) in k {
                    if !self.drop_alias(kid, x, name.as_str()) {
                        stack.push(kid);
                    }
                }
            }
            if free {
                self.release_slot(x);
            }
        }
        self.stack = stack;
    }

    // removes one name of a node; the node itself goes only with its last name
    fn detach_at(&mut self, id: NodeId, parent: NodeId, name: &str, fx: &mut Vec<Effect>) {
        if !self.drop_alias(id, parent, name) {
            self.detach(id, fx);
        }
    }

    pub fn remove_at(&mut self, id: NodeId, parent: NodeId, name: &str) {
        let mut fx = std::mem::take(&mut self.deferred);
        self.detach_at(id, parent, name, &mut fx);
        self.deferred = fx;
    }

    pub fn has_links(&self, id: NodeId) -> bool {
        self.links.contains_key(&id)
    }

    // a hard link in the overlay: one more name for an attached non-directory node
    pub fn add_link(&mut self, id: NodeId, parent: NodeId, name: Name) -> bool {
        let ok = self.get(id).is_some_and(|n| n.attached() && !n.is_dir())
            && self
                .get(parent)
                .is_some_and(|p| p.attached() && p.children.is_some())
            && self.child(parent, name.as_str()).is_none();
        if !ok {
            return false;
        }
        if let Some(k) = self.get_mut(parent).and_then(|p| p.children.as_mut()) {
            k.insert(name.clone(), id);
        }
        self.links.entry(id).or_default().push((parent, name));
        true
    }

    // true when (parent, name) was one of several names of id and only that name went away
    fn drop_alias(&mut self, id: NodeId, parent: NodeId, name: &str) -> bool {
        let Some(mut extra) = self.links.remove(&id) else {
            return false;
        };
        let primary = self
            .get(id)
            .is_some_and(|n| n.parent == parent && n.name.as_str() == name);
        let gone = if primary {
            // the first other name still present in its directory becomes the node's own
            let mut next = None;
            while !extra.is_empty() {
                let (p, nm) = extra.remove(0);
                if self.child(p, nm.as_str()) == Some(id)
                    && self.get(p).is_some_and(|d| d.attached())
                {
                    next = Some((p, nm));
                    break;
                }
            }
            match next {
                Some((p, nm)) => {
                    if let Some(n) = self.get_mut(id) {
                        n.parent = p;
                        n.name = nm;
                    }
                    true
                }
                None => false,
            }
        } else {
            let at = extra
                .iter()
                .position(|(p, nm)| *p == parent && nm.as_str() == name);
            at.map(|i| extra.remove(i)).is_some()
        };
        if gone
            && let Some(k) = self.get_mut(parent).and_then(|p| p.children.as_mut())
            && k.get(name) == Some(&id)
        {
            k.remove(name);
        }
        if !extra.is_empty() {
            self.links.insert(id, extra);
        }
        gone
    }

    // a node going away takes its other names with it
    fn drop_links(&mut self, id: NodeId) {
        let Some(extra) = self.links.remove(&id) else {
            return;
        };
        for (p, nm) in extra {
            if let Some(k) = self.get_mut(p).and_then(|d| d.children.as_mut())
                && k.get(nm.as_str()) == Some(&id)
            {
                k.remove(nm.as_str());
            }
        }
    }

    // renameat2(RENAME_EXCHANGE) of two overlay names
    pub fn exchange(&mut self, a: (NodeId, NodeId, &Name), b: (NodeId, NodeId, &Name)) -> bool {
        let ((ia, pa, na), (ib, pb, nb)) = (a, b);
        let ok = self.child(pa, na.as_str()) == Some(ia)
            && self.child(pb, nb.as_str()) == Some(ib)
            && ia != ib
            && !self.is_within(pb, ia)
            && !self.is_within(pa, ib);
        if !ok {
            return false;
        }
        if let Some(k) = self.get_mut(pa).and_then(|p| p.children.as_mut()) {
            k.insert(na.clone(), ib);
        }
        if let Some(k) = self.get_mut(pb).and_then(|p| p.children.as_mut()) {
            k.insert(nb.clone(), ia);
        }
        self.rename_name(ia, (pa, na), (pb, nb.clone()));
        self.rename_name(ib, (pb, nb), (pa, na.clone()));
        true
    }

    // points whichever name of id was (from) at (to); the children maps are the caller's
    fn rename_name(&mut self, id: NodeId, from: (NodeId, &Name), to: (NodeId, Name)) {
        if let Some(extra) = self.links.get_mut(&id)
            && let Some(e) = extra
                .iter_mut()
                .find(|(p, nm)| *p == from.0 && nm == from.1)
        {
            *e = to;
            return;
        }
        if let Some(n) = self.get_mut(id) {
            n.parent = to.0;
            n.name = to.1;
        }
    }

    pub fn remove(&mut self, id: NodeId) {
        let mut fx = std::mem::take(&mut self.deferred);
        self.detach(id, &mut fx);
        self.deferred = fx;
    }

    pub fn take_deferred(&mut self, fx: &mut Vec<Effect>) {
        fx.append(&mut self.deferred);
    }

    pub fn forget(&mut self, id: NodeId, n: u64) {
        if id == ROOT {
            return;
        }
        let Some(node) = self.get_mut(id) else { return };
        let left = node.nlookup.get_mut();
        *left = left.saturating_sub(n);
        self.reap(id);
    }

    // true when this forget took a node nothing else holds to zero; reap() then frees it under the write lock
    pub fn drop_lookups(&self, id: NodeId, n: u64) -> bool {
        if id == ROOT {
            return false;
        }
        let Some(node) = self.get(id) else {
            return false;
        };
        // fetch_update is deprecated and try_update is past the msrv
        let mut cur = node.nlookup.load(Relaxed);
        loop {
            match node
                .nlookup
                .compare_exchange_weak(cur, cur.saturating_sub(n), Relaxed, Relaxed)
            {
                Ok(_) => break,
                Err(seen) => cur = seen,
            }
        }
        cur.saturating_sub(n) == 0 && node.open.load(Relaxed) == 0 && !node.attached()
    }

    pub fn add_lookup(&self, id: NodeId) {
        if let Some(n) = self.get(id) {
            n.nlookup.fetch_add(1, Relaxed);
        }
    }

    // counted under the read lock like nlookup, so opens and closes never take the write lock
    pub fn add_open(&self, id: NodeId) {
        if let Some(n) = self.get(id) {
            n.open.fetch_add(1, Relaxed);
            self.note(id);
        }
    }

    // from its first open on the kernel can have noted a date for it. one being written to gets a new one all the time
    pub fn note(&self, id: NodeId) {
        let kept = |n: &&GNode| self.replaces && !n.is_dir() && n.staging.is_none();
        if let Some(n) = self.get(id).filter(kept) {
            n.noted.store(true, Relaxed);
        }
    }

    // the date and length it is told of from now on, which the kernel gave it, or takes as it holds the file open. with
    // no date, those it asks for next
    pub fn tell(&mut self, id: NodeId, (date, size): (i64, u64)) {
        let replaces = self.replaces;
        if let Some(n) = self.get_mut(id).filter(|n| replaces && !n.is_dir()) {
            (*n.sized.get_mut(), *n.dated.get_mut()) = (size, date);
            (*n.stale.get_mut(), *n.noted.get_mut()) = (false, true);
        }
    }

    // true when that was the last open of a node nothing else holds; reap() then frees it under the write lock
    pub fn drop_open(&self, id: NodeId) -> bool {
        let Some(n) = self.get(id) else { return false };
        let mut was = n.open.load(Relaxed);
        while was > 0 {
            match n.open.compare_exchange_weak(was, was - 1, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(v) => was = v,
            }
        }
        was <= 1 && n.nlookup.load(Relaxed) == 0 && !n.attached()
    }

    pub fn reap(&mut self, id: NodeId) {
        let Some(n) = self.get_mut(id) else { return };
        let known = *n.open.get_mut() > 0 || *n.nlookup.get_mut() > 0 || n.stands_in;
        if !known && !n.attached() {
            self.release_slot(id);
        }
    }

    // entries of one directory go to another where their names are free
    fn adopt(&mut self, into: NodeId, from: NodeId, fx: &mut Vec<Effect>) {
        for (name, k) in self.kids(from) {
            let goes = self.child(into, name.as_str()).is_none()
                && self
                    .get(k)
                    .is_some_and(|n| n.parent == from && n.vis != Vis::PendingDelete);
            if goes {
                self.carry(k, from, into, &name, fx);
            }
        }
    }

    // the host already told that the entry left its name
    pub fn left(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|n| {
            n.vis == Vis::PendingDelete
                || n.word.as_ref().is_some_and(Word::gone)
                || matches!(n.renaming, Renaming::Gone | Renaming::Remade)
        })
    }

    // a directory rename that got no answer landed after all: what waits in the directory goes along.
    // false when the host does not show it so
    pub fn follow_move(&mut self, from: &RelPath, to: &RelPath, fx: &mut Vec<Effect>) -> bool {
        let (Some(old), Some(new)) = (self.resolve(from), self.resolve(to)) else {
            return false;
        };
        let dirs = [old, new]
            .iter()
            .all(|&d| self.get(d).is_some_and(GNode::is_dir));
        if !dirs || !self.left(old) {
            return false;
        }
        let whole = self.get_mut(old).is_some_and(|n| {
            let gone = n.renaming == Renaming::Gone;
            if gone {
                n.renaming = Renaming::No;
            }
            gone
        });
        self.take_waiting(new, old, fx);
        // the rest of what the host had in it went with it
        if whole {
            self.remove_settled(old, fx);
        }
        self.take_rest(new, old, fx);
        fx.push(Effect::InvalInode(old));
        fx.push(Effect::InvalInode(new));
        self.prune(old, fx);
        true
    }

    // what waits in a directory, or is being written, goes to the one the host has its entries in by now. what the host
    // listed there under the same names can be the very files, so it meets them as if it was told of now
    fn take_waiting(&mut self, new: NodeId, old: NodeId, fx: &mut Vec<Effect>) {
        for (name, k) in self.kids(old) {
            let Some(theirs) = self.child(new, name.as_str()) else {
                if self.get(k).is_some_and(|n| n.domain == GDomain::Local) {
                    self.carry(k, old, new, &name, fx);
                }
                continue;
            };
            let kind = |id| self.get(id).map(|n| n.meta.kind);
            let alike = kind(k) == kind(theirs);
            if alike && kind(k) == Some(Kind::Dir) {
                self.take_waiting(theirs, k, fx);
                continue;
            }
            // one the host has now as well loses to that
            if self.get(k).is_some_and(|n| n.domain == GDomain::Local) {
                let up = self.rel_path(new);
                let path = up.and_then(|p| p.join(&name).ok());
                fx.extend(path.map(Effect::LocalDiscarded));
                continue;
            }
            let waits = self.holds_waiting(k);
            let goes = self.get(k).is_some_and(|n| n.vis != Vis::PendingDelete);
            let holds = self.get(theirs).map(GNode::latest);
            let holds = holds.map(|(m, ver)| (m.clone(), ver));
            let Some((meta, ver)) = holds.filter(|_| goes && (waits || self.in_hand(k))) else {
                continue;
            };
            let settled = !self.holds_waiting(theirs) && !self.in_hand(theirs);
            if alike && settled {
                self.detach_at(theirs, new, name.as_str(), fx);
                self.carry(k, old, new, &name, fx);
                fx.push(Effect::InvalEntry(new, name.clone()));
                self.upsert_at(new, name.as_str(), meta, ver, fx);
            } else if waits {
                // both cannot be right, and it is told when the host refuses what was made here
                if !self.waits(k) {
                    self.remove_settled(k, fx);
                }
                self.carry_aside(k, old, new, &name, fx);
                if settled {
                    self.told_of_aside(new, name.as_str(), &meta, ver, fx);
                }
            }
        }
    }

    // the same for what waits under names the host has nothing at
    fn take_rest(&mut self, new: NodeId, old: NodeId, fx: &mut Vec<Effect>) {
        for (name, k) in self.kids(old) {
            let dir = |id| self.get(id).is_some_and(GNode::is_dir);
            match self.child(new, name.as_str()) {
                Some(theirs) if dir(k) && dir(theirs) => self.take_rest(theirs, k, fx),
                None if self.holds_waiting(k) => self.carry(k, old, new, &name, fx),
                _ => {}
            }
        }
        self.take_hidden(new, old, fx);
        // the host answered for the directory before it was sent the rename
        if let Some(n) = self.get_mut(old) {
            n.unacked = None;
        }
    }

    // and for what is out of view in it: entries behind the host's own, and those being deleted
    fn take_hidden(&mut self, new: NodeId, old: NodeId, fx: &mut Vec<Effect>) {
        let of = |(p, name): &(NodeId, Name)| (*p == old).then(|| name.clone());
        let behind: Vec<Name> = self.aside.keys().filter_map(of).collect();
        let deleted: Vec<Name> = self.buried.keys().filter_map(of).collect();
        for name in behind {
            let Some(k) = self.aside.remove(&(old, name.clone())) else {
                continue;
            };
            self.carry_aside(k, old, new, &name, fx);
            if self.child(new, name.as_str()).is_none() {
                self.bring_back(k, fx);
            }
        }
        for name in deleted {
            let there = self.buried.contains_key(&(new, name.clone()));
            let Some(b) = self.buried.get(&(old, name.clone())).copied() else {
                continue;
            };
            if there {
                self.remove(b.id);
                continue;
            }
            self.buried.remove(&(old, name.clone()));
            if let Some(n) = self.get_mut(b.id) {
                n.parent = new;
            }
            self.buried.insert((new, name.clone()), b);
            if let Some(theirs) = self.child(new, name.as_str())
                && !self.holds_waiting(theirs)
                && !self.in_hand(theirs)
            {
                self.rename_into_buried(theirs, b.id, fx);
            }
        }
    }

    fn kids(&self, dir: NodeId) -> Vec<(Name, NodeId)> {
        let kids = self.get(dir).and_then(|n| n.children.as_ref());
        kids.map(|k| k.iter().map(|(n, &c)| (n.clone(), c)).collect())
            .unwrap_or_default()
    }

    // an entry leaves a directory for the same name in another
    fn carry(&mut self, k: NodeId, from: NodeId, into: NodeId, name: &Name, fx: &mut Vec<Effect>) {
        if let Some(c) = self.get_mut(from).and_then(|n| n.children.as_mut()) {
            c.remove(name.as_str());
        }
        if let Some(c) = self.get_mut(into).and_then(|n| n.children.as_mut()) {
            c.insert(name.clone(), k);
        }
        if let Some(n) = self.get_mut(k) {
            n.parent = into;
            // the event that was to show it names the directory it was in
            if n.vis == Vis::PendingCreate {
                n.vis = Vis::Live;
                fx.push(Effect::InvalEntry(into, name.clone()));
            }
        }
    }

    // the same for one that is to stand behind what the host has at that name
    fn carry_aside(
        &mut self,
        k: NodeId,
        from: NodeId,
        into: NodeId,
        name: &Name,
        fx: &mut Vec<Effect>,
    ) {
        if self.child(from, name.as_str()) == Some(k)
            && let Some(c) = self.get_mut(from).and_then(|n| n.children.as_mut())
        {
            c.remove(name.as_str());
        }
        if let Some(n) = self.get_mut(k) {
            (n.parent, n.vis) = (into, Vis::Live);
        }
        if let Some(was) = self.aside.insert((into, name.clone()), k) {
            self.detach(was, fx);
        }
    }

    // guest-originated rename of the name `from` after the host (or the overlay) accepted it
    // the directory holds what the host listed for it under another node, and what still waits here
    fn take_listing(&mut self, dir: NodeId, listed: NodeId, fx: &mut Vec<Effect>) {
        for (name, k) in self.kids(dir) {
            let theirs = self.child(listed, name.as_str());
            let there = theirs.and_then(|t| self.get(t));
            let holds = there.map(|n| (n.meta.clone(), n.ver));
            if !self.holds_waiting(k) {
                if self.get(k).is_none_or(|n| n.domain == GDomain::Local) {
                    continue;
                }
                let (Some(t), Some((meta, ver))) = (theirs, holds) else {
                    self.detach(k, fx);
                    continue;
                };
                let k = self.update(k, dir, name.as_str(), meta, ver, fx);
                // without the number the host gave it, a file still to be hashed passes for one it never heard of
                if let Some(n) = k.and_then(|k| self.get_mut(k)) {
                    n.ver = ver;
                }
                if let Some(k) = k.filter(|_| self.get(t).is_some_and(GNode::is_dir)) {
                    self.take_listing(k, t, fx);
                }
                continue;
            }
            // what the host said of the old name was of this one
            if let Some(w) = self.get_mut(k).and_then(|n| n.word.as_mut()) {
                w.holds = holds;
            }
            if let Some(t) = theirs
                && [k, t]
                    .iter()
                    .all(|&d| self.get(d).is_some_and(GNode::is_dir))
            {
                self.take_listing(k, t, fx);
            }
        }
        self.adopt(dir, listed, fx);
    }

    // what a directory holds that the host once told of, each with the number it had then
    fn settled_below(&self, dir: NodeId) -> Vec<Stood> {
        let (mut walk, mut out) = (vec![dir], Vec::new());
        while let Some(x) = walk.pop() {
            for &k in self
                .get(x)
                .into_iter()
                .flat_map(|n| n.children.iter())
                .flatten()
                .map(|(_, k)| k)
            {
                if let Some(n) = self.get(k)
                    && n.domain != GDomain::Local
                    && !self.waits(k)
                {
                    out.extend(self.stood(k));
                    walk.push(k);
                }
            }
        }
        out
    }

    pub fn take_unsure(&mut self) -> Vec<Stood> {
        std::mem::take(&mut self.unsure)
    }

    // where it is, if the host has said nothing of it since
    pub fn still_stands(&self, was: &Stood) -> Option<RelPath> {
        (self.stood(was.node).as_ref() == Some(was)).then(|| self.rel_path(was.node))?
    }

    // the host's word that an entry is gone, wherever it is by now
    pub fn remove_told(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        self.remove_settled(id, fx);
    }

    pub fn relink(
        &mut self,
        id: NodeId,
        from: (NodeId, &str),
        to_parent: NodeId,
        to: Name,
    ) -> bool {
        if id == ROOT
            || !self
                .get(to_parent)
                .is_some_and(|p| p.attached() && p.children.is_some())
        {
            return false;
        }
        let (fp, fname) = match self.get(id) {
            Some(n) if n.attached() => (n.parent, n.name.clone()),
            _ => return false,
        };
        if self.is_within(to_parent, id) {
            return false;
        }
        let mut fx = std::mem::take(&mut self.deferred);
        self.finish_move(id, &mut fx);
        let mut gone = self
            .get(id)
            .is_some_and(|n| n.renaming == Renaming::Gone && n.is_dir());
        if let Some(old) = self.child(to_parent, to.as_str())
            && old != id
        {
            // the host told of the move before it answered for it, and lists there what it moved
            let listed = |t: &Self| {
                let kids = t.get(old).and_then(|n| n.children.as_ref());
                kids.is_some_and(|k| !k.is_empty())
            };
            if self.left(id) && self.get(id).is_some_and(GNode::is_dir) && listed(self) {
                self.take_listing(id, old, &mut fx);
                gone = false;
            }
            // the kernel can still be opening it by that name
            let file = |n: &&GNode| !n.is_dir();
            let was = self.get(old).filter(file).map(|n| (old, n.r#gen));
            self.detach_at(old, to_parent, to.as_str(), &mut fx);
            if let Some(was) = was {
                self.gone(was, id);
            }
        }
        self.deferred = fx;
        // it was gone before the move then, and what was moved is another one the host has yet to tell of
        if gone {
            self.unsure = self.settled_below(id);
        }
        let alias = (fp, fname.as_str()) != from
            && self.links.get(&id).is_some_and(|v| {
                v.iter()
                    .any(|(p, nm)| *p == from.0 && nm.as_str() == from.1)
            });
        if alias {
            if let Some(k) = self.get_mut(from.0).and_then(|p| p.children.as_mut())
                && k.get(from.1) == Some(&id)
            {
                k.remove(from.1);
            }
            if let Some(k) = self.get_mut(to_parent).and_then(|p| p.children.as_mut()) {
                k.insert(to.clone(), id);
            }
            if let Some(e) = self.links.get_mut(&id).and_then(|v| {
                v.iter_mut()
                    .find(|(p, nm)| *p == from.0 && nm.as_str() == from.1)
            }) {
                *e = (to_parent, to);
            }
            return true;
        }
        if let Some(k) = self.get_mut(fp).and_then(|p| p.children.as_mut()) {
            k.remove(fname.as_str());
        }
        if let Some(k) = self.get_mut(to_parent).and_then(|p| p.children.as_mut()) {
            k.insert(to.clone(), id);
        }
        if let Some(n) = self.get_mut(id) {
            n.parent = to_parent;
            n.name = to;
            n.put = Some(n.others);
            // what the host said of the old name, when the rename landed on a lost link, is not of this entry. nor is
            // an event of its making there to come
            if matches!(n.vis, Vis::PendingDelete | Vis::PendingCreate) {
                n.vis = Vis::Live;
            }
            n.word = n.word.take().filter(|w| !w.gone());
        }
        true
    }

    // true when a equals b or lies inside b
    pub fn is_within(&self, mut a: NodeId, b: NodeId) -> bool {
        for _ in 0..=DEPTH_MAX {
            if a == b {
                return true;
            }
            if a == ROOT || a == DETACHED {
                return false;
            }
            match self.get(a) {
                Some(n) => a = n.parent,
                None => return false,
            }
        }
        true
    }

    fn finish_move(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if let Some((p, name)) = self.moving.remove(&id) {
            self.ghosts.remove(&(p, name.clone()));
            self.unshadow(id);
            fx.push(Effect::InvalEntry(p, name));
            fx.push(Effect::InvalInode(p));
        }
    }

    pub fn apply(&mut self, c: &Change, fx: &mut Vec<Effect>) {
        fx.append(&mut self.deferred);
        match c {
            Change::Upsert { path, meta, ver } => {
                if let Some((p, name)) = self.resolve_parent(path) {
                    self.upsert_at(p, name, meta.clone(), *ver, fx);
                }
            }
            Change::Remove { path } => {
                if let Some(id) = self.host_resolve(path) {
                    self.remove_settled(id, fx);
                }
                self.uncover(path, fx);
            }
            Change::Rename { from, to } => {
                self.rename(from, to, fx);
                self.uncover(from, fx);
            }
        }
    }

    fn waits(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|n| n.unacked.is_some())
    }

    // the host has nothing at a name being deleted: its stand-in stays, or what the host tells of the
    // past would show the entry again
    fn hollow(&mut self, stand: NodeId, fx: &mut Vec<Effect>) {
        let kids: Vec<NodeId> = self
            .get(stand)
            .and_then(|n| n.children.as_ref())
            .map(|k| k.values().copied().collect())
            .unwrap_or_default();
        for k in kids {
            self.detach(k, fx);
        }
        let key = self.get(stand).map(|n| (n.parent, n.name.clone()));
        if let Some(b) = key.and_then(|k| self.buried.get_mut(&k)) {
            b.told = b.told.wrapping_add(1).max(1);
        }
    }

    // a file with a copy somebody here writes to, or is about to
    fn in_hand(&self, id: NodeId) -> bool {
        self.get(id).is_some_and(|n| {
            n.meta.kind == Kind::File
                && n.domain != GDomain::Local
                && (n.staging.is_some() || n.turn.load(Relaxed))
        })
    }

    fn holds_written(&self, id: NodeId) -> bool {
        let mut walk = vec![id];
        while let Some(x) = walk.pop() {
            let Some(n) = self.get(x) else { continue };
            if n.staging.is_some() && n.domain != GDomain::Local {
                return true;
            }
            walk.extend(n.children.iter().flatten().map(|(_, &k)| k));
        }
        false
    }

    // the entry or something below it waits for the host to answer for it, or for its delete
    fn holds_waiting(&self, id: NodeId) -> bool {
        let mut walk = vec![id];
        while let Some(x) = walk.pop() {
            let Some(n) = self.get(x) else { continue };
            if n.unacked.is_some() {
                return true;
            }
            walk.extend(n.children.iter().flatten().map(|(_, &k)| k));
            if self.buried.keys().any(|(p, _)| *p == x) {
                return true;
            }
            let behind = self.aside.iter().filter(|((p, _), _)| *p == x);
            walk.extend(behind.map(|(_, &k)| k));
        }
        false
    }

    // the host has nothing at the entry any more. what was made here and not answered for lands after
    // that, so it stays, and so do the directories it is in until it is known what becomes of it
    fn remove_settled(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if self.is_buried(id) {
            return self.hollow(id, fx);
        }
        if let Some(n) = self.get_mut(id)
            && n.renaming != Renaming::No
        {
            n.renaming = Renaming::Gone;
            return;
        }
        // while a new link tells of what changed, the rename of a folder that is written in can turn out to have landed
        if !self.holds_waiting(id) && !(self.catching_up && self.holds_written(id)) {
            return self.remove_node(id, fx);
        }
        let sure = self.catching_up;
        let Some(n) = self.get_mut(id) else { return };
        n.gone_there(sure);
        let kids: Vec<NodeId> = n.children.iter().flatten().map(|(_, &k)| k).collect();
        for k in kids {
            if self.get(k).is_some_and(|c| c.parent == id) {
                self.remove_settled(k, fx);
            }
        }
    }

    // directories the host no longer has go once nothing in them waits
    pub fn prune(&mut self, mut id: NodeId, fx: &mut Vec<Effect>) {
        while id != ROOT {
            let aside = self.is_aside(id);
            let left = self.get(id).filter(|n| {
                let gone = aside || n.word.as_ref().is_some_and(Word::gone);
                n.attached() && n.is_dir() && gone
            });
            let Some(up) = left.map(|n| n.parent) else {
                return;
            };
            if self.holds_waiting(id) || self.holds_written(id) {
                return;
            }
            if aside {
                self.detach(id, fx);
                return;
            }
            self.remove_node(id, fx);
            id = up;
        }
    }

    // the same for the one set aside that `id` is in
    pub fn prune_aside(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        let mut at = self.get(id).map(|n| n.parent);
        while let Some(up) = at.filter(|&up| up != ROOT && !self.aside.is_empty()) {
            if self.is_aside(up) {
                return self.prune(up, fx);
            }
            at = self.get(up).map(|n| n.parent);
        }
    }

    pub fn is_aside(&self, id: NodeId) -> bool {
        self.get(id)
            .is_some_and(|n| self.aside.get(&(n.parent, n.name.clone())) == Some(&id))
    }

    fn set_aside(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        let Some((parent, name)) = self.get(id).map(|n| (n.parent, n.name.clone())) else {
            return;
        };
        if let Some(k) = self.get_mut(parent).and_then(|p| p.children.as_mut()) {
            k.remove(name.as_str());
        }
        if let Some(old) = self.aside.insert((parent, name), id) {
            self.detach(old, fx);
        }
    }

    // the entry made here takes its name back from what the host had there
    pub fn bring_back(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if !self.is_aside(id) {
            return;
        }
        let Some((parent, name)) = self.get(id).map(|n| (n.parent, n.name.clone())) else {
            return;
        };
        let theirs = self.child(parent, name.as_str());
        // what was made in theirs and still waits is told of when the host refuses it
        let kept = theirs.filter(|&t| self.holds_waiting(t));
        if let Some(t) = theirs.filter(|_| kept.is_none()) {
            self.detach_at(t, parent, name.as_str(), fx);
        }
        let at = (parent, name.clone());
        match kept {
            Some(t) => self.aside.insert(at, t),
            None => self.aside.remove(&at),
        };
        if let Some(k) = self.get_mut(parent).and_then(|p| p.children.as_mut()) {
            k.insert(name.clone(), id);
        }
        if self.mounted {
            fx.push(Effect::InvalEntry(parent, name));
            fx.push(Effect::InvalInode(parent));
        }
    }

    // the host's entry left a name one made here stood behind
    fn uncover(&mut self, path: &RelPath, fx: &mut Vec<Effect>) {
        if self.aside.is_empty() {
            return;
        }
        let Some((parent, name)) = self.resolve_parent(path) else {
            return;
        };
        let Ok(key) = Name::new(name).map(|n| (parent, n)) else {
            return;
        };
        let left = self
            .child(parent, name)
            .and_then(|c| self.get(c))
            .is_none_or(|n| n.vis == Vis::PendingDelete);
        if left && let Some(&id) = self.aside.get(&key) {
            self.bring_back(id, fx);
            let sure = self.catching_up;
            if let Some(n) = self.get_mut(id) {
                n.word = Some(Word::new(None, sure));
            }
            self.prune(id, fx);
        }
    }

    // notes what the host has at the name of an entry made here; false when the entry does not wait
    // for an answer or the two cannot both be right
    fn overheard(&mut self, id: NodeId, meta: &Meta, ver: Seq) -> bool {
        let sure = self.catching_up;
        let Some(n) = self.get_mut(id) else {
            return false;
        };
        let stays = n.unacked.is_some() && n.agrees(meta);
        if stays {
            n.word = Some(Word::new(Some((meta.clone(), ver)), sure));
        }
        stays
    }

    // the same for an entry the host's own stands in front of; when that becomes what was made here, it steps back
    fn told_of_aside(
        &mut self,
        parent: NodeId,
        name: &str,
        meta: &Meta,
        ver: Seq,
        fx: &mut Vec<Effect>,
    ) {
        let sure = self.catching_up;
        if self.aside.is_empty() {
            return;
        }
        let at = Name::new(name).ok().map(|n| (parent, n));
        let Some(&id) = at.and_then(|at| self.aside.get(&at)) else {
            return;
        };
        if self.get(id).is_some_and(|n| n.agrees(meta)) {
            self.bring_back(id, fx);
        } else if let Some(n) = self.get_mut(id) {
            n.word = Some(Word::new(Some((meta.clone(), ver)), sure));
        }
    }

    fn upsert_at(
        &mut self,
        parent: NodeId,
        name: &str,
        meta: Meta,
        ver: Seq,
        fx: &mut Vec<Effect>,
    ) -> Option<NodeId> {
        self.told_of_aside(parent, name, &meta, ver, fx);
        // a file or link made here stays as it is until the host has answered for it
        if let Some(id) = self.child(parent, name)
            && self.overheard(id, &meta, ver)
            && meta.kind != Kind::Dir
        {
            return Some(id);
        }
        let id = self.upsert_node(parent, name, meta, ver, fx)?;
        if let Some(n) = self.get_mut(id)
            && n.held.is_none()
        {
            n.ver = ver;
        }
        Some(id)
    }

    fn upsert_node(
        &mut self,
        parent: NodeId,
        name: &str,
        meta: Meta,
        ver: Seq,
        fx: &mut Vec<Effect>,
    ) -> Option<NodeId> {
        if !self
            .get(parent)
            .is_some_and(|p| p.attached() && p.children.is_some())
        {
            return None;
        }
        match self.host_child(parent, name) {
            Some(id) if self.is_buried(id) => {
                self.update_buried(id, meta, ver);
                Some(id)
            }
            Some(id) => self.update(id, parent, name, meta, ver, fx),
            None => {
                let nm = Name::new(name).ok()?;
                let show = self.mounted && self.reachable(parent);
                let dir = meta.kind == Kind::Dir;
                let domain = domain_of(&meta);
                let made = self.made_by_injector(parent, name, domain);
                let vis = if show && made {
                    Vis::PendingCreate
                } else {
                    Vis::Live
                };
                let id = self.insert(parent, nm.clone(), meta, domain, vis);
                if id == DETACHED {
                    return None;
                }
                if self.mounted {
                    fx.push(Effect::InvalInode(parent));
                    if let Some(n) = self.get_mut(id) {
                        n.edited = true;
                    }
                }
                if show {
                    fx.push(Effect::Synth(if made {
                        Synth::Create {
                            parent,
                            name: nm,
                            dir,
                        }
                    } else {
                        Synth::Attrib { node: id }
                    }));
                }
                Some(id)
            }
        }
    }

    // what a directory held went when the host removed it, whatever it has in the one it made there since
    fn told_while_renamed(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        let Some(n) = self.get_mut(id) else { return };
        let gone = n.renaming == Renaming::Gone;
        n.renaming = match n.renaming {
            Renaming::No => return,
            Renaming::Sent | Renaming::Told => Renaming::Told,
            Renaming::Gone | Renaming::Remade => Renaming::Remade,
        };
        let kids = n.children.iter().flatten().filter(|_| gone);
        let kids: Vec<NodeId> = kids.map(|(_, &k)| k).collect();
        for k in kids {
            self.remove_settled(k, fx);
        }
    }

    fn update(
        &mut self,
        id: NodeId,
        parent: NodeId,
        name: &str,
        mut meta: Meta,
        ver: Seq,
        fx: &mut Vec<Effect>,
    ) -> Option<NodeId> {
        let on = self.mounted;
        self.told_while_renamed(id, fx);
        self.astray_told |= self.get(id)?.astray > 0;
        let n = self.get(id)?;
        if n.domain == GDomain::Local && n.is_dir() && meta.kind == Kind::Dir {
            // the host made the same directory: both sides' entries stay, and the guest's now-synced ones go up
            let path = self.rel_path(id);
            let domain = self.place(parent, name, domain_of(&meta));
            let n = self.get_mut(id)?;
            n.domain = domain;
            n.meta = meta;
            if on {
                fx.push(Effect::InvalInode(id));
            }
            if let Some(p) = path {
                fx.push(Effect::Promote(p));
            }
            return Some(id);
        }
        if n.domain == GDomain::Local {
            // the host now has this path, so the guest-only copy loses
            let path = Name::new(name)
                .ok()
                .and_then(|nm| self.rel_path(parent)?.join(&nm).ok());
            self.detach_at(id, parent, name, fx);
            if on {
                fx.push(Effect::InvalEntry(parent, Name::new(name).ok()?));
            }
            if let Some(p) = path {
                fx.push(Effect::LocalDiscarded(p));
            }
            return self.upsert_node(parent, name, meta, ver, fx);
        }
        if n.meta.kind != meta.kind || n.unacked.is_some() && !n.agrees(&meta) {
            // with something in it still waiting it is kept too, or a refusal of that would go untold
            if self.holds_waiting(id) {
                if !self.waits(id) {
                    self.remove_settled(id, fx);
                }
                self.set_aside(id, fx);
                self.told_of_aside(parent, name, &meta, ver, fx);
            } else {
                self.detach(id, fx);
            }
            let nm = Name::new(name).ok()?;
            if on {
                fx.push(Effect::InvalEntry(parent, nm.clone()));
                fx.push(Effect::InvalInode(parent));
            }
            let domain = domain_of(&meta);
            let nid = self.insert(parent, nm, meta, domain, Vis::Live);
            return (nid != DETACHED).then_some(nid);
        }
        let over = self.get_mut(id)?.over.take();
        let n = self.get(id)?;
        // the same host entry seen again without its hash is the content already learned
        let (last, told) = n.latest();
        if meta.hash.is_none()
            && (ver != 0 && told == ver && last.size == meta.size || last.same_file(&meta))
        {
            meta.hash = last.hash;
        }
        let hash_moved = match (n.meta.hash, meta.hash) {
            (Some(a), Some(b)) => a != b,
            _ => meta.kind == Kind::File && n.ver != ver,
        };
        let content = hash_moved || n.meta.size != meta.size || n.meta.link != meta.link;
        // a file the host has only hashed by now is nobody's change, nor is what a save from here was to replace
        let hashed = n.is_pending() && n.meta.same_file(&meta);
        let own = |v| n.sent.contains(&v) || over.and_then(|e| e.version()) == Some(v);
        let theirs = content && !hashed && !meta.version().is_some_and(own);
        let ceded = n.ceded;
        // a mode or time set here and still on its way is newer than what the host says of the same content
        let mut said = None;
        if n.attrs > 0 && !content {
            if (meta.perm, meta.mtime_ns) != (n.meta.perm, n.meta.mtime_ns) {
                said = Some(Box::new(meta.clone()));
            }
            (meta.perm, meta.mtime_ns) = (n.meta.perm, n.meta.mtime_ns);
        }
        let perm = n.meta.perm != meta.perm;
        let mtime = n.meta.mtime_ns != meta.mtime_ns;
        let times = mtime || n.meta.ctime_ns != meta.ctime_ns;
        let gitro = n.meta.git_ro != meta.git_ro;
        let was = n.vis;
        let warm = content
            && meta.kind == Kind::File
            && (n.open.load(Relaxed) > 0 || n.read_ver.is_some());
        let conflict = content && (n.staging.is_some() || n.turn.load(Relaxed));
        let show = on && was == Vis::Live && self.reachable(id);
        let kind = meta.kind;
        let hash = meta.hash;
        let word = conflict.then(|| Word::new(Some((meta.clone(), ver)), self.catching_up));
        // an entry on its way out does not outlast the turn
        let waits = n.turn.load(Relaxed) && was != Vis::PendingDelete;
        let renews = content && self.renews(id, &meta);
        if renews && !waits {
            let nid = self.renew(id, meta, theirs, fx)?;
            if warm {
                fx.push(hash.map_or(Effect::WarmPending(nid), |h| Effect::Warm(nid, h)));
            }
            return Some(nid);
        }
        let domain = self.place(parent, name, domain_of(&meta));
        let seen = content || perm || mtime || was == Vis::PendingDelete;
        let keeps =
            renews || kind == Kind::File && self.by_injector(domain) && self.replaceable(id);
        // this one is not to become it: the newest is what takes the name
        if ceded || keeps && seen && waits {
            let sure = self.catching_up;
            let n = self.get_mut(id)?;
            n.word = Some(Word::new(Some((meta.clone(), ver)), sure));
            n.held = Some(Box::new(Held { now: meta, ver }));
            n.over = over;
            if warm && let Some(h) = hash {
                fx.push(Effect::Warm(id, h));
            }
            return Some(id);
        }
        if keeps
            && seen
            && let Some(new) = self.replace(id, meta.clone(), theirs, fx)
        {
            self.get_mut(new)?.said = said;
            if warm {
                fx.push(hash.map_or(Effect::WarmPending(new), |h| Effect::Warm(new, h)));
            }
            return Some(new);
        }
        let n = self.get_mut(id)?;
        n.domain = domain;
        if cfg!(target_os = "linux")
            && on
            && kind == Kind::File
            && n.kernel_size() != meta.size
            && *n.nlookup.get_mut() > 0
        {
            n.size_pending = true;
            n.size_gen = n.size_gen.wrapping_add(1);
        }
        (n.meta, n.unheard) = (meta, false);
        if theirs {
            n.theirs();
        }
        if content || mtime {
            n.redate();
        }
        n.held = None;
        // a kernel that forgot the inode has no pages of it, and the next lookup must not get the size they had
        if *n.nlookup.get_mut() == 0 && *n.open.get_mut() == 0 {
            (n.page, n.shown) = (None, None);
            n.size_pending = false;
        }
        if n.unacked.is_none() {
            // told of while a copy is being written here: what becomes of the copy decides whether it matters
            n.word = word;
        }
        n.edited |= on && content;
        // its newest word stands, and one that agrees leaves nothing of those before it
        n.said = said;
        if was == Vis::PendingDelete {
            n.vis = Vis::Live;
            if kind == Kind::Dir {
                self.drop_removed_kids(id, fx);
            }
        }
        if !on || keeps || !(seen || times || gitro) {
            return Some(id);
        }
        // its programs have the copy they write to, which keeps its length: what the host has is shown after that
        let written = self.replaceable_after(id) && !self.replaceable(id);
        if written {
            self.get_mut(id)?.owed |= seen;
        } else {
            fx.push(Effect::InvalInode(id));
        }
        if show && !written {
            match kind {
                Kind::File if content => fx.push(Effect::Synth(Synth::Modify { node: id })),
                // a ctime-only change (a rename, a link) raises no IN_ATTRIB natively either
                Kind::File if perm || mtime => fx.push(Effect::Synth(Synth::Attrib { node: id })),
                Kind::Dir if perm => fx.push(Effect::Synth(Synth::Attrib { node: id })),
                _ => {}
            }
        }
        if warm {
            match hash {
                Some(h) => fx.push(Effect::Warm(id, h)),
                None => fx.push(Effect::WarmPending(id)),
            }
        }
        if conflict {
            fx.push(Effect::ConflictPending(id));
        }
        Some(id)
    }

    fn remove_node(&mut self, id: NodeId, fx: &mut Vec<Effect>) {
        if id == ROOT {
            return;
        }
        match self.get(id) {
            Some(n) if n.attached() && n.domain != GDomain::Local => {}
            _ => return,
        }
        self.finish_move(id, fx);
        let Some(n) = self.get(id) else { return };
        let (parent, vis, dir, name) = (n.parent, n.vis, n.is_dir(), n.name.clone());
        if vis == Vis::PendingDelete {
            return;
        }
        if self.mounted && vis == Vis::Live && self.reachable(id) {
            if dir {
                self.delete_known_kids(id, fx);
            }
            if let Some(n) = self.get_mut(id) {
                (n.vis, n.held) = (Vis::PendingDelete, None);
            }
            fx.push(Effect::InvalInode(parent));
            fx.push(Effect::Synth(Synth::Delete { parent, name, dir }));
            return;
        }
        // one still to be announced can have been looked up by name
        let known = vis != Vis::PendingCreate || n.nlookup.load(Relaxed) > 0;
        self.detach(id, fx);
        if self.mounted && known {
            fx.push(Effect::InvalEntry(parent, name));
            fx.push(Effect::InvalInode(parent));
        }
    }

    // bottom-up like rm -r, so watchers on kernel-known directories see each entry go
    fn delete_known_kids(&mut self, dir: NodeId, fx: &mut Vec<Effect>) {
        let mut found: Vec<(NodeId, NodeId, Name, bool)> = Vec::new();
        let mut walk = vec![dir];
        while let Some(d) = walk.pop() {
            let Some(n) = self.get(d) else { continue };
            if n.nlookup.load(Relaxed) == 0 {
                continue;
            }
            let Some(kids) = n.children.as_ref() else {
                continue;
            };
            for (name, &kid) in kids {
                let Some(k) = self.get(kid) else { continue };
                if k.vis != Vis::Live || k.parent != d || k.domain == GDomain::Local {
                    continue;
                }
                let isdir = k.is_dir();
                found.push((kid, d, name.clone(), isdir));
                if isdir {
                    walk.push(kid);
                }
            }
        }
        for (kid, parent, name, dir) in found.into_iter().rev() {
            if let Some(n) = self.get_mut(kid) {
                (n.vis, n.held) = (Vis::PendingDelete, None);
            }
            fx.push(Effect::Synth(Synth::Delete { parent, name, dir }));
        }
    }

    // a directory removed and made again keeps only entries the injector is still deleting
    fn drop_removed_kids(&mut self, dir: NodeId, fx: &mut Vec<Effect>) {
        let gone: Vec<(NodeId, Name)> = self
            .get(dir)
            .and_then(|n| n.children.as_ref())
            .map(|kids| {
                kids.iter()
                    .filter(|&(_, &k)| {
                        self.get(k).is_some_and(|c| {
                            c.parent == dir
                                && c.vis != Vis::PendingDelete
                                && c.domain != GDomain::Local
                                && c.unacked.is_none()
                                && c.staging.is_none()
                        }) && !self.moving.contains_key(&k)
                    })
                    .map(|(name, &k)| (k, name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (k, name) in gone {
            self.detach_at(k, dir, name.as_str(), fx);
            if self.mounted {
                fx.push(Effect::InvalEntry(dir, name));
            }
        }
    }

    fn rename(&mut self, from: &RelPath, to: &RelPath, fx: &mut Vec<Effect>) {
        let Some(id) = self.host_resolve(from) else {
            return;
        };
        if id == ROOT || to.starts_with(from) {
            return;
        }
        // what the host moved is not the entry made here since; what it has at the new name follows this change
        if self.waits(id) {
            return;
        }
        if self.get(id).is_some_and(GNode::is_dir) && !self.left_dirs.contains(from) {
            if self.left_dirs.len() >= LEFT_DIRS_MAX {
                self.left_dirs.pop_front();
            }
            self.left_dirs.push_back(from.clone());
        }
        let target = self.resolve_parent(to).filter(|(tp, _)| {
            self.get(*tp)
                .is_some_and(|p| p.attached() && p.children.is_some())
        });
        let Some((tp, tname)) = target else {
            self.remove_node(id, fx);
            return;
        };
        let Ok(tname) = Name::new(tname) else { return };
        if self
            .child(tp, tname.as_str())
            .is_some_and(|r| r != id && self.holds_waiting(r))
        {
            return self.remove_settled(id, fx);
        }
        match self.get(id) {
            Some(n) if n.domain != GDomain::Local => {}
            _ => return,
        }
        if let Some(stand) = self.host_child(tp, tname.as_str())
            && stand != id
            && self.is_buried(stand)
        {
            self.rename_into_buried(id, stand, fx);
            return;
        }
        if self.is_buried(id) {
            self.move_buried(id, tp, tname, fx);
            return;
        }
        // a file being written here keeps its place, as it does when the host writes to it
        if let Some(r) = self.child(tp, tname.as_str())
            && r != id
            && self.in_hand(r)
            && !self.in_hand(id)
            && let Some(n) = self.get(id).filter(|n| n.meta.kind == Kind::File)
        {
            let (meta, ver) = n.latest();
            let (meta, ver) = (meta.clone(), ver);
            self.remove_settled(id, fx);
            self.upsert_at(tp, tname.as_str(), meta, ver, fx);
            return;
        }
        self.finish_move(id, fx);
        let Some(n) = self.get_mut(id) else { return };
        let (fp, fname, vis) = (n.parent, n.name.clone(), n.vis);
        // a node the kernel never saw, or one already being deleted, just appears at the destination
        n.vis = Vis::Live;
        if fp == tp && fname == tname {
            return;
        }
        let mut shadow = None;
        let mut stood = None;
        if let Some(r) = self.child(tp, tname.as_str())
            && r != id
        {
            let shown = self.shown_at(r);
            stood = self.get(r).map(|n| {
                let known = n.nlookup.load(Relaxed) > 0 || shown.is_some_and(|(k, _)| k != r);
                (n.vis, known, shown.unwrap_or((r, n.r#gen)))
            });
            let live = |n: &GNode| n.vis == Vis::Live;
            let known =
                |&(k, _): &(NodeId, u64)| self.get(k).is_some_and(|n| n.nlookup.load(Relaxed) > 0);
            shadow = Some(
                shown
                    .filter(known)
                    .filter(|_| self.get(r).is_some_and(live)),
            );
            self.detach_at(r, tp, tname.as_str(), fx);
        }
        if let Some(k) = self.get_mut(fp).and_then(|p| p.children.as_mut()) {
            k.remove(fname.as_str());
        }
        if let Some(k) = self.get_mut(tp).and_then(|p| p.children.as_mut()) {
            k.insert(tname.clone(), id);
        }
        if let Some(n) = self.get_mut(id) {
            n.parent = tp;
            n.name = tname.clone();
        }
        if !self.mounted {
            return;
        }
        fx.push(Effect::InvalInode(fp));
        if tp != fp {
            fx.push(Effect::InvalInode(tp));
        }
        // nor was it shown anything of a directory that it was not shown itself
        let unseen = vis == Vis::PendingCreate || vis == Vis::Live && !self.reachable(fp);
        if unseen && self.reachable(tp) {
            // a program can have asked for it by name all the same
            fx.push(Effect::InvalEntry(fp, fname));
            return self.arrive(id, stood, fx);
        }
        let show = vis == Vis::Live && self.reachable(fp) && self.reachable(tp);
        let domain = self.get(id).map_or(GDomain::Synced, |n| n.domain);
        if show && self.made_by_injector(tp, tname.as_str(), domain) {
            let key = (fp, fname.clone());
            if let Some(prev) = self.ghosts.get(&key).copied() {
                self.finish_move(prev, fx);
            }
            self.ghosts.insert(key, id);
            self.moving.insert(id, (fp, fname.clone()));
            if let Some(s) = shadow {
                self.shadow(id, s);
            }
            fx.push(Effect::Synth(Synth::Move {
                from_parent: fp,
                from: fname,
                to_parent: tp,
                to: tname,
            }));
        } else {
            fx.push(Effect::InvalEntry(fp, fname));
            fx.push(Effect::InvalEntry(tp, tname));
            if show {
                fx.push(Effect::Synth(Synth::Attrib { node: id }));
            }
        }
    }

    // an entry the kernel never saw was renamed: here it is made under its new name, or takes the place of what `stood`
    // there, which the kernel may know
    fn arrive(
        &mut self,
        id: NodeId,
        stood: Option<(Vis, bool, (NodeId, u64))>,
        fx: &mut Vec<Effect>,
    ) {
        let Some(n) = self.get(id) else { return };
        let (parent, name, domain, kind) = (n.parent, n.name.clone(), n.domain, n.meta.kind);
        match stood {
            Some((Vis::Live | Vis::PendingDelete, true, old))
                if kind == Kind::File && self.replaces && self.by_injector(domain) =>
            {
                self.move_in(id, Some(old), fx);
            }
            Some((vis, known, _)) if known || vis == Vis::Live => {
                fx.push(Effect::InvalEntry(parent, name));
                fx.push(Effect::Synth(if kind == Kind::File {
                    Synth::Modify { node: id }
                } else {
                    Synth::Attrib { node: id }
                }));
            }
            _ if self.made_by_injector(parent, name.as_str(), domain) => {
                if let Some(n) = self.get_mut(id) {
                    n.vis = Vis::PendingCreate;
                }
                let dir = kind == Kind::Dir;
                fx.push(Effect::Synth(Synth::Create { parent, name, dir }));
            }
            _ => {
                fx.push(Effect::InvalEntry(parent, name));
                fx.push(Effect::Synth(Synth::Attrib { node: id }));
            }
        }
    }

    // resolves whatever pending state s left behind when its event could not be injected
    pub fn settle(&mut self, s: &Synth, fx: &mut Vec<Effect>) {
        fx.append(&mut self.deferred);
        match s {
            Synth::Create { parent, name, .. } => {
                if let Some(id) = self.child(*parent, name.as_str())
                    && let Some(n) = self.get_mut(id)
                    && (!std::mem::take(&mut n.making) && n.vis == Vis::PendingCreate)
                {
                    n.vis = Vis::Live;
                    fx.push(Effect::InvalEntry(*parent, name.clone()));
                    fx.push(Effect::InvalInode(*parent));
                }
            }
            Synth::Delete { parent, name, .. } => {
                if let Some(id) = self.child(*parent, name.as_str())
                    && self.get(id).is_some_and(|n| n.vis == Vis::PendingDelete)
                {
                    self.take_away(id, fx);
                    fx.push(Effect::InvalEntry(*parent, name.clone()));
                    fx.push(Effect::InvalInode(*parent));
                }
            }
            Synth::Move {
                from_parent,
                from,
                to_parent,
                to,
            } => {
                if let Some(&id) = self.ghosts.get(&(*from_parent, from.clone())) {
                    self.finish_move(id, fx);
                    fx.push(Effect::InvalEntry(*to_parent, to.clone()));
                }
            }
            Synth::Modify { .. } | Synth::Attrib { .. } => {}
        }
    }

    // the injector's own create reached the daemon: reveal the pending node
    pub fn complete_create(&mut self, parent: NodeId, name: &str) -> Option<NodeId> {
        let id = self.child(parent, name)?;
        let n = self.get_mut(id)?;
        if n.vis != Vis::PendingCreate {
            return None;
        }
        n.vis = Vis::Live;
        n.making = true;
        Some(id)
    }

    pub fn complete_delete(&mut self, parent: NodeId, name: &str) -> bool {
        let Some(id) = self.child(parent, name) else {
            return false;
        };
        if !self.get(id).is_some_and(|n| n.vis == Vis::PendingDelete) {
            return false;
        }
        let mut fx = std::mem::take(&mut self.deferred);
        let gone = self.take_away(id, &mut fx);
        self.deferred = fx;
        gone
    }

    // what was made or moved in a directory while its delete was shown is still to be answered for, so the
    // directory stays as if the host told of the delete only now, and the answer is false
    fn take_away(&mut self, id: NodeId, fx: &mut Vec<Effect>) -> bool {
        if !self.holds_waiting(id) {
            self.detach(id, fx);
            return true;
        }
        if let Some(n) = self.get_mut(id) {
            n.vis = Vis::Live;
        }
        self.remove_settled(id, fx);
        false
    }

    pub fn complete_move(
        &mut self,
        parent: NodeId,
        name: &str,
        new_parent: NodeId,
        new_name: &str,
    ) -> bool {
        let Ok(key) = Name::new(name).map(|n| (parent, n)) else {
            return false;
        };
        let Some(&id) = self.ghosts.get(&key) else {
            return false;
        };
        if !self
            .get(id)
            .is_some_and(|n| n.parent == new_parent && n.name.as_str() == new_name)
        {
            return false;
        }
        self.ghosts.remove(&key);
        self.moving.remove(&id);
        self.unshadow(id);
        true
    }

    // a pending file learning its hash is not a content change: no invalidation and no injected event
    pub fn learn_hash(&mut self, id: NodeId, ver: Seq, h: Hash32) -> bool {
        let Some(n) = self.get_mut(id) else {
            return false;
        };
        let fits = n.is_pending() && n.ver == ver && n.domain != GDomain::Local && n.attached();
        if fits {
            n.meta.hash = Some(h);
        }
        fits
    }

    pub fn pending_list(&self, max: usize) -> Vec<(NodeId, RelPath, Seq)> {
        self.pending_from(0, max).0
    }

    // as pending_list from slot `from` on, with the slot to go on from; slots.len() once the end is reached
    pub fn pending_from(&self, from: usize, max: usize) -> (Vec<(NodeId, RelPath, Seq)>, usize) {
        let mut out = Vec::new();
        for (i, s) in self.slots.iter().enumerate().skip(from) {
            if out.len() >= max {
                return (out, i);
            }
            let id = i as NodeId + 1;
            let Some(n) = s.node.as_ref() else { continue };
            if !n.is_pending() || !n.attached() || n.domain == GDomain::Local {
                continue;
            }
            if let Some(p) = self.rel_path(id) {
                out.push((id, p, n.ver));
            }
        }
        (out, self.slots.len())
    }

    // only a node with an open handle has someone to tell; true when it had no error waiting before
    pub fn set_werr(&mut self, id: NodeId, errno: i32) -> bool {
        match self.get_mut(id) {
            Some(n) if n.open.load(std::sync::atomic::Ordering::Relaxed) > 0 => {
                let fresh = n.werr == 0;
                n.werr = errno;
                fresh
            }
            _ => false,
        }
    }

    // handed out once
    pub fn take_werr(&mut self, id: NodeId) -> i32 {
        self.get_mut(id).map_or(0, |n| std::mem::take(&mut n.werr))
    }

    // returns the staging ids the writer must drop and how many open-handle nodes got errno as a late write error
    pub fn rollback(&mut self, id: NodeId, errno: i32, fx: &mut Vec<Effect>) -> (Vec<u32>, u32) {
        let mut order = Vec::new();
        let mut walk = vec![id];
        while let Some(x) = walk.pop() {
            let Some(n) = self.get(x) else { continue };
            order.push(x);
            for (name, &k) in n.children.iter().flatten() {
                if self
                    .get(k)
                    .is_some_and(|c| c.parent == x && c.name == *name)
                {
                    walk.push(k);
                }
            }
        }
        let (mut staging, mut told) = (Vec::new(), 0);
        for &x in order.iter().rev() {
            if self.set_werr(x, errno) {
                told += 1;
            }
            let Some(n) = self.get_mut(x) else { continue };
            n.unacked = None;
            if let Some(s) = n.staging.take() {
                staging.push(s);
            }
            if n.attached() {
                fx.push(Effect::InvalEntry(n.parent, n.name.clone()));
            }
            fx.push(Effect::InvalInode(x));
        }
        if let Some(n) = self.get(id).filter(|n| n.attached()) {
            fx.push(Effect::InvalInode(n.parent));
        }
        self.remove(id);
        (staging, told)
    }

    // the name of something in a directory that the host has there as well
    pub fn known_inside(&self, dir: NodeId) -> Option<Name> {
        let kids = self.get(dir)?.children.as_ref()?;
        let known =
            |k: &GNode| k.unacked.is_none() && k.domain == GDomain::Synced && k.vis == Vis::Live;
        let mut both = kids
            .iter()
            .filter(|(_, k)| self.get(**k).is_some_and(known));
        both.next().map(|(n, _)| n.clone())
    }

    // whether `path` is in a directory the host has moved away since this guest was joined
    pub fn left_behind(&self, path: &RelPath) -> bool {
        self.left_dirs.iter().any(|d| path.starts_with(d))
    }

    pub fn was_acked(&self, id: NodeId) -> bool {
        self.acked.contains(&id)
    }

    // how often somebody else had changed a file by when it was made, put under its name or last read here, if it was
    pub fn known_here(&self, id: NodeId, n: &GNode) -> Option<u32> {
        let made = n.unacked.is_some() || self.was_acked(id);
        let read = n.read_ver.is_some() && n.read_ver == n.meta.version();
        let read = read.then_some(n.others);
        read.or(n.put).or(made.then_some(0))
    }

    pub fn note_acked(&mut self, id: NodeId) {
        self.acked.insert(id);
    }

    // the names of a few things the host has in a directory
    pub fn some_synced(&self, id: NodeId) -> Vec<Name> {
        let kids = self.get(id).and_then(|n| n.children.as_ref());
        let synced = |&id: &NodeId| {
            let n = self.get(id);
            n.is_some_and(|n| n.domain != GDomain::Local && n.unacked.is_none())
        };
        let kids = kids.into_iter().flatten().filter(|(_, id)| synced(id));
        kids.map(|(k, _)| k.clone()).take(4).collect()
    }

    // the entry at a path and all the host knows below it, with the meta of each link
    pub fn with_below(&self, path: &RelPath) -> Vec<(RelPath, Option<Meta>)> {
        let mut out = Vec::new();
        let mut stack = Vec::from_iter(self.resolve(path).map(|id| (path.clone(), id)));
        while let Some((p, id)) = stack.pop() {
            let Some(n) = self.get(id).filter(|n| n.domain != GDomain::Local) else {
                continue;
            };
            let kids = n.children.iter().flatten();
            stack.extend(kids.filter_map(|(k, &id)| Some((p.join(k).ok()?, id))));
            let link = (n.meta.kind == Kind::Symlink).then(|| n.meta.clone());
            out.push((p, link));
        }
        out
    }

    // a new link: its snapshot is taken before any request on it is served
    pub fn clear_acked(&mut self) {
        self.acked.clear();
    }

    // a new link tells what became of everything answered for on the ones before
    pub fn catch_up(&mut self, on: bool) {
        self.catching_up = on;
        if on {
            self.clear_acked();
        }
    }

    pub fn snapshot_reset(&mut self) {
        self.snap = None;
    }

    // part entries are numbered from 1 in stream order across parts, the root is 0
    pub fn apply_snapshot_part(
        &mut self,
        entries: &[SnapEntry],
        last: bool,
        fx: &mut Vec<Effect>,
    ) -> Result<(), &'static str> {
        fx.append(&mut self.deferred);
        let mut ids = match self.snap.take() {
            Some(ids) => ids,
            None => {
                self.epoch = self.epoch.wrapping_add(1);
                if let Some(s) = self.slots.get_mut(0) {
                    s.mark = self.epoch;
                }
                vec![ROOT]
            }
        };
        if ids.len().saturating_add(entries.len()) > SNAP_MAX {
            return Err("snapshot too large");
        }
        let first = u32::try_from(ids.len()).map_err(|_| "snapshot too large")?;
        check_snapshot_part(entries, first)?;
        for e in entries {
            let parent = ids.get(e.parent as usize).copied().unwrap_or(DETACHED);
            if parent == DETACHED && (e.parent as usize) < ids.len() {
                ids.push(DETACHED);
                continue;
            }
            if !self.get(parent).is_some_and(|p| p.children.is_some()) {
                return Err("snapshot parent is not a directory");
            }
            let id = match self.host_child(parent, e.name.as_str()) {
                Some(id)
                    if self.overheard(id, &e.meta, e.ver)
                        || self.acked.contains(&id) && !self.waits(id) =>
                {
                    id
                }
                _ => self
                    .upsert_at(parent, e.name.as_str(), e.meta.clone(), e.ver, fx)
                    .unwrap_or(DETACHED),
            };
            if let Some(s) = idx(id).and_then(|i| self.slots.get_mut(i)) {
                s.mark = self.epoch;
            }
            ids.push(id);
        }
        if last {
            self.sweep(fx);
            self.acked.clear();
        } else {
            self.snap = Some(ids);
        }
        Ok(())
    }

    fn sweep(&mut self, fx: &mut Vec<Effect>) {
        let (ep, sure) = (self.epoch, self.catching_up);
        // an in-flight write or unanswered mk may not be on the host yet, so it and its directories stay
        let mut keep = rustc_hash::FxHashSet::default();
        for (i, s) in self.slots.iter().enumerate() {
            let id = i as NodeId + 1;
            if s.node.as_ref().is_some_and(|n| {
                n.attached()
                    && (n.staging.is_some() || n.unacked.is_some() || self.acked.contains(&id))
            }) {
                let mut cur = i as NodeId + 1;
                while cur != ROOT && keep.insert(cur) {
                    match self.get(cur) {
                        Some(n) if n.attached() => cur = n.parent,
                        _ => break,
                    }
                }
            }
        }
        // so do the directories of what is being deleted
        for &(parent, _) in self.buried.keys() {
            let mut cur = parent;
            while cur != ROOT && keep.insert(cur) {
                match self.get(cur) {
                    Some(n) if n.attached() => cur = n.parent,
                    _ => break,
                }
            }
        }
        let stale: Vec<NodeId> = self
            .slots
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(i, s)| {
                s.mark != ep
                    && !keep.contains(&(*i as NodeId + 1))
                    && s.node
                        .as_ref()
                        .is_some_and(|n| n.attached() && n.domain != GDomain::Local)
            })
            .map(|(i, _)| i as NodeId + 1)
            .collect();
        for id in stale {
            if self.is_buried(id) {
                self.hollow(id, fx);
            } else {
                self.remove_node(id, fx);
            }
        }
        // kept only for what it waits on: what the host says of it counts once that is settled
        for id in keep {
            // what stands in front of an entry was listed in its place
            let shown = match self.get(id) {
                Some(n) if self.is_aside(id) => self.child(n.parent, n.name.as_str()),
                _ => Some(id),
            };
            let listed = shown
                .and_then(idx)
                .and_then(|i| self.slots.get(i))
                .is_some_and(|s| s.mark == ep);
            if !listed
                && !self.acked.contains(&id)
                && let Some(n) = self.get_mut(id)
                && n.domain != GDomain::Local
            {
                n.gone_there(sure);
            }
        }
    }

    // host-domain entries in parent-indexed order, for persisting and later diffing
    pub fn export(&self, emit: &mut dyn FnMut(SnapEntry)) {
        let mut q: VecDeque<(NodeId, u32)> = VecDeque::new();
        q.push_back((ROOT, 0));
        let mut next: u32 = 1;
        while let Some((id, at)) = q.pop_front() {
            let Some(kids) = self.get(id).and_then(|n| n.children.as_ref()) else {
                continue;
            };
            for &c in kids.values() {
                let Some(n) = self.get(c) else { continue };
                if n.domain == GDomain::Local || n.vis == Vis::PendingDelete {
                    continue;
                }
                emit(SnapEntry {
                    parent: at,
                    name: n.name.clone(),
                    meta: n.meta.clone(),
                    ver: n.ver,
                });
                if n.children.is_some() {
                    q.push_back((c, next));
                }
                next = next.saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn nm(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn file(tag: u8) -> Meta {
        Meta {
            kind: Kind::File,
            perm: 0o644,
            size: u64::from(tag),
            mtime_ns: i64::from(tag),
            ctime_ns: 0,
            hash: Some([tag; 32]),
            link: None,
            git_ro: false,
        }
    }

    fn dir() -> Meta {
        dir_meta(0o755)
    }

    fn up(t: &mut GTree, p: &str, meta: Meta) -> Vec<Effect> {
        let mut fx = Vec::new();
        t.apply(
            &Change::Upsert {
                path: rp(p),
                meta,
                ver: 0,
            },
            &mut fx,
        );
        fx
    }

    fn mounted_tree() -> GTree {
        let mut t = GTree::new();
        up(&mut t, "src", dir());
        up(&mut t, "src/a.rs", file(1));
        t.set_mounted(true);
        t
    }

    fn git(meta: Meta) -> Meta {
        Meta {
            git_ro: true,
            ..meta
        }
    }

    #[test]
    fn a_git_file_the_kernel_holds_gets_a_new_inode_for_each_version() {
        let mut t = GTree::new();
        up(&mut t, ".git", git(dir()));
        up(&mut t, ".git/index", git(file(1)));
        up(&mut t, ".git/HEAD", git(file(1)));
        t.set_mounted(true);
        let gd = t.resolve(&rp(".git")).unwrap();
        let old = t.resolve(&rp(".git/index")).unwrap();
        t.add_lookup(old);
        t.get_mut(old).unwrap().attrs = 1;
        let fx = up(&mut t, ".git/index", git(file(2)));
        let new = t.resolve(&rp(".git/index")).unwrap();
        assert_ne!(new, old, "a held inode is replaced, not rewritten");
        let n = t.get(new).unwrap();
        assert_eq!((n.attrs, n.others), (1, 1), "a mode is still on its way");
        let was = (old, t.get(old).unwrap().r#gen);
        assert_eq!(t.heir_of(was), (new, n.r#gen));
        let o = t.get(old).unwrap();
        assert!(!o.attached(), "the old inode is detached");
        assert_eq!(o.meta.size, 1, "the old inode keeps its own version");
        assert_eq!(t.get(new).unwrap().meta.size, 2);
        assert_eq!(t.get(new).unwrap().vis, Vis::Live);
        assert!(fx.contains(&Effect::InvalEntry(gd, nm("index"))));
        assert!(fx.contains(&Effect::Synth(Synth::Modify { node: new })));
        // an inode the kernel never looked up has no pages or size to keep apart
        let head = t.resolve(&rp(".git/HEAD")).unwrap();
        up(&mut t, ".git/HEAD", git(file(3)));
        assert_eq!(t.resolve(&rp(".git/HEAD")), Some(head));
        // a synced file keeps its inode
        let mut s = mounted_tree();
        let a = s.resolve(&rp("src/a.rs")).unwrap();
        s.add_lookup(a);
        up(&mut s, "src/a.rs", file(4));
        assert_eq!(s.resolve(&rp("src/a.rs")), Some(a));
    }

    #[test]
    fn in_claim_mode_entries_in_the_root_git_keep_the_git_domain_though_stamped_writable() {
        let mut t = GTree::new();
        t.set_git_claim(true);
        up(&mut t, ".git", dir());
        up(&mut t, ".git/refs", dir());
        up(&mut t, ".git/refs/heads", dir());
        up(&mut t, ".git/HEAD", file(1));
        up(&mut t, "src", dir());
        up(&mut t, "src/a.rs", file(1));
        up(&mut t, "vendor", dir());
        up(&mut t, "vendor/lib", dir());
        up(&mut t, "vendor/lib/.git", file(1));
        let dom = |t: &GTree, p: &str| t.get(t.resolve(&rp(p)).unwrap()).unwrap().domain;
        for p in [
            ".git",
            ".git/refs",
            ".git/refs/heads",
            ".git/HEAD",
            "vendor/lib/.git",
        ] {
            assert_eq!(dom(&t, p), GDomain::GitRo, "{p}");
        }
        for p in ["src", "src/a.rs", "vendor/lib"] {
            assert_eq!(dom(&t, p), GDomain::Synced, "{p}");
        }
        // the same entries without the claim are plain synced ones
        let mut plain = GTree::new();
        up(&mut plain, ".git", dir());
        up(&mut plain, ".git/HEAD", file(1));
        assert_eq!(dom(&plain, ".git"), GDomain::Synced);
        assert_eq!(dom(&plain, ".git/HEAD"), GDomain::Synced);
    }

    #[test]
    fn in_claim_mode_a_replaced_git_file_still_gets_a_new_inode_and_a_nodes_own_insert_keeps_the_domain()
     {
        let mut t = GTree::new();
        t.set_git_claim(true);
        up(&mut t, ".git", dir());
        up(&mut t, ".git/index", file(1));
        up(&mut t, ".git/HEAD", file(1));
        t.set_mounted(true);
        let old = t.resolve(&rp(".git/index")).unwrap();
        t.add_lookup(old);
        up(&mut t, ".git/index", file(2));
        let new = t.resolve(&rp(".git/index")).unwrap();
        assert_ne!(new, old, "a held inode is replaced, not rewritten");
        assert!(!t.get(old).unwrap().attached());
        assert_eq!(t.get(new).unwrap().domain, GDomain::GitRo);
        assert_eq!(t.get(new).unwrap().meta.size, 2);
        let head = t.resolve(&rp(".git/HEAD")).unwrap();
        up(&mut t, ".git/HEAD", file(3));
        assert_eq!(t.resolve(&rp(".git/HEAD")), Some(head));
        // a guest-made entry below .git lands in the git domain too
        let gd = t.resolve(&rp(".git")).unwrap();
        let made = t.insert(gd, nm("refs"), dir(), GDomain::Synced, Vis::Live);
        assert_eq!(t.get(made).unwrap().domain, GDomain::GitRo);
        let again = t.insert_dir(gd, nm("refs"), dir(), GDomain::Synced);
        assert_eq!(again, made, "the same directory keeps its node");
        let top = t.insert(ROOT, nm(".GIT"), dir(), GDomain::Synced, Vis::Live);
        assert_eq!(t.get(top).unwrap().domain, GDomain::GitRo);
    }

    #[test]
    fn the_stamp_moves_with_every_change_a_git_listing_shows() {
        let mut t = GTree::new();
        up(&mut t, ".git", git(dir()));
        up(&mut t, ".git/HEAD", git(file(1)));
        t.set_mounted(true);
        let gd = t.resolve(&rp(".git")).unwrap();
        let listed = |t: &GTree| {
            let mut ls = Vec::new();
            t.list_now(gd, &mut ls);
            ls.into_iter()
                .map(|(id, alias)| alias.or_else(|| t.get(id).map(|n| n.name.clone())))
                .collect::<Vec<_>>()
        };
        let mut seen = (t.stamp(), listed(&t));
        let _ = t.lookup(gd, "HEAD");
        let _ = t.resolve(&rp(".git/HEAD"));
        assert_eq!(t.stamp(), seen.0, "reads leave the stamp");
        let mut fx = Vec::new();
        let changes = [
            Change::Upsert {
                path: rp(".git/packed-refs"),
                meta: git(file(2)),
                ver: 0,
            },
            Change::Rename {
                from: rp(".git/packed-refs"),
                to: rp(".git/refs"),
            },
            Change::Remove {
                path: rp(".git/HEAD"),
            },
        ];
        for c in &changes {
            t.apply(c, &mut fx);
            let now = (t.stamp(), listed(&t));
            assert_ne!(now.1, seen.1, "{c:?} changes the listing");
            assert!(now.0 > seen.0, "{c:?} leaves the stamp");
            seen = now;
        }
    }

    #[test]
    fn a_known_file_the_host_changes_is_another_file_moved_over_it() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let src = t.resolve(&rp("src")).unwrap();
        t.add_lookup(src);
        let old = t.resolve(&rp("src/a.rs")).unwrap();
        up(&mut t, "src/a.rs", file(2));
        assert_eq!(t.resolve(&rp("src/a.rs")), Some(old), "nobody looked at it");

        t.add_lookup(old);
        t.get_mut(old).unwrap().read_ver = file(2).version();
        let fx = up(&mut t, "src/a.rs", file(3));
        let new = t.resolve(&rp("src/a.rs")).unwrap();
        assert_ne!(new, old);
        assert_eq!(
            t.get(old).unwrap().meta,
            file(2),
            "its readers keep it whole"
        );
        assert_eq!(t.get(new).unwrap().read_ver, file(2).version());
        assert!(!fx.contains(&Effect::InvalInode(old)), "{fx:?}");
        let moves = fx.iter().find_map(|e| match e {
            Effect::Synth(Synth::Move { from, to, .. }) => Some((from, to)),
            _ => None,
        });
        let (from, to) = moves.expect("a move to show watchers");
        assert_eq!(to.as_str(), "a.rs");

        let seen = |t: &GTree, name: &str, inj| t.lookup_as(src, name, inj).map(|(id, _)| id);
        assert_eq!(seen(&t, "a.rs", false), Some(new));
        // a program's question can pass for the injector's, so it is never told that nothing is there
        if t.drop_lookups(old, 1) {
            t.reap(old);
        }
        assert_eq!(
            seen(&t, "a.rs", true),
            Some(old),
            "the kernel moves over it"
        );
        assert_eq!(seen(&t, from.as_str(), true), Some(new));
        let mut listed = Vec::new();
        t.list(src, &mut listed);
        assert_eq!(
            listed,
            [(new, None)],
            "nobody is shown the name it comes from"
        );
        let from = from.clone();
        assert!(t.complete_move(src, from.as_str(), src, "a.rs"));
        assert_eq!(seen(&t, from.as_str(), true), None);
        assert_eq!(seen(&t, "a.rs", true), Some(new));

        // looked at before the move was replayed, it is replaced in turn, and the first move has nothing left to do
        t.add_lookup(new);
        up(&mut t, "src/a.rs", file(4));
        let third = t.resolve(&rp("src/a.rs")).unwrap();
        t.add_lookup(third);
        up(&mut t, "src/a.rs", file(5));
        assert_eq!(t.get(third).unwrap().meta, file(4));
        assert_eq!((t.ghosts.len(), t.moving.len(), t.shadows.len()), (1, 1, 1));

        // times alone leave the kernel's view of an open file alone too
        let kept = t.resolve(&rp("src/a.rs")).unwrap();
        t.add_lookup(kept);
        let mut m = file(5);
        m.ctime_ns = 9;
        assert_eq!(up(&mut t, "src/a.rs", m), []);
        assert_eq!(t.resolve(&rp("src/a.rs")), Some(kept));
    }

    #[test]
    fn a_file_the_host_listed_in_a_moved_directory_keeps_the_number_it_has_there() {
        let mut t = GTree::new();
        up(&mut t, "x", dir());
        up(&mut t, "x/g", file(1));
        t.set_mounted(true);
        let (x, g) = (t.resolve(&rp("x")).unwrap(), t.resolve(&rp("x/g")).unwrap());
        t.add_lookup(x);
        t.add_lookup(g);
        // the host tells of the move before it answers for it, the file still to be hashed
        t.apply(&Change::Remove { path: rp("x") }, &mut Vec::new());
        up(&mut t, "y", dir());
        let mut pending = file(1);
        (pending.hash, pending.mtime_ns) = (None, 5);
        upv(&mut t, "y/g", pending, 7);
        assert!(t.relink(x, (ROOT, "x"), ROOT, nm("y")));
        let moved = t.get(t.resolve(&rp("y/g")).unwrap()).unwrap();
        assert!(moved.is_pending());
        assert_eq!(
            moved.ver_key(3).map(|k| k.ver),
            Some(7),
            "it can be asked for"
        );
    }

    #[test]
    fn a_directory_removed_and_made_again_drops_what_it_held() {
        let mut t = GTree::new();
        up(&mut t, ".git", git(dir()));
        up(&mut t, ".git/objects", git(dir()));
        up(&mut t, ".git/objects/29", git(dir()));
        up(&mut t, ".git/objects/29/74f9", git(file(1)));
        up(&mut t, ".git/objects/30", git(dir()));
        up(&mut t, ".git/objects/30/aa", git(file(1)));
        t.set_mounted(true);
        for p in [".git", ".git/objects", ".git/objects/30"] {
            let id = t.resolve(&rp(p)).unwrap();
            t.add_lookup(id);
        }
        let mut fx = Vec::new();
        for p in [".git/objects/29", ".git/objects/30"] {
            t.apply(&Change::Remove { path: rp(p) }, &mut fx);
        }
        let seen = t.resolve(&rp(".git/objects/30/aa")).unwrap();
        assert_eq!(t.get(seen).unwrap().vis, Vis::PendingDelete);
        up(&mut t, ".git/objects/29", git(dir()));
        up(&mut t, ".git/objects/30", git(dir()));
        assert_eq!(
            t.resolve(&rp(".git/objects/29/74f9")),
            None,
            "an entry the host removed with its directory came back"
        );
        // the injector still deletes an entry the kernel knows, so watchers see it go
        assert_eq!(t.resolve(&rp(".git/objects/30/aa")), Some(seen));
        assert_eq!(t.get(seen).unwrap().vis, Vis::PendingDelete);
        up(&mut t, ".git/objects/29/b1", git(file(2)));
        assert!(t.resolve(&rp(".git/objects/29/b1")).is_some());
    }

    #[test]
    fn a_word_heard_before_an_answer_counts_only_if_it_may_be_the_newer_one() {
        let at = |tag, ctime_ns| Meta {
            ctime_ns,
            ..file(tag)
        };
        let word = |m| Word::new(Some((m, 1)), false);
        let mine = at(1, 100);
        assert!(!word(mine.clone()).may_follow(&mine), "the same version");
        assert!(!word(at(2, 99)).may_follow(&mine), "an older one");
        assert!(word(at(2, 100)).may_follow(&mine), "another in one tick");
        assert!(word(at(2, 101)).may_follow(&mine));
        assert!(!word(dir()).may_follow(&mine));
        assert!(Word::new(None, false).may_follow(&mine), "it was deleted");
        let unread = |tag, ctime_ns| Meta {
            hash: None,
            ..at(tag, ctime_ns)
        };
        assert!(!word(unread(1, 100)).may_follow(&mine));
        assert!(word(unread(1, 101)).may_follow(&mine));
    }

    #[test]
    fn the_readers_of_a_copy_go_on_with_the_file_when_the_last_writer_leaves() {
        let mut t = mounted_tree();
        let id = t.resolve(&rp("src/a.rs")).unwrap();
        let written = t.get(id).unwrap().meta.version();
        let staged = |t: &mut GTree| {
            let n = t.get_mut(id).unwrap();
            (n.staging, n.read_ver) = (Some(3), written);
        };
        staged(&mut t);
        let (reads, gone) = (t.sit(id), t.sit(id));
        drop(gone);
        assert!(!reads.left());
        let mut fx = Vec::new();
        t.end_copy(id, &mut fx);
        let n = t.get(id).unwrap();
        assert!(reads.left());
        assert_eq!(reads.round(), Some(n.round));
        assert_eq!((n.staging, n.cached.load(Relaxed)), (None, 1));
        assert_eq!(n.shown, written);
        assert_eq!(fx, [], "nothing was held back");

        // the host's version came while it was written: the reader has neither that nor a file of its own any more
        staged(&mut t);
        let reads = t.sit(id);
        t.get_mut(id).unwrap().meta = file(9);
        t.get_mut(id).unwrap().owed = true;
        t.end_copy(id, &mut fx);
        assert!(reads.left());
        assert_eq!(reads.round(), None);
        assert_eq!(t.get(id).unwrap().cached.load(Relaxed), 1);
        assert_eq!(
            fx,
            [
                Effect::InvalInode(id),
                Effect::Synth(Synth::Modify { node: id })
            ]
        );
        fx.clear();
        t.end_copy(id, &mut fx);
        assert_eq!(fx, [], "told twice");
    }

    #[test]
    fn a_git_rename_shows_the_new_name_at_once_to_all_but_the_injector() {
        let mut t = GTree::new();
        t.keeps_names = false;
        up(&mut t, ".git", git(dir()));
        up(&mut t, ".git/objects", git(dir()));
        up(&mut t, ".git/objects/pack", git(dir()));
        up(&mut t, ".git/objects/pack/.tmp-1-pack-a.idx", git(file(1)));
        up(&mut t, "src", dir());
        up(&mut t, "src/a.rs", file(1));
        t.set_mounted(true);
        let pack = t.resolve(&rp(".git/objects/pack")).unwrap();
        let id = t
            .resolve(&rp(".git/objects/pack/.tmp-1-pack-a.idx"))
            .unwrap();
        let mut fx = Vec::new();
        t.apply(
            &Change::Rename {
                from: rp(".git/objects/pack/.tmp-1-pack-a.idx"),
                to: rp(".git/objects/pack/pack-a.idx"),
            },
            &mut fx,
        );
        assert_eq!(t.lookup(pack, "pack-a.idx").map(|(i, _)| i), Some(id));
        assert!(t.lookup(pack, ".tmp-1-pack-a.idx").is_none());
        let mut ls = Vec::new();
        t.list_now(pack, &mut ls);
        assert_eq!(
            ls,
            vec![(id, None)],
            "a .git listing names the new entry once"
        );
        // the injector still renames what the kernel saw
        assert!(t.lookup_as(pack, "pack-a.idx", true).is_none());
        assert_eq!(
            t.lookup_as(pack, ".tmp-1-pack-a.idx", true).map(|(i, _)| i),
            Some(id)
        );
        // outside .git a rename shows once injected, as watchers see it
        let src = t.resolve(&rp("src")).unwrap();
        t.apply(
            &Change::Rename {
                from: rp("src/a.rs"),
                to: rp("src/b.rs"),
            },
            &mut fx,
        );
        assert!(t.lookup(src, "b.rs").is_none());
        assert!(t.lookup(src, "a.rs").is_some());
    }

    #[test]
    fn guest_mkdir_keeps_the_host_copy_that_raced_it() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        up(&mut t, "src/b", dir());
        up(&mut t, "src/b/c.rs", file(3));
        let host_b = t.resolve(&rp("src/b")).unwrap();
        let id = t.insert_dir(src, nm("b"), dir(), GDomain::Synced);
        assert_eq!(id, host_b);
        assert_eq!(t.lookup(src, "b").map(|(i, _)| i), Some(id));
        assert!(t.resolve(&rp("src/b/c.rs")).is_some());
        let fresh = t.insert_dir(src, nm("d"), dir(), GDomain::Synced);
        assert_eq!(t.lookup(src, "d").map(|(i, _)| i), Some(fresh));
    }

    #[test]
    fn a_file_the_kernel_forgot_shows_the_size_of_its_next_version() {
        let git = |mut m: Meta| {
            m.git_ro = true;
            m
        };
        let mut t = mounted_tree();
        up(&mut t, ".git", git(dir()));
        t.complete_create(ROOT, ".git");
        for (p, plain) in [("src/a.rs", true), (".git/packed-refs", false)] {
            let of = |m: Meta| if plain { m } else { git(m) };
            up(&mut t, p, of(file(1)));
            let (dir, name) = p.rsplit_once('/').unwrap();
            let dir = t.resolve(&rp(dir)).unwrap();
            t.complete_create(dir, name);
            let id = t.resolve(&rp(p)).unwrap();
            let read = |t: &mut GTree| {
                let n = t.get_mut(id).unwrap();
                (n.page, n.shown) = (n.meta.hash, n.meta.version());
            };
            t.add_lookup(id);
            read(&mut t);
            let size = |n: u8| file(n).size;
            if plain {
                up(&mut t, p, of(file(2)));
                assert_eq!(t.get(id).unwrap().kernel_size(), size(1), "still cached");
                read(&mut t);
            }
            assert!(!t.drop_lookups(id, 1));
            up(&mut t, p, of(file(3)));
            assert_eq!(t.resolve(&rp(p)), Some(id));
            assert_eq!(t.get(id).unwrap().kernel_size(), size(3), "{p}");
        }
    }

    #[test]
    fn a_file_whose_second_save_failed_in_the_queue_is_shown_as_the_first_one() {
        let mut t = mounted_tree();
        t.replace_files(true);
        up(&mut t, "x", file(3));
        t.complete_create(ROOT, "x");
        let x = t.resolve(&rp("x")).unwrap();
        t.add_lookup(x);
        let (first, second) = (file(3).version().unwrap(), file(6).version().unwrap());
        t.tell(x, (5, second.size));
        let n = t.get_mut(x).unwrap();
        // told as saved when it was closed
        n.sends(second);
        (n.lost, n.read_ver) = (Some(Box::new(second)), Some(second));
        n.over = Some(Expect::Is(first));
        t.save_failed(x, &mut Vec::new());
        let now = t.resolve(&rp("x")).unwrap();
        let ver = |id| t.get(id).unwrap().meta.version();
        assert_ne!(now, x);
        assert_eq!((ver(now), ver(x)), (Some(first), Some(second)));
    }

    #[test]
    fn a_new_file_whose_save_failed_holds_what_was_written_until_the_host_is_asked() {
        let mut t = mounted_tree();
        t.replace_files(true);
        up(&mut t, "x", file(3));
        t.complete_create(ROOT, "x");
        let x = t.resolve(&rp("x")).unwrap();
        t.add_lookup(x);
        let written = file(6).version().unwrap();
        t.tell(x, (5, written.size));
        let n = t.get_mut(x).unwrap();
        (n.unacked, n.lost) = (Some(0), Some(Box::new(written)));
        n.over = Some(Expect::Absent);
        t.save_failed(x, &mut Vec::new());
        assert_eq!(t.resolve(&rp("x")), Some(x));
        assert_eq!(t.get(x).unwrap().meta.version(), Some(written));

        // nor is the host taken to have it once nobody waits for the answer any more, or it is saved in vain again
        let blind =
            |t: &GTree| crate::guest::write::node_expect(t.get(x).unwrap(), 9) == Expect::Any;
        let again = Version {
            hash: [7; 32],
            size: written.size,
        };
        let n = t.get_mut(x).unwrap();
        (n.unacked, n.read_ver) = (None, Some(written));
        assert!(blind(&t));
        let over = |t: &GTree| crate::guest::write::dest_expect(t.get(x), 9);
        assert_eq!(over(&t), Expect::Any);
        t.get_mut(x).unwrap().lost = Some(Box::new(again));
        t.save_failed(x, &mut Vec::new());
        assert_eq!(t.resolve(&rp("x")), Some(x));
        assert_eq!(t.get(x).unwrap().meta.version(), Some(again));
        assert!(blind(&t));
        up(
            &mut t,
            "x",
            Meta {
                hash: Some(again.hash),
                ..file(6)
            },
        );
        let now = t.resolve(&rp("x")).unwrap();
        assert_eq!(
            crate::guest::write::dest_expect(t.get(now), 9),
            Expect::Is(written)
        );
        assert_eq!(t.get(now).unwrap().over, None);
    }

    #[test]
    fn a_file_the_host_has_only_hashed_since_was_not_changed_by_anybody() {
        for replaces in [false, true] {
            let mut t = mounted_tree();
            t.replace_files(replaces);
            let had = Meta {
                ctime_ns: 3,
                hash: None,
                ..file(3)
            };
            let told = |t: &mut GTree, meta: &Meta, ver| {
                let (path, meta) = (rp("x"), meta.clone());
                t.apply(&Change::Upsert { path, meta, ver }, &mut Vec::new());
                let x = t.resolve(&rp("x")).unwrap();
                t.complete_create(ROOT, "x");
                t.add_lookup(x);
                t.get(x).unwrap().others
            };
            let was = told(&mut t, &had, 5);
            let hashed = Meta {
                hash: Some([3; 32]),
                ..had.clone()
            };
            assert_eq!(told(&mut t, &hashed, 6), was, "{replaces}");
            let changed = |n: i64| Meta {
                ctime_ns: n,
                hash: Some([n as u8; 32]),
                ..had.clone()
            };
            let was = told(&mut t, &changed(4), 7);
            assert_eq!(was, 1, "{replaces}");
            // shown as saved here, which failed, and it is what it was before
            let x = t.resolve(&rp("x")).unwrap();
            let n = t.get_mut(x).unwrap();
            n.over = changed(4).version().map(Expect::Is);
            n.meta.hash = Some([5; 32]);
            assert_eq!(told(&mut t, &changed(4), 8), was, "{replaces}");
            // word of the first of two saves from here comes after the answer for the second
            let x = t.resolve(&rp("x")).unwrap();
            t.answered(x, changed(6));
            t.answered(x, changed(7));
            assert_eq!(told(&mut t, &changed(6), 9), was, "{replaces}");
            // which is somebody else's once they saved in between
            assert_eq!(told(&mut t, &changed(8), 10), was + 1, "{replaces}");
            assert_eq!(told(&mut t, &changed(6), 11), was + 2, "{replaces}");
            // or once a save from here was refused for theirs
            let x = t.resolve(&rp("x")).unwrap();
            t.answered(x, changed(9));
            t.answered(x, changed(8));
            t.host_won(x, &mut Vec::new());
            assert_eq!(told(&mut t, &changed(9), 12), was + 4, "{replaces}");
            // nor does it count as theirs for having waited until a change made here was done
            let x = t.resolve(&rp("x")).unwrap();
            let n = t.get_mut(x).unwrap();
            n.over = changed(6).version().map(Expect::Is);
            n.meta.hash = Some([5; 32]);
            n.turn.store(true, Relaxed);
            told(&mut t, &changed(6), 13);
            t.get_mut(x).unwrap().turn.store(false, Relaxed);
            t.end_turn(x, &mut Vec::new());
            let n = t.get(t.resolve(&rp("x")).unwrap()).unwrap();
            assert_eq!((n.others, n.meta.hash), (was + 4, Some([6; 32])));
        }
    }

    #[test]
    fn a_number_given_to_another_file_does_not_say_that_it_was_made_here() {
        let mut t = mounted_tree();
        up(&mut t, "x", file(1));
        let x = t.resolve(&rp("x")).unwrap();
        t.complete_create(ROOT, "x");
        t.note_acked(x);
        t.remove_at(x, ROOT, "x");
        assert!(t.get(x).is_none());
        up(&mut t, "y", file(2));
        assert_eq!(t.resolve(&rp("y")), Some(x));
        assert_eq!(t.known_here(x, t.get(x).unwrap()), None);
    }

    // the host answered for the folder before it was sent the rename, and that can still be waiting to be dealt with
    #[test]
    fn a_folder_the_host_moved_is_gone_from_its_old_name_at_once() {
        // what the host lists in the folder by then
        for listed in [&["a"][..], &["a", "a/c"], &["a", "a/c", "a/d", "a/d/e"]] {
            let mut t = mounted_tree();
            let made = ["b", "b/c", "b/d", "b/d/e"];
            for p in made {
                up(
                    &mut t,
                    p,
                    if p.len() == 5 || p == "b/c" {
                        file(1)
                    } else {
                        dir()
                    },
                );
            }
            let ids = made.map(|p| t.resolve(&rp(p)).unwrap());
            for id in ids {
                t.get_mut(id).unwrap().unacked = Some(0);
            }
            t.catch_up(true);
            let mut fx = Vec::new();
            for p in listed {
                let m = t.get(ids[made.iter().position(|m| m[1..] == p[1..]).unwrap()]);
                let m = m.unwrap().meta.clone();
                up(&mut t, p, m);
            }
            t.apply(&Change::Remove { path: rp("b") }, &mut fx);
            assert_eq!(t.resolve(&rp("b")), Some(ids[0]));
            assert!(t.follow_move(&rp("b"), &rp("a"), &mut fx));
            assert_eq!(t.resolve(&rp("b")), None, "{listed:?}");
            let now = ["a/c", "a/d/e"].map(|p| t.resolve(&rp(p)));
            assert_eq!(now, [Some(ids[1]), Some(ids[3])], "{listed:?}");
        }
    }

    // a folder with things in it that wait or are written, moved on the host to where it lists all of them
    fn moved_on_the_host(put: impl Fn(&mut GTree)) -> GTree {
        let mut t = mounted_tree();
        let all = [
            ("", dir()),
            ("/kept", file(1)),
            ("/busy", file(2)),
            ("/x", file(3)),
        ];
        for (p, m) in &all {
            up(&mut t, &format!("b{p}"), m.clone());
        }
        put(&mut t);
        t.catch_up(true);
        for (p, m) in &all {
            up(&mut t, &format!("a{p}"), m.clone());
        }
        t.apply(&Change::Remove { path: rp("b") }, &mut Vec::new());
        t.catch_up(false);
        t
    }

    #[test]
    fn a_file_that_is_written_goes_along_with_the_folder_the_host_moved() {
        // with something else in the folder that waits, and alone
        for waits in [true, false] {
            let mut t = moved_on_the_host(|t| {
                let at = |p: &str| t.resolve(&rp(p)).unwrap();
                let (busy, x) = (at("b/busy"), at("b/x"));
                t.get_mut(busy).unwrap().staging = Some(1);
                t.get_mut(x).unwrap().unacked = waits.then_some(0);
            });
            let busy = t.resolve(&rp("b/busy")).unwrap();
            assert!(
                t.follow_move(&rp("b"), &rp("a"), &mut Vec::new()),
                "{waits}"
            );
            assert_eq!(t.resolve(&rp("a/busy")), Some(busy));
            let n = t.get(busy).unwrap();
            assert_eq!((n.staging, n.word.is_some()), (Some(1), false));
            assert!(t.resolve(&rp("a/kept")).is_some());
            assert_eq!(t.resolve(&rp("b")), None);
        }
    }

    #[test]
    fn what_cannot_be_what_the_host_has_in_a_folder_it_moved_waits_behind_that() {
        // one made here as another kind, and one made at the new name as well
        for both in [false, true] {
            let mut t = moved_on_the_host(|t| {
                let x = t.resolve(&rp("b/x")).unwrap();
                t.remove(x);
                let link = Meta {
                    kind: Kind::Symlink,
                    link: Some(crate::proto::LinkTarget::new("kept").unwrap()),
                    ..file(3)
                };
                up(t, "b/x", if both { file(3) } else { link });
                let x = t.resolve(&rp("b/x")).unwrap();
                t.get_mut(x).unwrap().unacked = Some(0);
            });
            let (x, theirs) = (rp("b/x"), rp("a/x"));
            let (x, theirs) = (t.resolve(&x).unwrap(), t.resolve(&theirs).unwrap());
            if both {
                t.get_mut(theirs).unwrap().unacked = Some(0);
            }
            let born = t.get(theirs).unwrap().r#gen;
            assert!(t.follow_move(&rp("b"), &rp("a"), &mut Vec::new()));
            assert_eq!(t.resolve(&rp("a/x")), Some(theirs), "{both}");
            assert_eq!(t.get(theirs).unwrap().r#gen, born, "it was made anew");
            assert_eq!((t.is_aside(x), t.rel_path(x)), (true, Some(rp("a/x"))));
            assert_eq!(t.resolve(&rp("b")), None);
        }
    }

    #[test]
    fn what_is_out_of_view_in_a_folder_goes_along_when_the_host_moved_it() {
        let mut t = moved_on_the_host(|t| {
            let at = |p: &str| t.resolve(&rp(p)).unwrap();
            let (b, kept, x) = (at("b"), at("b/kept"), at("b/x"));
            t.bury(kept, b, "kept").unwrap();
            t.get_mut(x).unwrap().unacked = Some(0);
            t.set_aside(x, &mut Vec::new());
        });
        let b = t.resolve(&rp("b")).unwrap();
        let stand = t.buried[&(b, nm("kept"))].id;
        let x = t.aside[&(b, nm("x"))];
        let stand = (stand, t.get(stand).unwrap().r#gen);
        assert!(t.resolve(&rp("a/kept")).is_some());
        assert!(t.follow_move(&rp("b"), &rp("a"), &mut Vec::new()));
        assert_eq!(t.resolve(&rp("b")), None);
        assert_eq!(t.resolve(&rp("a/kept")), None, "it is being deleted");
        assert_eq!(t.buried_path(stand), Some(rp("a/kept")));
        assert_eq!((t.is_aside(x), t.rel_path(x)), (true, Some(rp("a/x"))));
        // and the host kept it
        t.unbury(stand).unwrap();
        assert_eq!(t.resolve(&rp("a/kept")), Some(stand.0));
    }

    // the rename is still under way here when the host tells what became of it
    #[test]
    fn what_the_host_no_longer_has_does_not_come_along_with_a_folder_it_moved() {
        let mut t = mounted_tree();
        for p in ["b", "b/old", "b/mine", "a"] {
            up(&mut t, p, if p.len() > 1 { file(1) } else { dir() });
        }
        let (b, mine) = (rp("b"), rp("b/mine"));
        let (b, mine) = (t.resolve(&b).unwrap(), t.resolve(&mine).unwrap());
        t.get_mut(mine).unwrap().unacked = Some(0);
        t.get_mut(b).unwrap().renaming = Renaming::Sent;
        t.apply(&Change::Remove { path: rp("b") }, &mut Vec::new());
        assert!(t.follow_move(&rp("b"), &rp("a"), &mut Vec::new()));
        assert_eq!(t.resolve(&rp("a/mine")), Some(mine));
        assert_eq!(t.resolve(&rp("a/old")), None);
        assert_eq!(t.resolve(&rp("b")), None);
    }

    // macos keeps the answer to every lookup, and the injector makes one for each name it is about to make
    #[test]
    fn a_kernel_that_kept_an_older_file_at_a_name_is_given_that_in_the_end() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let src = t.resolve(&rp("src")).unwrap();
        let mut all = Vec::new();
        for v in 2..6 {
            let id = t.resolve(&rp("src/a.rs")).unwrap();
            t.add_lookup(id);
            all.push(id);
            up(&mut t, "src/a.rs", file(v));
        }
        let now = t.resolve(&rp("src/a.rs")).unwrap();
        let given = |t: &GTree| -> Vec<NodeId> {
            let all = t.once_there(src, "a.rs");
            all.into_iter().map(|(id, _)| id).collect()
        };
        let mut got = given(&t);
        assert_eq!(got[0], now);
        got.sort_unstable();
        all.push(now);
        all.sort_unstable();
        assert_eq!(got, all, "each of them, one after the other");
        // however long ago that was, but none the kernel has let go of
        t.went.clear();
        let gone = *all.iter().find(|&&id| id != now).unwrap();
        t.forget(gone, 1);
        assert!(!given(&t).contains(&gone));
        assert_eq!(given(&t).len(), 4);
        assert_eq!(t.once_there(src, "none"), Vec::new());
    }

    #[test]
    fn a_new_version_waits_for_a_change_that_is_being_made_here() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let turn = |t: &GTree, id, on| t.get(id).unwrap().turn.store(on, Relaxed);
        let path = rp("src/a.rs");
        let old = t.resolve(&path).unwrap();
        t.add_lookup(old);
        turn(&t, old, true);
        assert_eq!(up(&mut t, "src/a.rs", file(8)), []);
        assert_eq!(up(&mut t, "src/a.rs", file(9)), []);
        assert_eq!(t.resolve(&path), Some(old), "it went from under the change");
        assert_eq!(t.get(old).unwrap().meta, file(1));
        let mut fx = Vec::new();
        t.end_turn(old, &mut fx);
        assert_eq!(fx, [], "before the change was done");

        turn(&t, old, false);
        t.end_turn(old, &mut fx);
        let new = t.resolve(&path).unwrap();
        assert_ne!(new, old);
        assert_eq!(t.get(new).unwrap().meta, file(9));
        assert_eq!(t.get(old).unwrap().meta, file(1), "its readers keep it");
        assert!(t.taken_by(old) == Some(new) && t.taken_by(new).is_none());

        // an answer that came after it is the later word, and the kernel still has to hear of that
        t.add_lookup(new);
        turn(&t, new, true);
        up(&mut t, "src/a.rs", file(3));
        t.get_mut(new).unwrap().answered(file(4));
        t.host_won(new, &mut fx);
        turn(&t, new, false);
        t.end_turn(new, &mut fx);
        let last = t.resolve(&path).unwrap();
        assert_ne!(last, new);
        assert_eq!(t.get(last).unwrap().meta, file(4));

        // the host took it back, or deleted it
        t.add_lookup(last);
        turn(&t, last, true);
        up(&mut t, "src/a.rs", file(5));
        up(&mut t, "src/a.rs", file(4));
        assert!(t.get(last).unwrap().held.is_none());
        up(&mut t, "src/a.rs", file(6));
        t.apply(&Change::Remove { path: path.clone() }, &mut fx);
        turn(&t, last, false);
        t.end_turn(last, &mut fx);
        assert_eq!(t.get(last).unwrap().vis, Vis::PendingDelete);
        turn(&t, last, true);
        up(&mut t, "src/a.rs", file(7));
        t.complete_delete(t.resolve(&rp("src")).unwrap(), "a.rs");
        turn(&t, last, false);
        t.end_turn(last, &mut fx);
        let back = t.resolve(&path).unwrap();
        assert_eq!(
            (t.get(back).unwrap().vis, &t.get(back).unwrap().meta),
            (Vis::Live, &file(7))
        );
    }

    #[test]
    fn what_the_host_tells_of_a_folder_being_moved_here_waits_for_its_answer() {
        let timed = |hash| Meta {
            hash,
            ctime_ns: 7,
            ..file(3)
        };
        let known = timed(Some([3; 32]));
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        upv(&mut t, "src/a.rs", known.clone(), 5);
        let f = t.resolve(&rp("src/a.rs")).unwrap();
        t.get_mut(f).unwrap().read_ver = known.version();
        t.get_mut(src).unwrap().renaming = Renaming::Sent;
        let mut fx = Vec::new();
        t.apply(&Change::Remove { path: rp("src") }, &mut fx);
        assert_eq!(fx, [], "that may be this very move");
        assert_eq!(t.resolve(&rp("src/a.rs")), Some(f));
        assert!(t.left(src));
        // the host listed it under the new name, where it has yet to hash the file again
        up(&mut t, "dst", dir());
        upv(&mut t, "dst/a.rs", timed(None), 9);
        assert!(t.relink(src, (ROOT, "src"), ROOT, nm("dst")));
        t.get_mut(src).unwrap().renaming = Renaming::No;
        assert_eq!(t.resolve(&rp("dst")), Some(src));
        assert_eq!(t.resolve(&rp("dst/a.rs")), Some(f), "the same file");
        let n = t.get(f).unwrap();
        assert_eq!((&n.meta, n.vis), (&known, Vis::Live));
        assert!(!t.left(src));

        // the host removed it and made another there before the rename, which so moved that one
        let before = fx.len();
        t.get_mut(src).unwrap().renaming = Renaming::Sent;
        t.apply(&Change::Remove { path: rp("dst") }, &mut fx);
        assert_eq!((fx.len(), t.resolve(&rp("dst/a.rs"))), (before, Some(f)));
        up(&mut t, "dst", dir());
        up(&mut t, "dst/new", file(4));
        assert_eq!(t.get(src).unwrap().renaming, Renaming::Remade);
        assert!(t.relink(src, (ROOT, "dst"), ROOT, nm("end")));
        t.get_mut(src).unwrap().renaming = Renaming::No;
        assert!(t.resolve(&rp("end/new")).is_some());
        let vis = t.get(f).map(|n| n.vis);
        assert_eq!(vis, Some(Vis::PendingDelete), "it went with the first");
        assert!(t.relink(src, (ROOT, "end"), ROOT, nm("dst")));

        // told of nothing after it: the word stands
        t.get_mut(src).unwrap().renaming = Renaming::Sent;
        t.apply(&Change::Remove { path: rp("dst") }, &mut fx);
        assert!(t.left(src));
        t.get_mut(src).unwrap().renaming = Renaming::No;
        t.apply(&Change::Remove { path: rp("dst") }, &mut fx);
        assert!(t.resolve(&rp("dst")).is_none() || t.left(src));
    }

    #[test]
    fn a_version_kept_back_outlasts_what_else_is_learned_of_the_file() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let path = rp("src/a.rs");
        upv(&mut t, "src/a.rs", pending(3), 7);
        let id = t.resolve(&path).unwrap();
        t.add_lookup(id);
        t.get(id).unwrap().turn.store(true, Relaxed);
        let before = t.standing(&path);
        upv(&mut t, "src/a.rs", pending(9), 8);
        assert_ne!(t.standing(&path), before, "an answer from before it is old");
        assert_eq!(t.get(id).unwrap().latest(), (&pending(9), 8));
        assert!(t.learn_hash(id, 7, [3; 32]));
        assert!(!t.learn_hash(id, 8, [9; 32]), "that is of the other one");
        t.get_mut(id).unwrap().meta.perm = 0o600;

        t.get(id).unwrap().turn.store(false, Relaxed);
        let mut fx = Vec::new();
        t.end_turn(id, &mut fx);
        let new = t.resolve(&path).unwrap();
        assert_ne!(new, id);
        assert_eq!(t.get(new).unwrap().latest(), (&pending(9), 8));
        assert!(t.learn_hash(new, 8, [9; 32]));
    }

    #[test]
    fn every_file_the_kernel_still_has_under_a_taken_name_is_known() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let src = t.resolve(&rp("src")).unwrap();
        let names: Vec<String> = (0..600).map(|i| format!("f{i}")).collect();
        let mut old = Vec::new();
        for n in &names {
            up(&mut t, &format!("src/{n}"), file(1));
            t.complete_create(src, n);
            old.push(t.resolve(&rp(&format!("src/{n}"))).unwrap());
            t.add_lookup(*old.last().unwrap());
        }
        for n in &names {
            up(&mut t, &format!("src/{n}"), file(2));
        }
        t.went.clear();
        assert!(old.iter().all(|&id| t.taken_by(id).is_some()));
        let Some(m) = t.due_move(old[0]) else {
            panic!("its move is due")
        };
        let Synth::Move { from, to, .. } = &m else {
            panic!("{m:?}")
        };
        assert_eq!(to.as_str(), "f0");
        assert!(t.complete_move(src, from.as_str(), src, "f0"));
        assert_eq!(t.due_move(old[0]), None);
        assert_eq!(
            t.taken_by(old[0]),
            t.resolve(&rp("src/f0")),
            "one may have been on its way"
        );
        t.went.clear();
        assert!(t.taken_by(old[0]).is_none() && t.taken_by(old[1]).is_some());
    }

    #[test]
    fn a_file_renamed_before_it_was_shown_is_told_of_under_its_new_name() {
        for replaces in [false, true] {
            let mut t = mounted_tree();
            if replaces {
                t.replace_files(true);
            }
            let src = t.resolve(&rp("src")).unwrap();
            let mv = |t: &mut GTree, from: &str, to: &str| {
                let (from, to) = (rp(from), rp(to));
                let mut fx = Vec::new();
                t.apply(&Change::Rename { from, to }, &mut fx);
                fx
            };
            let made = |name: &str| {
                Effect::Synth(Synth::Create {
                    parent: src,
                    name: nm(name),
                    dir: false,
                })
            };

            up(&mut t, "src/x.t", file(3));
            let x = t.resolve(&rp("src/x.t")).unwrap();
            let fx = mv(&mut t, "src/x.t", "src/x");
            assert!(fx.contains(&made("x")));
            assert!(fx.contains(&Effect::InvalEntry(src, nm("x.t"))));
            assert_eq!(t.named(src, "x").unwrap().0, x, "found at once");
            assert_eq!(t.complete_create(src, "x"), Some(x));

            // and one that goes before it is shown can have been found too
            up(&mut t, "src/w", file(1));
            t.add_lookup(t.pending_create(src, "w").unwrap());
            let mut fx = Vec::new();
            t.apply(&Change::Remove { path: rp("src/w") }, &mut fx);
            assert!(fx.contains(&Effect::InvalEntry(src, nm("w"))), "{fx:?}");
            assert_eq!(t.pending_create(src, "w"), None);

            // over one that has yet to be shown itself
            up(&mut t, "src/y", file(1));
            up(&mut t, "src/y.t", file(2));
            assert!(mv(&mut t, "src/y.t", "src/y").contains(&made("y")));
            let y = t.complete_create(src, "y").unwrap();
            assert_eq!(t.get(y).unwrap().meta, file(2));

            // out of a directory that has yet to be shown
            up(&mut t, "src/tmp", dir());
            up(&mut t, "src/tmp/z", file(4));
            assert!(mv(&mut t, "src/tmp/z", "src/z").contains(&made("z")));

            // as an editor saves a file that the kernel knows
            let old = t.resolve(&rp("src/a.rs")).unwrap();
            t.add_lookup(old);
            up(&mut t, "src/a.t", file(9));
            let fx = mv(&mut t, "src/a.t", "src/a.rs");
            let new = t.resolve(&rp("src/a.rs")).unwrap();
            assert_eq!(t.lookup(src, "a.rs").unwrap().0, new);
            if replaces {
                let (_, ghost) = t.visible_at(new).unwrap();
                let shown = Synth::Move {
                    from_parent: src,
                    from: ghost.clone(),
                    to_parent: src,
                    to: nm("a.rs"),
                };
                assert!(fx.contains(&Effect::Synth(shown)));
                assert_eq!(t.lookup_as(src, "a.rs", true).unwrap().0, old);
                assert!(t.complete_move(src, ghost.as_str(), src, "a.rs"));
            } else {
                assert!(fx.contains(&Effect::InvalEntry(src, nm("a.rs"))));
                assert!(fx.contains(&Effect::Synth(Synth::Modify { node: new })));
            }
            assert_eq!(t.get(new).unwrap().vis, Vis::Live);
        }
    }

    #[test]
    fn a_name_the_kernel_shows_something_else_at_is_shown_again() {
        let mut t = mounted_tree();
        t.replace_files(false);
        let src = t.resolve(&rp("src")).unwrap();
        let (a, old) = (nm("a.rs"), t.resolve(&rp("src/a.rs")).unwrap());
        assert_eq!(t.known_names(), []);
        t.add_lookup(old);
        assert_eq!(t.known_names(), [(src, a.clone())]);
        let fx = up(&mut t, "src/a.rs", file(8));
        assert_eq!(t.showing(src, &a), None, "it is on its way");
        let new = t.resolve(&rp("src/a.rs")).unwrap();
        let done = |t: &mut GTree, fx: &[Effect]| {
            let m = fx.iter().find_map(|e| match e {
                Effect::Synth(m @ Synth::Move { from, .. }) => Some((m.clone(), from.clone())),
                _ => None,
            });
            let (m, from) = m.expect("a move");
            assert_eq!(t.names_in(&m), [(src, a.clone())]);
            assert_eq!(t.lookup_as(src, from.as_str(), true).unwrap().0, new);
            assert_eq!(t.lookup(src, "a.rs").unwrap().0, new, "no gap for anyone");
            assert!(t.complete_move(src, from.as_str(), src, "a.rs"));
        };
        done(&mut t, &fx);
        let shows = Showing {
            id: new,
            dir: false,
            size: Some(8),
        };
        assert_eq!(t.showing(src, &a), Some(Some(shows)));
        let mut fx = Vec::new();
        t.show_again(new, None, &mut fx);
        assert_eq!(t.showing(src, &a), None);
        let n = fx.len();
        t.show_again(new, None, &mut fx);
        assert_eq!(fx.len(), n, "once is enough");
        assert!(
            t.visible_at(new)
                .unwrap()
                .1
                .as_str()
                .starts_with(NEW_PREFIX)
        );
        done(&mut t, &fx);
        assert_eq!(t.showing(src, &a), Some(Some(shows)));
        assert_eq!(t.visible_at(new), Some((src, a.clone())));

        // at a wrong length it becomes another file, once the kernel has asked for it
        fx.clear();
        assert_eq!(t.show_anew(new, &mut fx), None);
        assert_eq!(fx, [Effect::Synth(Synth::Modify { node: new })]);
        t.add_lookup(new);
        let anew = t.show_anew(new, &mut fx);
        let (old, new) = (new, t.resolve(&rp("src/a.rs")).unwrap());
        assert_eq!(anew, Some(new));
        assert!(new != old && t.taken_by(old) == Some(new));
        assert_eq!(t.get(new).unwrap().meta, file(8));
        let shows = Showing { id: new, ..shows };
        assert!(t.complete_move(src, t.visible_at(new).unwrap().1.as_str(), src, "a.rs"));

        t.get_mut(new).unwrap().staging = Some(1);
        let written = Showing {
            size: None,
            ..shows
        };
        assert_eq!(t.showing(src, &a), Some(Some(written)));
        assert_eq!(t.showing(src, &nm("none")), Some(None));
        t.apply(&Change::Remove { path: rp("src") }, &mut fx);
        assert_eq!(t.showing(ROOT, &nm("src")), None);
    }

    #[test]
    fn a_new_version_is_moved_over_the_one_the_kernel_has() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let src = t.resolve(&rp("src")).unwrap();
        let first = t.resolve(&rp("src/a.rs")).unwrap();
        t.add_lookup(first);
        let now = |t: &GTree| t.resolve(&rp("src/a.rs")).unwrap();
        let moves_over = |t: &GTree| t.lookup_as(src, "a.rs", true).unwrap().0;
        // each comes before the kernel was shown the last
        up(&mut t, "src/a.rs", file(8));
        t.add_lookup(now(&t));
        up(&mut t, "src/a.rs", file(9));
        assert_eq!(moves_over(&t), first);
        assert_eq!(t.taken_by(first), Some(now(&t)));
        // a program asks for it, and has the new one under the name from then on
        let found = t.lookup(src, "a.rs").unwrap().0;
        assert_eq!(found, now(&t));
        t.add_lookup(found);
        t.found(src, "a.rs");
        assert_eq!(moves_over(&t), found);
        up(&mut t, "src/a.rs", file(10));
        assert!(now(&t) != found && moves_over(&t) == found);

        // once shown, the next is moved over that
        let last = now(&t);
        t.add_lookup(last);
        let from = t.visible_at(last).unwrap().1;
        assert!(t.complete_move(src, from.as_str(), src, "a.rs"));
        up(&mut t, "src/a.rs", file(11));
        assert_eq!(moves_over(&t), last);

        // the kernel was told and has another all the same
        let from = t.visible_at(now(&t)).unwrap().1;
        assert!(t.complete_move(src, from.as_str(), src, "a.rs"));
        let shown = now(&t);
        t.show_again(shown, Some(last), &mut Vec::new());
        assert_eq!(moves_over(&t), last);
        assert_eq!(now(&t), shown);
    }

    #[test]
    fn a_name_that_is_shown_again_is_never_told_to_be_empty() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let src = t.resolve(&rp("src")).unwrap();
        let id = t.resolve(&rp("src/a.rs")).unwrap();
        let known = t.known_names().len();
        t.show_again(id, None, &mut Vec::new());
        // a program's question can pass for the injector's
        let (old, n) = t.lookup_as(src, "a.rs", true).unwrap();
        assert!(old != id && !n.attached() && n.meta == file(1));
        assert_eq!(t.lookup(src, "a.rs").unwrap().0, id);
        assert_eq!(t.taken_by(old), Some(id));
        t.add_lookup(old);
        let from = t.visible_at(id).unwrap().1;
        assert!(t.complete_move(src, from.as_str(), src, "a.rs"));
        assert_eq!(t.lookup_as(src, "a.rs", true).unwrap().0, id);
        t.forget(old, 1);
        assert!(t.get(old).is_none(), "it goes once the kernel let go of it");
        assert_eq!(t.known_names().len(), known);
    }

    #[test]
    fn a_file_a_program_moved_another_over_is_known_to_have_been_replaced() {
        let mut t = mounted_tree();
        up(&mut t, "src/new", file(2));
        let src = t.resolve(&rp("src")).unwrap();
        let (old, new) = (
            t.resolve(&rp("src/a.rs")).unwrap(),
            t.resolve(&rp("src/new")).unwrap(),
        );
        let born = t.get(old).unwrap().r#gen;
        t.add_lookup(old);
        assert!(t.relink(new, (src, "new"), src, nm("a.rs")));
        assert_eq!(t.taken_by(old), Some(new));
        assert_eq!(t.went_with_its_name(old), None, "the kernel has it still");
        // and that one was replaced right after, which nobody asked for yet
        up(&mut t, "src/newer", file(3));
        let newer = t.resolve(&rp("src/newer")).unwrap();
        assert!(t.relink(newer, (src, "newer"), src, nm("a.rs")));
        assert!(t.get(new).is_none() && t.was_replaced(old) && !t.was_replaced(newer));
        assert_eq!(t.taken_by(old), Some(newer));
        t.forget(old, 1);
        assert_eq!(t.went_with_its_name(old), Some(born));
        for n in ["src/other", "src/others"] {
            up(&mut t, n, file(1));
        }
        assert!(t.get(old).is_some() && t.get(new).is_some(), "used again");
        assert_eq!(t.went_with_its_name(old), None);
        assert!(!t.was_replaced(old));
    }

    #[test]
    fn files_that_replaced_each_other_end_with_the_last_of_them() {
        let mut t = mounted_tree();
        up(&mut t, "src/b", file(2));
        let ids = ["src/a.rs", "src/b"].map(|p| t.resolve(&rp(p)).unwrap());
        // each had a second name to take the other's with
        ids.iter().for_each(|&id| t.add_lookup(id));
        t.remove(ids[0]);
        t.remove(ids[1]);
        let at = ids.map(|id| (id, t.get(id).unwrap().r#gen));
        t.gone(at[0], ids[1]);
        t.gone(at[1], ids[0]);
        assert_eq!(t.taken_by(ids[0]), Some(ids[0]));
        assert_eq!(t.taken_by(ids[1]), Some(ids[0]));
    }

    #[test]
    fn the_kernel_is_told_another_date_only_while_the_file_is_held_open() {
        let mut t = mounted_tree();
        let at = rp("src/a.rs");
        let id = t.resolve(&at).unwrap();
        let date = |t: &GTree, now| t.get(id).unwrap().told((now, 1)).0;
        t.add_open(id);
        assert_eq!((date(&t, 1), date(&t, 2)), (1, 2), "of another file system");

        t.replace_files(true);
        assert_eq!((date(&t, 3), date(&t, 4)), (3, 4), "nobody closed it yet");
        t.add_open(id);
        assert_eq!(date(&t, 5), 4, "the one it may be closed with");
        assert!(!t.get(id).unwrap().stale.load(Relaxed));
        let later = Meta {
            mtime_ns: 9,
            ..file(1)
        };
        up(&mut t, "src/a.rs", later);
        assert!(
            t.get(id).unwrap().stale.load(Relaxed),
            "the host has another"
        );
        assert_eq!(date(&t, 9), 4);
        // whoever opens it meanwhile
        t.add_open(id);
        t.tell(id, (9, 1));
        t.add_open(id);
        assert_eq!((date(&t, 9), date(&t, 10)), (9, 9));
        assert!(!t.get(id).unwrap().stale.load(Relaxed));

        t.get(id).unwrap().loosen();
        t.get_mut(id).unwrap().staging = Some(1);
        t.add_open(id);
        assert_eq!((date(&t, 11), date(&t, 12)), (11, 12), "it is written to");

        let src = t.resolve(&rp("src")).unwrap();
        t.note(src);
        assert!(!t.get(src).unwrap().noted.load(Relaxed), "a directory");
    }

    #[test]
    fn a_file_whose_save_lost_stays_as_it_was_closed_and_another_takes_its_name() {
        for written in [false, true] {
            let mut t = mounted_tree();
            t.replace_files(true);
            let at = rp("src/a.rs");
            let id = t.resolve(&at).unwrap();
            t.add_lookup(id);
            t.add_open(id);
            t.get(id).unwrap().loosen();
            t.get_mut(id).unwrap().staging = Some(1);
            assert_eq!(t.get(id).unwrap().told((4, 1)), (4, 1));
            // the kernel's own by the time it closes it
            t.tell(id, (5, 30));
            let own = Version {
                hash: [9; 32],
                size: 30,
            };
            let theirs = file(5);
            let mut fx = Vec::new();
            // the turn of whoever saves it, and then of whoever still has it open to write to it
            t.get(id).unwrap().turn.store(true, Relaxed);
            assert!(t.cede(id, Some(own), file(4), &mut fx));
            assert_eq!((t.resolve(&at), fx.len()), (Some(id), 0));
            assert_eq!(
                t.get(id).unwrap().expect_there(9),
                Expect::Is(file(4).version().unwrap())
            );
            // the host saves it again meanwhile
            up(&mut t, "src/a.rs", theirs.clone());
            assert_eq!(t.resolve(&at), Some(id));
            assert_eq!(t.get(id).unwrap().meta.version(), Some(own));
            t.get(id).unwrap().turn.store(false, Relaxed);
            if !written {
                t.get_mut(id).unwrap().staging = None;
            }
            t.end_turn(id, &mut fx);
            let new = t.resolve(&at).unwrap();
            assert_ne!(new, id);
            assert_eq!(t.get(new).unwrap().meta, theirs);
            let n = t.get(id).unwrap();
            assert_eq!(n.told((7, 4)), (5, 30));
            assert_eq!(n.meta.version(), Some(own));
            // nothing gives the old one another length
            let resized = |e: &Effect| matches!(e, Effect::Synth(Synth::Modify { .. }));
            assert!(!fx.iter().any(resized), "{fx:?}");
            // saved once more by whoever still has it open
            let own = Version {
                hash: [8; 32],
                size: 40,
            };
            fx.clear();
            assert!(t.cede(id, Some(own), file(6), &mut fx));
            assert_eq!((t.resolve(&at), fx.len()), (Some(new), 0));
            assert_eq!(t.get(id).unwrap().meta.version(), Some(own));
            assert_eq!(t.get(new).unwrap().meta, theirs);
        }
    }

    #[test]
    fn a_file_another_takes_the_place_of_keeps_no_content_of_another_length() {
        let own = |size| Version {
            hash: [9; 32],
            size,
        };
        for (told, holds, size) in [
            ((5, 7), Some(own(7)), 7),
            ((5, 30), None, 30),
            // the kernel gave no answer
            ((0, 0), Some(own(7)), 7),
        ] {
            let mut t = mounted_tree();
            t.replace_files(true);
            let id = t.resolve(&rp("src/a.rs")).unwrap();
            t.add_lookup(id);
            t.get_mut(id).unwrap().read_ver = Some(own(7));
            // closed with what a save that failed had written
            t.tell(id, told);
            t.save_failed(id, &mut Vec::new());
            assert_ne!(t.resolve(&rp("src/a.rs")), Some(id));
            let n = t.get(id).unwrap();
            assert_eq!((n.meta.version(), n.meta.size), (holds, size));
        }
    }

    #[test]
    fn a_change_of_a_file_whose_save_lost_is_of_what_the_host_has() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let id = t.resolve(&rp("src/a.rs")).unwrap();
        t.add_lookup(id);
        t.get(id).unwrap().turn.store(true, Relaxed);
        let of = |hash| Meta { hash, ..file(4) };
        let mut fx = Vec::new();
        assert!(t.cede(id, file(1).version(), of(None), &mut fx));
        let up = Change::Upsert {
            path: rp("src/a.rs"),
            meta: of(None),
            ver: 77,
        };
        t.apply(&up, &mut fx);
        let key = VerKey {
            index: 9,
            ver: 77,
            size: file(4).size,
        };
        assert_eq!(t.get(id).unwrap().expect_there(9), Expect::Ver(key));
        // and what is deleted or replaced is what was in view
        let own = Expect::Is(file(1).version().unwrap());
        assert_eq!(t.get(id).unwrap().expect(9), own);
    }

    #[test]
    fn a_git_file_somebody_still_writes_to_is_given_the_hosts_length_after() {
        let mut t = GTree::new();
        up(&mut t, ".git", git(dir()));
        up(&mut t, ".git/config", git(file(1)));
        t.set_mounted(true);
        t.replace_files(true);
        let id = t.resolve(&rp(".git/config")).unwrap();
        t.add_lookup(id);
        t.get_mut(id).unwrap().staging = Some(1);
        let mut fx = Vec::new();
        t.answered(id, git(file(2)));
        assert!(!t.cede(id, None, git(file(2)), &mut fx));
        t.host_won(id, &mut fx);
        assert_eq!(fx, []);
        t.end_copy(id, &mut fx);
        assert!(!fx.is_empty());
    }

    #[test]
    fn a_change_told_of_during_a_write_is_shown_after_it_where_files_keep_their_number() {
        let mut t = mounted_tree();
        let id = t.resolve(&rp("src/a.rs")).unwrap();
        t.add_lookup(id);
        t.get_mut(id).unwrap().staging = Some(1);
        t.get_mut(id).unwrap().owed = true;
        t.answered(id, file(2));
        let (mut fx, was) = (Vec::new(), t.get(id).unwrap().others);
        t.end_copy(id, &mut fx);
        assert!(fx.contains(&Effect::InvalInode(id)));
        assert_ne!(t.get(id).unwrap().others, was);
    }

    #[test]
    fn a_file_with_the_number_of_one_that_was_replaced_is_not_taken_for_it() {
        let mut t = mounted_tree();
        t.replace_files(true);
        let src = t.resolve(&rp("src")).unwrap();
        let old = t.resolve(&rp("src/a.rs")).unwrap();
        t.add_lookup(old);
        up(&mut t, "src/a.rs", file(8));
        let Some(Synth::Move { from, .. }) = t.due_move(old) else {
            panic!("its move is due")
        };
        assert!(t.complete_move(src, from.as_str(), src, "a.rs"));
        let new = t.resolve(&rp("src/a.rs"));
        assert_eq!(t.taken_by(old), new);
        t.forget(old, 1);
        assert!(t.get(old).is_none() && t.taken_by(old).is_none());
        up(&mut t, "src/other", file(1));
        assert_eq!(t.resolve(&rp("src/other")), Some(old), "used again");
        assert_eq!(t.taken_by(old), None);
    }

    #[test]
    fn a_name_whose_move_is_overtaken_by_a_change_is_taken_back() {
        let mut t = mounted_tree();
        t.replace_files(true);
        up(&mut t, "dst", dir());
        t.complete_create(ROOT, "dst");
        let (src, id) = (
            t.resolve(&rp("src")).unwrap(),
            t.resolve(&rp("src/a.rs")).unwrap(),
        );
        t.add_lookup(id);
        let mut fx = Vec::new();
        let (from, to) = (rp("src/a.rs"), rp("dst/a.rs"));
        t.apply(&Change::Rename { from, to }, &mut fx);
        let fx = up(&mut t, "dst/a.rs", file(5));
        assert_ne!(t.resolve(&rp("dst/a.rs")), Some(id));
        assert!(fx.contains(&Effect::InvalEntry(src, nm("a.rs"))), "{fx:?}");
        assert!(t.lookup(src, "a.rs").is_none());
    }

    #[test]
    fn a_kernel_that_cannot_forget_names_has_git_changed_through_the_injector() {
        let mut t = mounted_tree();
        t.keeps_names = true;
        t.replace_files(false);
        let made = |fx: &[Effect]| {
            fx.iter()
                .any(|e| matches!(e, Effect::Synth(Synth::Create { .. })))
        };
        assert!(made(&up(&mut t, ".git", git(dir()))));
        t.complete_create(ROOT, ".git");
        let g = t.resolve(&rp(".git")).unwrap();
        t.add_lookup(g);
        assert!(made(&up(&mut t, ".git/HEAD", git(file(2)))));
        let listed = |t: &GTree| {
            let mut l = Vec::new();
            t.list_now(g, &mut l);
            l.len()
        };
        assert_eq!(listed(&t), 0, "git opens what it has seen listed");
        t.complete_create(g, "HEAD");
        assert_eq!(listed(&t), 1);
        let old = t.resolve(&rp(".git/HEAD")).unwrap();
        t.add_lookup(old);
        let fx = up(&mut t, ".git/HEAD", git(file(3)));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Synth(Synth::Move { .. })))
        );
        let new = t.resolve(&rp(".git/HEAD")).unwrap();
        assert_ne!(new, old);
        assert_eq!(t.get(new).unwrap().domain, GDomain::GitRo);
    }

    #[test]
    fn a_git_name_is_there_at_once_where_the_kernel_keeps_names() {
        let git = |mut m: Meta| {
            m.git_ro = true;
            m
        };
        for keeps in [true, false] {
            let mut t = mounted_tree();
            t.keeps_names = keeps;
            let injected = |fx: &[Effect]| {
                fx.iter()
                    .any(|e| matches!(e, Effect::Synth(Synth::Create { .. } | Synth::Move { .. })))
            };
            let fx = up(&mut t, ".git", git(dir()));
            assert_eq!(injected(&fx), !keeps);
            t.complete_create(ROOT, ".git");
            let g = t.resolve(&rp(".git")).unwrap();
            let fx = up(&mut t, ".git/x.tmp", git(file(2)));
            assert_eq!(injected(&fx), !keeps);
            assert_eq!(t.lookup(g, "x.tmp").is_some(), keeps);
            if keeps {
                let id = t.lookup(g, "x.tmp").unwrap().0;
                let told = [
                    Effect::InvalInode(g),
                    Effect::Synth(Synth::Attrib { node: id }),
                ];
                assert_eq!(
                    fx, told,
                    "the kernel drops the names it keeps, watchers hear"
                );
            }
            t.complete_create(g, "x.tmp");
            let mut fx = Vec::new();
            let (from, to) = (rp(".git/x.tmp"), rp(".git/x"));
            t.apply(&Change::Rename { from, to }, &mut fx);
            assert_eq!(injected(&fx), !keeps);
            assert!(fx.contains(&Effect::InvalInode(g)));
            assert!(t.child(g, "x").is_some());
            assert_eq!(t.ghosts.is_empty(), keeps);
            // outside .git an editor's watcher is still shown the file being made
            assert!(injected(&up(&mut t, "src/new.rs", file(3))));
        }
    }

    #[test]
    fn a_git_batch_pauses_before_what_depends_on_the_names_in_it() {
        let put = |p: &str| Change::Upsert {
            path: rp(p),
            meta: file(1),
            ver: 1,
        };
        let gone = |p: &str| Change::Remove { path: rp(p) };
        let (pack, old) = (".git/objects/pack/pack-2.pack", ".git/objects/ab/cdef");
        let (packed, main) = (".git/packed-refs", ".git/refs/heads/main");
        let at = |c: &[Change]| pauses(c);
        // the batches before this one count too
        assert_eq!(at(&[put(main)]), [0]);
        assert_eq!(at(&[gone(old)]), [0]);
        assert_eq!(at(&[put(pack)]), [0; 0]);
        assert_eq!(at(&[put("a"), gone("b"), put("objects/c")]), [0; 0]);
        let batch = [
            put(pack),
            put(packed),
            put("src/main.rs"),
            gone(main),
            gone(old),
            put(".git/HEAD"),
            gone("src/lib.rs"),
            gone(".git/refs/heads/x"),
        ];
        assert_eq!(at(&batch), [1, 3, 7]);
        // a branch may be called objects/x
        assert_eq!(at(&[gone(old), put(".git/refs/heads/objects/x")]), [0]);
        assert_eq!(at(&[put(pack), put(".git/refs/heads/objects/x")]), [1]);
        let bare = [put("a.git/objects/ab/cd"), put("a.git/HEAD")];
        assert_eq!(at(&bare), [1]);
    }

    #[test]
    fn upsert_create_is_hidden_until_injected() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        let fx = up(&mut t, "src/b.rs", file(2));
        assert_eq!(
            fx,
            vec![
                Effect::InvalInode(src),
                Effect::Synth(Synth::Create {
                    parent: src,
                    name: nm("b.rs"),
                    dir: false
                })
            ]
        );
        assert!(t.lookup(src, "b.rs").is_none());
        let mut l = Vec::new();
        t.list(src, &mut l);
        assert_eq!(l.len(), 1);
        let id = t.complete_create(src, "b.rs").unwrap();
        assert_eq!(t.lookup(src, "b.rs").map(|(i, _)| i), Some(id));
        assert!(t.complete_create(src, "b.rs").is_none());

        let fx = up(&mut t, "src/new", dir());
        assert!(matches!(
            fx.last(),
            Some(Effect::Synth(Synth::Create { dir: true, .. }))
        ));
        let fx = up(&mut t, "src/new/inner", file(3));
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::Synth(_))),
            "children of a pending dir go straight to live"
        );
    }

    #[test]
    fn upsert_modify_and_attrib_effects() {
        let mut t = mounted_tree();
        let a = t.resolve(&rp("src/a.rs")).unwrap();
        t.get_mut(a).unwrap().read_ver = Some(Version {
            hash: [1; 32],
            size: 1,
        });
        t.get_mut(a).unwrap().staging = Some(7);
        let fx = up(&mut t, "src/a.rs", file(9));
        assert_eq!(
            fx,
            vec![
                Effect::InvalInode(a),
                Effect::Synth(Synth::Modify { node: a }),
                Effect::Warm(a, [9; 32]),
                Effect::ConflictPending(a)
            ]
        );
        let mut m = file(9);
        m.perm = 0o600;
        let fx = up(&mut t, "src/a.rs", m.clone());
        assert_eq!(
            fx,
            vec![
                Effect::InvalInode(a),
                Effect::Synth(Synth::Attrib { node: a })
            ]
        );
        assert!(up(&mut t, "src/a.rs", m).is_empty());
    }

    #[test]
    fn remove_is_visible_until_injected_then_settles() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        let a = t.resolve(&rp("src/a.rs")).unwrap();
        let mut fx = Vec::new();
        t.apply(
            &Change::Remove {
                path: rp("src/a.rs"),
            },
            &mut fx,
        );
        let synth = Synth::Delete {
            parent: src,
            name: nm("a.rs"),
            dir: false,
        };
        assert_eq!(
            fx,
            vec![Effect::InvalInode(src), Effect::Synth(synth.clone())]
        );
        assert_eq!(
            t.lookup(src, "a.rs").map(|(_, n)| n.vis),
            Some(Vis::PendingDelete)
        );
        fx.clear();
        t.settle(&synth, &mut fx);
        assert_eq!(
            fx,
            vec![Effect::InvalEntry(src, nm("a.rs")), Effect::InvalInode(src)]
        );
        assert!(t.lookup(src, "a.rs").is_none());
        assert!(t.get(a).is_none(), "an unreferenced node is freed");

        up(&mut t, "src/c.rs", file(4));
        t.complete_create(src, "c.rs");
        let mut fx = Vec::new();
        t.apply(
            &Change::Remove {
                path: rp("src/c.rs"),
            },
            &mut fx,
        );
        assert!(t.complete_delete(src, "c.rs"));
        assert!(t.lookup(src, "c.rs").is_none());
    }

    #[test]
    fn rename_keeps_old_name_visible_until_injected() {
        let mut t = mounted_tree();
        up(&mut t, "dst", dir());
        let root_fx = up(&mut t, "dst", dir());
        assert!(root_fx.is_empty());
        let dst = t.resolve(&rp("dst")).unwrap();
        t.complete_create(ROOT, "dst");
        let src = t.resolve(&rp("src")).unwrap();
        let a = t.resolve(&rp("src/a.rs")).unwrap();
        let mut fx = Vec::new();
        t.apply(
            &Change::Rename {
                from: rp("src/a.rs"),
                to: rp("dst/b.rs"),
            },
            &mut fx,
        );
        let mv = Synth::Move {
            from_parent: src,
            from: nm("a.rs"),
            to_parent: dst,
            to: nm("b.rs"),
        };
        assert_eq!(
            fx,
            vec![
                Effect::InvalInode(src),
                Effect::InvalInode(dst),
                Effect::Synth(mv.clone())
            ]
        );
        assert_eq!(t.lookup(src, "a.rs").map(|(i, _)| i), Some(a));
        assert!(t.lookup(dst, "b.rs").is_none());
        assert_eq!(t.rel_path(a).unwrap().as_str(), "dst/b.rs");
        let mut vis = String::new();
        assert!(t.visible_path_of(a, &mut vis));
        assert_eq!(vis, "src/a.rs");
        let mut l = Vec::new();
        t.list(src, &mut l);
        assert_eq!(l, vec![(a, Some(nm("a.rs")))]);

        assert!(!t.complete_move(src, "a.rs", dst, "other"));
        assert!(t.complete_move(src, "a.rs", dst, "b.rs"));
        assert!(t.lookup(src, "a.rs").is_none());
        assert_eq!(t.lookup(dst, "b.rs").map(|(i, _)| i), Some(a));

        let mut fx = Vec::new();
        t.apply(
            &Change::Rename {
                from: rp("dst/b.rs"),
                to: rp("src/z.rs"),
            },
            &mut fx,
        );
        fx.clear();
        t.settle(
            &Synth::Move {
                from_parent: dst,
                from: nm("b.rs"),
                to_parent: src,
                to: nm("z.rs"),
            },
            &mut fx,
        );
        assert!(fx.contains(&Effect::InvalEntry(dst, nm("b.rs"))));
        assert!(fx.contains(&Effect::InvalEntry(src, nm("z.rs"))));
        assert_eq!(t.lookup(src, "z.rs").map(|(i, _)| i), Some(a));
    }

    fn deletes(fx: &[Effect]) -> Vec<String> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Synth(Synth::Delete { name, .. }) => Some(name.as_str().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn removed_dir_deletes_known_entries_bottom_up() {
        let mut t = mounted_tree();
        for (p, m) in [
            ("src/d", dir()),
            ("src/d/e", dir()),
            ("src/d/e/f", file(5)),
            ("src/d/g", file(6)),
            ("src/d/u", dir()),
            ("src/d/u/x", file(7)),
        ] {
            up(&mut t, p, m);
            let (dir, name) = rp(p)
                .split_last()
                .map(|(d, n)| (d.to_owned(), n.to_owned()))
                .unwrap();
            let parent = t.resolve(&rp(&dir)).unwrap();
            t.complete_create(parent, &name);
        }
        for p in ["src/d", "src/d/e"] {
            t.add_lookup(t.resolve(&rp(p)).unwrap());
        }
        let mut fx = Vec::new();
        t.apply(&Change::Remove { path: rp("src/d") }, &mut fx);
        let d = deletes(&fx);
        let at = |n: &str| {
            d.iter()
                .position(|x| x == n)
                .unwrap_or_else(|| panic!("{n}: {d:?}"))
        };
        assert!(at("f") < at("e") && at("e") < at("d") && at("g") < at("d") && at("u") < at("d"));
        assert!(
            !d.iter().any(|x| x == "x"),
            "a directory the kernel never looked up has no watchers"
        );
        let src = t.resolve(&rp("src")).unwrap();
        assert_eq!(
            t.lookup(src, "d").map(|(_, n)| n.vis),
            Some(Vis::PendingDelete)
        );
        let e = t.resolve(&rp("src/d/e")).unwrap();
        assert!(t.complete_delete(e, "f"));
        assert!(t.complete_delete(t.resolve(&rp("src/d")).unwrap(), "e"));
    }

    #[test]
    fn ctime_only_change_raises_no_attrib() {
        let mut t = mounted_tree();
        let mut m = file(1);
        m.ctime_ns = 99;
        let fx = up(&mut t, "src/a.rs", m.clone());
        assert!(!fx.iter().any(|e| matches!(e, Effect::Synth(_))), "{fx:?}");
        m.mtime_ns = 100;
        let fx = up(&mut t, "src/a.rs", m);
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Synth(Synth::Attrib { .. })))
        );
    }

    #[test]
    fn rename_over_keeps_the_replaced_node_visible_until_injected() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        up(&mut t, "src/b.rs", file(2));
        t.complete_create(src, "b.rs");
        let a = t.resolve(&rp("src/a.rs")).unwrap();
        let b = t.resolve(&rp("src/b.rs")).unwrap();
        t.add_lookup(b);
        let mut fx = Vec::new();
        t.apply(
            &Change::Rename {
                from: rp("src/a.rs"),
                to: rp("src/b.rs"),
            },
            &mut fx,
        );
        // readers get the new file at once; the injector's rename finds the inode it replaces
        assert_eq!(t.lookup(src, "b.rs").map(|(i, _)| i), Some(a));
        assert_eq!(t.lookup_as(src, "b.rs", true).map(|(i, _)| i), Some(b));
        assert_eq!(t.lookup(src, "a.rs").map(|(i, _)| i), Some(a));
        let mut l = Vec::new();
        t.list(src, &mut l);
        assert!(
            l.contains(&(a, None)) && l.contains(&(a, Some(nm("a.rs")))),
            "{l:?}"
        );
        assert!(t.complete_move(src, "a.rs", src, "b.rs"));
        assert_eq!(t.lookup_as(src, "b.rs", true).map(|(i, _)| i), Some(a));
    }

    fn entry(parent: u32, name: &str, meta: Meta) -> SnapEntry {
        SnapEntry {
            parent,
            name: nm(name),
            meta,
            ver: 0,
        }
    }

    #[test]
    fn upserts_and_snapshots_store_the_host_ver() {
        let mut t = GTree::new();
        let mut fx = Vec::new();
        let upsert = |t: &mut GTree, p: &str, meta: Meta, ver: Seq, fx: &mut Vec<Effect>| {
            t.apply(
                &Change::Upsert {
                    path: rp(p),
                    meta,
                    ver,
                },
                fx,
            );
        };
        upsert(&mut t, "src", dir(), 4, &mut fx);
        upsert(&mut t, "src/a.rs", file(1), 5, &mut fx);
        let a = t.resolve(&rp("src/a.rs")).unwrap();
        assert_eq!(
            t.get(t.resolve(&rp("src")).unwrap()).map(|n| n.ver),
            Some(4)
        );
        assert_eq!(t.get(a).map(|n| n.ver), Some(5));
        upsert(&mut t, "src/a.rs", file(2), 9, &mut fx);
        assert_eq!(t.get(a).map(|n| n.ver), Some(9));

        let mut out = Vec::new();
        t.export(&mut |e| out.push((e.name.as_str().to_owned(), e.ver)));
        assert_eq!(out, vec![("src".to_owned(), 4), ("a.rs".to_owned(), 9)]);

        let mut s = GTree::new();
        let mut snap = vec![entry(0, "d", dir()), entry(1, "f", file(3))];
        snap[0].ver = 11;
        snap[1].ver = 12;
        s.apply_snapshot_part(&snap, true, &mut fx).unwrap();
        let f = s.resolve(&rp("d/f")).unwrap();
        assert_eq!(s.get(f).map(|n| n.ver), Some(12));
        assert_eq!(s.get(s.resolve(&rp("d")).unwrap()).map(|n| n.ver), Some(11));
    }

    fn pending(tag: u8) -> Meta {
        Meta {
            hash: None,
            ..file(tag)
        }
    }

    fn upv(t: &mut GTree, p: &str, meta: Meta, ver: Seq) -> Vec<Effect> {
        let mut fx = Vec::new();
        t.apply(
            &Change::Upsert {
                path: rp(p),
                meta,
                ver,
            },
            &mut fx,
        );
        fx
    }

    #[test]
    fn learn_hash_needs_the_matching_ver_and_is_not_a_content_change() {
        let mut t = GTree::new();
        upv(&mut t, "f", pending(3), 7);
        let f = t.resolve(&rp("f")).unwrap();
        t.set_mounted(true);
        assert!(t.get(f).unwrap().is_pending());
        assert!(!t.learn_hash(f, 8, [3; 32]));
        assert!(t.get(f).unwrap().is_pending());
        assert!(!t.learn_hash(ROOT, 0, [3; 32]));
        assert!(!t.learn_hash(999, 7, [3; 32]));

        assert!(t.learn_hash(f, 7, [3; 32]));
        assert_eq!(t.get(f).unwrap().meta.hash, Some([3; 32]));
        assert!(!t.get(f).unwrap().is_pending());
        assert!(
            !t.learn_hash(f, 7, [9; 32]),
            "a known hash is never replaced"
        );
        assert_eq!(t.get(f).unwrap().meta.hash, Some([3; 32]));

        // the host announcing the same entry again, with or without the hash, changes nothing
        assert!(upv(&mut t, "f", pending(3), 7).is_empty());
        assert_eq!(t.get(f).unwrap().meta.hash, Some([3; 32]));
        assert!(upv(&mut t, "f", file(3), 7).is_empty());
    }

    #[test]
    fn a_pending_upsert_is_a_content_change_only_with_a_new_ver() {
        let mut t = GTree::new();
        upv(&mut t, "src", dir(), 1);
        upv(&mut t, "src/a", pending(3), 5);
        let a = t.resolve(&rp("src/a")).unwrap();
        t.set_mounted(true);

        assert!(upv(&mut t, "src/a", pending(3), 5).is_empty());
        assert!(
            upv(&mut t, "src/a", file(3), 5).is_empty(),
            "known hash, same ver"
        );
        let fx = upv(&mut t, "src/a", pending(3), 6);
        assert_eq!(
            fx,
            vec![
                Effect::InvalInode(a),
                Effect::Synth(Synth::Modify { node: a })
            ]
        );
        assert_eq!(t.get(a).unwrap().ver, 6);

        // an open reader gets a warm hint for the pending file instead of a hash
        t.get_mut(a).unwrap().read_ver = Some(Version {
            hash: [3; 32],
            size: 3,
        });
        let fx = upv(&mut t, "src/a", pending(3), 7);
        assert!(fx.contains(&Effect::WarmPending(a)), "{fx:?}");
        assert!(!fx.iter().any(|e| matches!(e, Effect::Warm(..))));

        // two known hashes still decide by hash alone
        let mut t = mounted_tree();
        let a = t.resolve(&rp("src/a.rs")).unwrap();
        assert!(upv(&mut t, "src/a.rs", file(1), 40).is_empty());
        assert!(upv(&mut t, "src/a.rs", file(2), 40).contains(&Effect::InvalInode(a)));
    }

    #[test]
    fn directory_upserts_with_a_new_ver_are_not_content_changes() {
        let mut t = GTree::new();
        upv(&mut t, "src", dir(), 1);
        t.set_mounted(true);
        assert!(upv(&mut t, "src", dir(), 2).is_empty());
    }

    #[test]
    fn expect_names_the_version_a_node_is_known_by() {
        let mut t = GTree::new();
        upv(&mut t, "known", file(1), 2);
        upv(&mut t, "pend", pending(4), 3);
        upv(&mut t, "d", dir(), 4);
        upv(
            &mut t,
            "s",
            Meta {
                kind: Kind::Symlink,
                ..file(1)
            },
            5,
        );
        let n = |name: &str| t.get(t.resolve(&rp(name)).unwrap()).unwrap();
        assert_eq!(
            n("known").expect(9),
            Expect::Is(Version {
                hash: [1; 32],
                size: 1
            })
        );
        let key = VerKey {
            index: 9,
            ver: 3,
            size: 4,
        };
        assert_eq!(n("pend").expect(9), Expect::Ver(key));
        assert_eq!(n("pend").ver_key(9), Some(key));
        assert_eq!(n("known").ver_key(9), None);
        assert_eq!(n("d").ver_key(9), None);
        assert_eq!(n("d").expect(9), Expect::Dir);
        assert_eq!(n("s").expect(9), Expect::Any);
        assert!(n("pend").is_pending() && !n("known").is_pending() && !n("d").is_pending());
        for f in ["known", "pend"] {
            assert_ne!(n(f).expect(9), Expect::Any);
        }
    }

    #[test]
    fn pending_list_is_in_node_order_bounded_and_skips_guest_only_files() {
        let mut t = GTree::new();
        upv(&mut t, "d", dir(), 1);
        upv(&mut t, "d/p1", pending(1), 10);
        upv(&mut t, "known", file(2), 11);
        upv(&mut t, "p2", pending(3), 12);
        upv(&mut t, "d/p3", pending(4), 13);
        let d = t.resolve(&rp("d")).unwrap();
        t.insert(d, nm("local"), pending(5), GDomain::Local, Vis::Live);
        let id = |p: &str| t.resolve(&rp(p)).unwrap();
        let all = t.pending_list(100);
        assert_eq!(
            all,
            vec![
                (id("d/p1"), rp("d/p1"), 10),
                (id("p2"), rp("p2"), 12),
                (id("d/p3"), rp("d/p3"), 13)
            ]
        );
        assert_eq!(t.pending_list(2), all[..2].to_vec());
        assert!(t.pending_list(0).is_empty());

        // a cursor walks on past entries still pending instead of starting over at the first slot
        let (first, at) = t.pending_from(0, 2);
        assert_eq!(first, all[..2].to_vec());
        let (rest, end) = t.pending_from(at, 2);
        assert_eq!(rest, all[2..].to_vec());
        assert_eq!(t.pending_from(end, 2), (Vec::new(), end));
    }

    #[test]
    fn snapshot_parts_keep_the_ver_of_pending_entries() {
        let mut t = GTree::new();
        let mut fx = Vec::new();
        let mut e = entry(0, "f", pending(2));
        e.ver = 21;
        t.apply_snapshot_part(&[e.clone()], true, &mut fx).unwrap();
        let f = t.resolve(&rp("f")).unwrap();
        assert_eq!(t.get(f).map(|n| (n.ver, n.is_pending())), Some((21, true)));
        assert!(t.learn_hash(f, 21, [2; 32]));
        t.snapshot_reset();
        t.apply_snapshot_part(&[e], true, &mut fx).unwrap();
        assert_eq!(t.get(f).unwrap().meta.hash, Some([2; 32]));
    }

    #[test]
    fn snapshot_rejects_forward_parents_and_file_parents() {
        let mut t = GTree::new();
        let mut fx = Vec::new();
        assert!(
            t.apply_snapshot_part(
                &[entry(0, "a", dir()), entry(2, "b", file(1))],
                true,
                &mut fx
            )
            .is_err()
        );
        t.snapshot_reset();
        assert!(
            t.apply_snapshot_part(
                &[entry(0, "a", dir()), entry(1, "b", file(1))],
                false,
                &mut fx
            )
            .is_ok()
        );
        assert!(
            t.apply_snapshot_part(&[entry(3, "c", file(1))], true, &mut fx)
                .is_err()
        );
        t.snapshot_reset();
        assert!(
            t.apply_snapshot_part(
                &[entry(0, "f", file(1)), entry(1, "x", file(2))],
                true,
                &mut fx
            )
            .is_err()
        );
    }

    #[test]
    fn snapshot_diff_removes_missing_and_keeps_local() {
        let mut t = GTree::new();
        let mut fx = Vec::new();
        let parts = [
            entry(0, "a", dir()),
            entry(1, "x", file(1)),
            entry(0, "gone", file(2)),
        ];
        t.apply_snapshot_part(&parts, true, &mut fx).unwrap();
        assert!(fx.is_empty(), "the first load is silent");
        assert_eq!(t.files(), 3);
        let a = t.resolve(&rp("a")).unwrap();
        let local = t.insert(a, nm("target"), dir(), GDomain::Local, Vis::Live);
        t.set_mounted(true);
        t.apply_snapshot_part(&[entry(0, "a", dir())], false, &mut fx)
            .unwrap();
        t.apply_snapshot_part(&[entry(1, "x", file(5))], true, &mut fx)
            .unwrap();
        let x = t.resolve(&rp("a/x")).unwrap();
        assert!(fx.contains(&Effect::Synth(Synth::Modify { node: x })));
        assert!(fx.contains(&Effect::Synth(Synth::Delete {
            parent: ROOT,
            name: nm("gone"),
            dir: false
        })));
        assert_eq!(t.lookup(a, "target").map(|(i, _)| i), Some(local));
        let mut out = Vec::new();
        t.export(&mut |e| out.push(e));
        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .all(|e| e.name.as_str() != "target" && e.name.as_str() != "gone")
        );
    }

    #[test]
    fn snapshot_never_reverts_a_commit_acked_on_the_same_link() {
        let mut t = GTree::new();
        let mut fx = Vec::new();
        t.apply_snapshot_part(&[entry(0, "a", file(1))], true, &mut fx)
            .unwrap();
        t.clear_acked();
        // guest commits: a new version of a, and a new file b the snapshot below predates
        let a = t.resolve(&rp("a")).unwrap();
        up(&mut t, "a", file(2));
        up(&mut t, "b", file(3));
        let b = t.resolve(&rp("b")).unwrap();
        t.note_acked(a);
        t.note_acked(b);
        t.snapshot_reset();
        t.apply_snapshot_part(&[entry(0, "a", file(1))], true, &mut fx)
            .unwrap();
        assert_eq!(t.get(a).map(|n| n.meta.hash), Some(file(2).hash));
        assert_eq!(t.resolve(&rp("b")), Some(b));
        // once that snapshot is in, later ones apply in full again
        t.snapshot_reset();
        t.apply_snapshot_part(&[entry(0, "a", file(1))], true, &mut fx)
            .unwrap();
        assert_eq!(t.get(a).map(|n| n.meta.hash), Some(file(1).hash));
        assert!(t.resolve(&rp("b")).is_none());
    }

    // a commit that failed after the last close is told to the next flush, fsync or write, once
    #[test]
    fn a_late_write_error_is_handed_out_once() {
        let mut t = GTree::new();
        up(&mut t, "f", file(1));
        let f = t.resolve(&rp("f")).unwrap();
        t.add_open(f);
        assert!(t.set_werr(f, libc::ECANCELED));
        assert_eq!(t.take_werr(f), libc::ECANCELED);
        assert_eq!(t.take_werr(f), 0);
        assert!(
            t.set_werr(f, libc::EIO),
            "a taken error leaves room for the next"
        );
        assert!(
            !t.set_werr(f, libc::ECANCELED),
            "one still waiting is replaced"
        );
        assert_eq!(t.take_werr(f), libc::ECANCELED);
    }

    #[test]
    fn a_late_write_error_needs_a_handle_to_tell() {
        let mut t = GTree::new();
        up(&mut t, "f", file(1));
        let f = t.resolve(&rp("f")).unwrap();
        assert!(!t.set_werr(f, libc::ECANCELED));
        assert_eq!(t.take_werr(f), 0);
        assert!(!t.set_werr(DETACHED + 4096, libc::EIO));
    }

    #[test]
    fn nodeids_are_reused_only_after_forget() {
        let mut t = GTree::new();
        up(&mut t, "f", file(1));
        let f = t.resolve(&rp("f")).unwrap();
        let g0 = t.get(f).unwrap().r#gen;
        t.add_lookup(f);
        let mut fx = Vec::new();
        t.apply(&Change::Remove { path: rp("f") }, &mut fx);
        assert!(t.resolve(&rp("f")).is_none());
        assert!(
            t.get(f).is_some_and(|n| !n.attached()),
            "kernel-referenced node survives removal"
        );
        up(&mut t, "g", file(2));
        let g = t.resolve(&rp("g")).unwrap();
        assert_ne!(g, f);
        let mut s = String::new();
        assert!(!t.path_of(f, &mut s));
        t.forget(f, 1);
        assert!(t.get(f).is_none());
        up(&mut t, "h", file(3));
        let h = t.resolve(&rp("h")).unwrap();
        assert_eq!(h, f);
        assert!(t.get(h).unwrap().r#gen > g0);
        t.forget(ROOT, 10);
        assert!(t.get(ROOT).is_some());
    }

    #[test]
    fn a_shared_forget_asks_for_the_slot_only_at_zero_unattached_and_unopened() {
        let mut t = GTree::new();
        up(&mut t, "f", file(1));
        let f = t.resolve(&rp("f")).unwrap();
        t.add_lookup(f);
        t.add_lookup(f);
        assert!(!t.drop_lookups(f, 1), "one lookup is still held");
        assert!(!t.drop_lookups(f, 1), "an attached node stays");
        assert!(t.get(f).is_some());
        t.add_lookup(f);
        t.add_open(f);
        let mut fx = Vec::new();
        t.apply(&Change::Remove { path: rp("f") }, &mut fx);
        assert!(t.get(f).is_some_and(|n| !n.attached()));
        assert!(!t.drop_lookups(f, 1), "an open handle keeps the slot");
        assert!(t.drop_open(f), "the last close asks for the slot");
        t.reap(f);
        assert!(t.get(f).is_none());

        up(&mut t, "g", file(2));
        let g = t.resolve(&rp("g")).unwrap();
        t.add_lookup(g);
        t.apply(&Change::Remove { path: rp("g") }, &mut fx);
        assert!(t.get(g).is_some());
        assert!(
            t.drop_lookups(g, 5),
            "an oversized forget saturates at zero"
        );
        t.reap(g);
        assert!(t.get(g).is_none());
        assert!(!t.drop_lookups(g, 1), "a freed slot is not asked for twice");
        assert!(!t.drop_lookups(ROOT, 10));
        assert!(t.get(ROOT).is_some());
    }

    #[test]
    fn domains_follow_host_meta_and_guest_rules() {
        let mut t = GTree::new();
        up(
            &mut t,
            ".git",
            Meta {
                git_ro: true,
                ..dir()
            },
        );
        up(
            &mut t,
            ".git/HEAD",
            Meta {
                git_ro: true,
                ..file(1)
            },
        );
        up(&mut t, "src", dir());
        let git = t.resolve(&rp(".git")).unwrap();
        assert_eq!(t.get(git).unwrap().domain, GDomain::GitRo);
        assert_eq!(
            t.get(t.resolve(&rp(".git/HEAD")).unwrap()).unwrap().domain,
            GDomain::GitRo
        );
        assert_eq!(
            t.get(t.resolve(&rp("src")).unwrap()).unwrap().domain,
            GDomain::Synced
        );

        assert_eq!(
            domain_for_new(GDomain::Synced, Class::Synced),
            Ok(GDomain::Synced)
        );
        assert_eq!(
            domain_for_new(GDomain::Synced, Class::Ignored),
            Ok(GDomain::Local)
        );
        assert_eq!(
            domain_for_new(GDomain::Local, Class::Synced),
            Ok(GDomain::Local)
        );
        assert_eq!(
            domain_for_new(GDomain::GitRo, Class::Ignored),
            Err(Refuse::ReadOnly)
        );
        assert_eq!(
            domain_for_new(GDomain::Synced, Class::GitRo),
            Err(Refuse::ReadOnly)
        );
        assert_eq!(
            domain_for_new(GDomain::Synced, Class::Internal),
            Err(Refuse::Invalid)
        );

        // the host making a directory the guest has only locally merges the two: nothing guest-only is lost
        let src = t.resolve(&rp("src")).unwrap();
        let mine = t.insert(src, nm("mine"), dir(), GDomain::Local, Vis::Live);
        let kept = t.insert(mine, nm("g.txt"), file(9), GDomain::Local, Vis::Live);
        t.set_mounted(true);
        let fx = up(&mut t, "src/mine", dir());
        assert_eq!(t.resolve(&rp("src/mine")), Some(mine));
        assert_eq!(t.get(mine).unwrap().domain, GDomain::Synced);
        assert_eq!(t.resolve(&rp("src/mine/g.txt")), Some(kept));
        assert!(fx.contains(&Effect::Promote(rp("src/mine"))));
        assert!(!fx.iter().any(|e| matches!(e, Effect::LocalDiscarded(_))));

        // a guest-only file the host also makes loses to the host copy
        t.insert(src, nm("out"), file(3), GDomain::Local, Vis::Live);
        let fx = up(&mut t, "src/out", dir());
        assert!(fx.contains(&Effect::LocalDiscarded(rp("src/out"))));
        let out = t.resolve(&rp("src/out")).unwrap();
        assert_eq!(t.get(out).unwrap().domain, GDomain::Synced);
        assert_eq!(t.get(out).unwrap().vis, Vis::PendingCreate);
        let mut fx = Vec::new();
        t.apply(
            &Change::Remove {
                path: rp("src/out"),
            },
            &mut fx,
        );
        assert!(fx.is_empty(), "a node the kernel never saw leaves silently");
        assert!(t.resolve(&rp("src/out")).is_none());
    }

    fn names(t: &GTree, dir: NodeId) -> Vec<(NodeId, String)> {
        let mut l = Vec::new();
        t.list(dir, &mut l);
        let mut v: Vec<_> = l
            .into_iter()
            .map(|(id, g)| {
                let n = g.unwrap_or_else(|| t.get(id).unwrap().name.clone());
                (id, n.as_str().to_owned())
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn overlay_links_share_one_node_until_the_last_name_goes() {
        let mut t = GTree::new();
        let tg = t.insert(ROOT, nm("target"), dir(), GDomain::Local, Vis::Live);
        let sub = t.insert(tg, nm("sub"), dir(), GDomain::Local, Vis::Live);
        let a = t.insert(tg, nm("a"), file(1), GDomain::Local, Vis::Live);
        assert!(t.add_link(a, sub, nm("b")));
        assert!(t.add_link(a, tg, nm("c")));
        assert!(!t.add_link(a, tg, nm("c")), "a taken name");
        assert!(!t.add_link(sub, tg, nm("d")), "directories have one name");
        assert_eq!(t.child(sub, "b"), Some(a));
        assert_eq!(names(&t, sub), vec![(a, "b".to_owned())]);
        assert_eq!(names(&t, tg).len(), 3);

        // the node's own name goes: another name takes its place
        t.remove_at(a, tg, "a");
        let n = t.get(a).unwrap();
        assert!(n.attached());
        assert_ne!((n.parent, n.name.as_str()), (tg, "a"));
        assert_eq!(t.child(tg, "a"), None);

        // renaming one name moves only that name
        assert!(t.relink(a, (sub, "b"), tg, nm("e")));
        assert_eq!(t.child(sub, "b"), None);
        assert_eq!(t.child(tg, "e"), Some(a));
        assert_eq!(t.child(tg, "c"), Some(a));

        // a host file replacing one name leaves the other
        let mut fx = Vec::new();
        t.detach_at(a, tg, "e", &mut fx);
        assert_eq!(t.child(tg, "c"), Some(a));
        assert!(!t.has_links(a));
        t.remove_at(a, tg, "c");
        assert!(t.get(a).is_none_or(|n| !n.attached()));
        assert_eq!(names(&t, tg), vec![(sub, "sub".to_owned())]);

        // removing a directory drops the names inside it and keeps the file reachable elsewhere
        let f = t.insert(tg, nm("f"), file(2), GDomain::Local, Vis::Live);
        assert!(t.add_link(f, sub, nm("g")));
        t.remove(sub);
        assert_eq!(t.child(tg, "f"), Some(f));
        assert!(!t.has_links(f));
        let f2 = t.insert(tg, nm("f2"), file(3), GDomain::Local, Vis::Live);
        let s2 = t.insert(tg, nm("s2"), dir(), GDomain::Local, Vis::Live);
        assert!(t.add_link(f2, s2, nm("h")));
        t.remove_at(f2, tg, "f2");
        t.remove(s2);
        assert!(t.get(f2).is_none_or(|n| !n.attached()));
    }

    #[test]
    fn exchange_swaps_two_overlay_names() {
        let mut t = GTree::new();
        let tg = t.insert(ROOT, nm("target"), dir(), GDomain::Local, Vis::Live);
        let a = t.insert(tg, nm("a"), file(1), GDomain::Local, Vis::Live);
        let d = t.insert(tg, nm("d"), dir(), GDomain::Local, Vis::Live);
        assert!(t.exchange((a, tg, &nm("a")), (d, tg, &nm("d"))));
        assert_eq!(t.child(tg, "a"), Some(d));
        assert_eq!(t.child(tg, "d"), Some(a));
        assert_eq!(t.get(a).unwrap().name.as_str(), "d");
        assert_eq!(t.rel_path(d).unwrap().as_str(), "target/a");
        let inner = t.insert(d, nm("x"), file(2), GDomain::Local, Vis::Live);
        assert!(
            !t.exchange((d, tg, &nm("a")), (inner, d, &nm("x"))),
            "a directory cannot swap with its own child"
        );
    }

    #[test]
    fn a_directory_whose_rename_the_host_told_of_first_shows_what_it_listed_there() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        t.add_lookup(src);
        for e in up(&mut t, "lib", dir()) {
            if let Effect::Synth(s) = e {
                t.settle(&s, &mut Vec::new());
            }
        }
        let mut fx = up(&mut t, "lib/b.rs", file(2));
        t.apply(&Change::Remove { path: rp("src") }, &mut fx);
        assert!(t.relink(src, (ROOT, "src"), ROOT, nm("lib")));
        while let Some(e) = fx.pop() {
            if let Effect::Synth(s) = e {
                t.settle(&s, &mut fx);
            }
        }
        assert_eq!(t.lookup(ROOT, "lib").map(|(id, _)| id), Some(src));
        assert!(t.lookup(src, "b.rs").is_some());
        assert!(t.lookup(src, "a.rs").is_none());
    }

    #[test]
    fn only_the_last_word_on_a_name_counts_after_an_absence() {
        let put = |p: &str, meta: Meta| Change::Upsert {
            path: rp(p),
            meta,
            ver: 1,
        };
        let gone = |p: &str| Change::Remove { path: rp(p) };
        let missed = [
            put("a", dir()),
            gone("a"),
            put("a", file(1)),
            put("a", file(2)),
            gone("d"),
            put("d", dir()),
            put("x", file(3)),
            gone("x"),
            put("e", dir()),
            put("e/f", file(4)),
            put("e", dir_meta(0o700)),
        ];
        let past = [
            true, true, true, false, false, false, true, false, false, false, false,
        ];
        assert_eq!(outdated(&missed), past);
        let moved = Change::Rename {
            from: rp("a"),
            to: rp("b"),
        };
        let with_move = [put("a", file(1)), moved, put("a", file(2))];
        assert_eq!(
            outdated(&with_move),
            [false; 3],
            "a move is not looked past"
        );
    }

    // a directory this guest made whose mk the host has not answered
    fn pending_dir(t: &mut GTree, parent: NodeId, name: &str, ticket: u64) -> NodeId {
        let id = t.insert_dir(parent, nm(name), dir(), GDomain::Synced);
        t.get_mut(id).unwrap().unacked = Some(ticket);
        id
    }

    #[test]
    fn a_directory_shown_as_deleted_stays_for_what_was_made_in_it_since() {
        for by_kernel in [false, true] {
            let mut t = mounted_tree();
            let src = t.resolve(&rp("src")).unwrap();
            t.add_lookup(src);
            let mut fx = Vec::new();
            t.apply(&Change::Remove { path: rp("src") }, &mut fx);
            assert_eq!(t.get(src).unwrap().vis, Vis::PendingDelete);
            let made = pending_dir(&mut t, src, "new", 7);
            if by_kernel {
                // or the kernel would take the directory for a dead one
                assert!(!t.complete_delete(ROOT, "src"));
            } else {
                let (parent, name, dir) = (ROOT, nm("src"), true);
                t.settle(&Synth::Delete { parent, name, dir }, &mut fx);
            }
            assert_eq!(t.resolve(&rp("src/new")), Some(made));
            let old = t.resolve(&rp("src/a.rs")).and_then(|id| t.get(id));
            assert!(old.is_none_or(|n| n.vis == Vis::PendingDelete));
            // the host refuses it, and nothing keeps the directory any more
            t.rollback(made, libc::EIO, &mut fx);
            t.prune(src, &mut fx);
            assert_eq!(t.get(src).unwrap().vis, Vis::PendingDelete);
        }
    }

    #[test]
    fn a_host_remove_leaves_a_pending_directory_alone() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        let d = pending_dir(&mut t, src, "d", 7);
        let mut fx = Vec::new();
        t.apply(&Change::Remove { path: rp("src/d") }, &mut fx);
        assert!(fx.is_empty());
        assert_eq!(t.resolve(&rp("src/d")), Some(d));
        assert_eq!(t.get(d).unwrap().vis, Vis::Live);

        t.get_mut(d).unwrap().unacked = None;
        t.apply(&Change::Remove { path: rp("src/d") }, &mut fx);
        assert_eq!(t.get(d).unwrap().vis, Vis::PendingDelete);
    }

    #[test]
    fn a_host_entry_over_a_pending_directory_takes_its_meta_or_replaces_it() {
        let mut t = mounted_tree();
        let src = t.resolve(&rp("src")).unwrap();
        let d = pending_dir(&mut t, src, "d", 7);
        up(&mut t, "src/d", dir_meta(0o700));
        assert_eq!(t.resolve(&rp("src/d")), Some(d));
        assert_eq!(t.get(d).unwrap().meta.perm, 0o700);
        assert_eq!(
            t.get(d).unwrap().unacked,
            Some(7),
            "still waiting for its own"
        );

        up(&mut t, "src/d", file(4));
        let now = t.resolve(&rp("src/d")).unwrap();
        assert_eq!(t.get(now).unwrap().meta.kind, Kind::File);
        assert_eq!(t.get(now).unwrap().unacked, None);
    }

    #[test]
    fn a_snapshot_keeps_a_pending_directory_with_its_ancestors_and_its_own_meta() {
        let mut t = GTree::new();
        let mut fx = Vec::new();
        t.apply_snapshot_part(&[entry(0, "a", dir())], true, &mut fx)
            .unwrap();
        let a = t.resolve(&rp("a")).unwrap();
        let p = pending_dir(&mut t, a, "p", 3);
        let q = t.insert_dir(a, nm("q"), dir(), GDomain::Synced);
        let deep = pending_dir(&mut t, q, "deep", 4);

        t.apply_snapshot_part(&[entry(0, "a", dir())], true, &mut fx)
            .unwrap();
        assert_eq!(t.resolve(&rp("a/p")), Some(p));
        assert_eq!(t.resolve(&rp("a/q")), Some(q), "ancestor of a pending one");
        assert_eq!(t.resolve(&rp("a/q/deep")), Some(deep));

        t.get_mut(deep).unwrap().unacked = None;
        t.get_mut(p).unwrap().unacked = None;
        t.apply_snapshot_part(&[entry(0, "a", dir())], true, &mut fx)
            .unwrap();
        assert!(t.resolve(&rp("a/p")).is_none() && t.resolve(&rp("a/q")).is_none());

        let p = pending_dir(&mut t, a, "p", 5);
        let theirs = Meta {
            perm: 0o700,
            ..dir()
        };
        t.apply_snapshot_part(
            &[entry(0, "a", dir()), entry(1, "p", theirs)],
            true,
            &mut fx,
        )
        .unwrap();
        assert_eq!(t.get(p).unwrap().meta.perm, 0o755, "the guest is the truth");
    }

    #[test]
    fn rollback_removes_the_subtree_bottom_up_and_names_what_to_drop() {
        let mut t = GTree::new();
        let a = pending_dir(&mut t, ROOT, "a", 1);
        let b = pending_dir(&mut t, a, "b", 2);
        let f = t.insert(b, nm("f"), file(1), GDomain::Synced, Vis::Live);
        t.get_mut(f).unwrap().staging = Some(9);
        t.add_open(f);
        let g = t.insert(a, nm("g"), file(2), GDomain::Synced, Vis::Live);
        t.get_mut(g).unwrap().staging = Some(4);
        let keep = t.insert(ROOT, nm("keep"), dir(), GDomain::Synced, Vis::Live);

        let mut fx = Vec::new();
        let (mut staging, told) = t.rollback(a, libc::EIO, &mut fx);
        staging.sort_unstable();
        assert_eq!((staging, told), (vec![4, 9], 1));
        assert!(t.resolve(&rp("a")).is_none());
        assert_eq!(t.resolve(&rp("keep")), Some(keep));
        assert_eq!(t.take_werr(f), libc::EIO, "the open file is told");
        assert_eq!(t.take_werr(f), 0);
        assert!(
            t.get(f)
                .is_some_and(|n| !n.attached() && n.unacked.is_none())
        );

        let at = |e: Effect| fx.iter().position(|x| *x == e).unwrap();
        let (fb, ba, ar) = (
            at(Effect::InvalEntry(b, nm("f"))),
            at(Effect::InvalEntry(a, nm("b"))),
            at(Effect::InvalEntry(ROOT, nm("a"))),
        );
        assert!(fb < ba && ba < ar, "children go before their parent");
        assert!(fx.contains(&Effect::InvalInode(ROOT)));
        assert!(fx.contains(&Effect::InvalInode(f)));
    }
}
