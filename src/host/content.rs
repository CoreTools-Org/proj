use super::{Core, apply, commit, lock, rules_from_tree, wire};
use crate::sys::fd::{AsFd, BorrowedFd};
use crate::sys::fs::{self, Errno, Mode, OFlags, RenameFlags};
use crate::{
    ignore::{
        repo,
        rules::{Class, Rules},
    },
    index::{
        persist, scan,
        tree::{Domain, Entry, Observed, StatKey, Tree},
    },
    proto::{Kind, Meta, Op, RelPath, Seq, Version, WireErr},
    sys,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

// fills one batch read runs side by side, so a directory's cold files cost about one fetch
const FILL_PAR: usize = 32;
// beside the index: a directory rename carrying unfetched entries that the index may not record yet
const MOVE_FILE: &str = "index.move";

// an error of kind NotFound says the content is gone for good, any other that it may still come
pub type ContentSource =
    Arc<dyn Fn(Version, File) -> io::Result<Box<dyn FnOnce() + Send>> + Send + Sync>;

// (version, offset, length) to exactly those bytes, verified by the source; None when ranges of this file cannot be
// served. errors as for ContentSource
pub type RangeSource = Arc<dyn Fn(Version, u64, u32) -> io::Result<Option<Vec<u8>>> + Send + Sync>;

// a longer ranged read is answered by filling the file, so no reply holds more than this in memory
pub(crate) const RANGE_MAX: u64 = 8 << 20;
// once the ranged reads of a cold file add up to this fraction of it, the whole file is fetched behind them
const RANGE_FILL_SHARE: u64 = 4;
const FILL_QUEUE: usize = 64;

// what ranged reads of one cold entry have asked for
struct Ranged {
    seq: Seq,
    bytes: u64,
    queued: bool,
}

struct Prepared {
    file: commit::Staged,
    landed: Box<dyn FnOnce() + Send>,
}

#[derive(Clone, Copy)]
enum Unfilled {
    Lost,
    Wire(WireErr),
}

impl From<WireErr> for Unfilled {
    fn from(e: WireErr) -> Self {
        Self::Wire(e)
    }
}

impl From<Unfilled> for WireErr {
    fn from(e: Unfilled) -> Self {
        match e {
            Unfilled::Lost => Self::Io,
            Unfilled::Wire(e) => e,
        }
    }
}

type Fill = OnceLock<Result<Mutex<Option<Prepared>>, Unfilled>>;

pub(crate) struct Content {
    source: ContentSource,
    fills: Mutex<FxHashMap<RelPath, Weak<Fill>>>,
    mutations: Mutex<()>,
    rules_ready: Mutex<bool>,
    index: PathBuf,
    pub(crate) save: Mutex<()>,
    pub(crate) promoted: AtomicBool,
    // directories with a fill renamed in since the last index save, which syncs them before it writes
    unsynced: Mutex<FxHashSet<RelPath>>,
    // a move record whose rename reached the disk and not the tree: only a restart's replay may consume it
    stranded: AtomicBool,
    ranges: OnceLock<RangeSource>,
    ranged: Mutex<FxHashMap<RelPath, Ranged>>,
    // cold files to fetch whole behind their ranged reads; taken when the engine stops
    filler: Mutex<Option<Sender<RelPath>>>,
    stopping: AtomicBool,
}

impl Content {
    pub(crate) fn new(source: ContentSource, index: PathBuf) -> Self {
        Self {
            source,
            fills: Mutex::default(),
            mutations: Mutex::default(),
            rules_ready: Mutex::new(false),
            index,
            save: Mutex::default(),
            promoted: AtomicBool::new(false),
            unsynced: Mutex::default(),
            stranded: AtomicBool::new(false),
            ranges: OnceLock::new(),
            ranged: Mutex::default(),
            filler: Mutex::default(),
            stopping: AtomicBool::new(false),
        }
    }

    // the queue `fill_behind` works through
    pub(crate) fn fill_queue(&self) -> Receiver<RelPath> {
        let (tx, rx) = bounded(FILL_QUEUE);
        *lock(&self.filler) = Some(tx);
        rx
    }

    // holds the core only while it fills, so an engine dropped without a stop still ends this
    pub(crate) fn fill_behind(core: &Weak<Core>, queue: &Receiver<RelPath>) {
        for path in queue.iter() {
            let Some(core) = core.upgrade() else { break };
            let Some(content) = &core.content else { break };
            if content.stopping.load(Ordering::Acquire) {
                break;
            }
            // a failure is left for the reader's own ensure, and later ranged reads may queue it again
            let _ = Self::ensure(&core, &path);
            lock(&content.ranged).remove(&path);
        }
    }

    pub(crate) fn stop_filling(&self) {
        self.stopping.store(true, Ordering::Release);
        lock(&self.filler).take();
    }

    pub(crate) fn serve_ranges(&self, ranges: RangeSource) {
        let _ = self.ranges.set(ranges);
    }

    pub(crate) fn range_source(&self) -> Option<&RangeSource> {
        self.ranges.get()
    }

    pub(crate) fn note_range(&self, path: &RelPath, seq: Seq, bytes: u64, size: u64) {
        let mut ranged = lock(&self.ranged);
        let r = ranged.entry(path.clone()).or_insert(Ranged {
            seq,
            bytes: 0,
            queued: false,
        });
        if r.seq != seq {
            (r.seq, r.bytes, r.queued) = (seq, 0, false);
        }
        r.bytes = r.bytes.saturating_add(bytes);
        if !r.queued && r.bytes >= size.div_ceil(RANGE_FILL_SHARE) {
            r.queued = lock(&self.filler)
                .as_ref()
                .is_some_and(|q| q.try_send(path.clone()).is_ok());
        }
    }

    // taken under the tree lock with the snapshot, so every fill the snapshot records is in the set
    pub(crate) fn take_unsynced(&self) -> Vec<RelPath> {
        lock(&self.unsynced).drain().collect()
    }

    // renames of fills must be durable before an index recording them is written; on failure the dirs stay owed
    pub(crate) fn sync_dirs(&self, core: &Core, dirs: Vec<RelPath>) -> io::Result<()> {
        let mut left = dirs.into_iter();
        while let Some(dir) = left.next() {
            let flags = crate::sys::fs::OFlags::RDONLY | crate::sys::fs::OFlags::DIRECTORY;
            let r = sys::open_beneath(core.root.as_fd(), &dir, flags)
                .and_then(|fd| fs::fsync(&fd).map_err(io::Error::from));
            match r {
                Ok(()) => {}
                // gone with what it held: nothing of it is left to make durable
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    let mut owed = lock(&self.unsynced);
                    owed.insert(dir);
                    owed.extend(left);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn hold_mutation(core: &Core) -> Option<MutexGuard<'_, ()>> {
        core.content
            .as_ref()
            .map(|content| lock(&content.mutations))
    }

    pub(crate) fn ensure(core: &Core, path: &RelPath) -> Result<(), WireErr> {
        Ok(Self::ensure_inner(core, path, false)?)
    }

    pub(crate) fn ensure_for_write(core: &Core, path: &RelPath) -> Result<(), WireErr> {
        Ok(Self::ensure_inner(core, path, true)?)
    }

    // for a write that replaces the whole file: one whose content is gone is answered as the index knows it
    pub(crate) fn ensure_or_lost(
        core: &Core,
        path: &RelPath,
    ) -> Result<Option<commit::Cur>, WireErr> {
        match Self::ensure_inner(core, path, true) {
            Ok(()) => Ok(None),
            Err(Unfilled::Wire(e)) => Err(e),
            Err(Unfilled::Lost) => {
                let tree = core.tree();
                let entry = tree.get(path).filter(|e| e.is_unmaterialised());
                Ok(entry.map(|e| commit::Cur::lost(e, tree.index_id())))
            }
        }
    }

    // saves an index without the lost entry a write just replaced, or a restart would bring it back. one that cannot
    // be saved now goes with the next save
    pub(crate) fn replaced_lost(core: &Core) {
        if let Some(content) = &core.content {
            content.promoted.store(true, Ordering::Release);
            let _ = Self::checkpoint(core);
        }
    }

    // a failure is left for the reader's own ensure
    pub(crate) fn ensure_many(core: &Core, paths: &[&RelPath], wanted: &(dyn Fn() -> bool + Sync)) {
        if core.content.is_none() {
            return;
        }
        let cold: Vec<&RelPath> = {
            let tree = core.tree();
            paths
                .iter()
                .copied()
                .filter(|p| tree.get(p).is_some_and(Entry::is_unmaterialised))
                .collect()
        };
        if cold.len() < 2 {
            return;
        }
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..FILL_PAR.min(cold.len()) {
                s.spawn(|| {
                    while wanted()
                        && let Some(p) = cold.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let _ = Self::ensure(core, p);
                    }
                });
            }
        });
    }

    // fills `paths` side by side for a mutation that already holds the lock, stopping at the first failure
    pub(crate) fn ensure_all_for_write(core: &Core, paths: &[RelPath]) -> Result<(), WireErr> {
        if core.content.is_none() || paths.is_empty() {
            return Ok(());
        }
        let next = AtomicUsize::new(0);
        let failed: Mutex<Option<WireErr>> = Mutex::default();
        std::thread::scope(|s| {
            for _ in 0..FILL_PAR.min(paths.len()) {
                s.spawn(|| {
                    while lock(&failed).is_none()
                        && let Some(p) = paths.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        if let Err(e) = Self::ensure_for_write(core, p) {
                            lock(&failed).get_or_insert(e);
                        }
                    }
                });
            }
        });
        failed
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map_or(Ok(()), Err)
    }

    // the unmaterialised files at or below `dir`
    pub(crate) fn cold_below(core: &Core, dir: &RelPath) -> Vec<RelPath> {
        let mut out = Vec::new();
        if core.content.is_none() {
            return out;
        }
        let tree = core.tree();
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            tree.for_children(&d, &mut |name, e| {
                let Ok(p) = d.join(name) else { return };
                if e.is_unmaterialised() {
                    out.push(p);
                } else if e.meta.kind == Kind::Dir {
                    stack.push(p);
                }
            });
        }
        out
    }

    // recorded before the rename so a restart before the index saves it still moves unfetched entries; refused while a stranded record exists
    pub(crate) fn begin_move<'a>(
        core: &'a Core,
        from: &RelPath,
        to: &RelPath,
    ) -> Result<Option<MoveRecord<'a>>, WireErr> {
        let Some(content) = &core.content else {
            return Ok(None);
        };
        if Self::cold_below(core, from).is_empty() {
            return Ok(None);
        }
        if content.stranded.load(Ordering::Acquire) {
            return Err(WireErr::Busy);
        }
        content.promoted.store(true, Ordering::Release);
        Self::checkpoint(core)?;
        let mut body = Vec::with_capacity(from.as_str().len() + to.as_str().len() + 1);
        body.extend_from_slice(from.as_str().as_bytes());
        body.push(0);
        body.extend_from_slice(to.as_str().as_bytes());
        write_durable(&move_path(&content.index), &body).map_err(|e| wire(&e))?;
        Ok(Some(MoveRecord {
            core,
            state: Moving::Recorded,
        }))
    }

    fn ensure_inner(core: &Core, path: &RelPath, writing: bool) -> Result<(), Unfilled> {
        let Some(content) = &core.content else {
            return Ok(());
        };
        let Some(entry) = core
            .tree()
            .get(path)
            .filter(|e| e.is_unmaterialised())
            .cloned()
        else {
            return Ok(());
        };
        let _hold = commit::Hold::new(core, [Some(path), None]);
        let fill = {
            let mut fills = lock(&content.fills);
            let slot = fills.entry(path.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let fill = Arc::new(Fill::new());
                *slot = Arc::downgrade(&fill);
                fill
            })
        };
        let result = match fill.get_or_init(|| {
            if core.tree().get(path).is_some_and(Entry::is_unmaterialised) {
                content.prepare(core, &entry)
            } else {
                Ok(Mutex::new(None))
            }
        }) {
            Ok(prepared) => {
                let _mutation = (!writing).then(|| lock(&content.mutations));
                let mut prepared = lock(prepared);
                match prepared.take() {
                    Some(prepared) => Ok(content.install(core, path, &entry, prepared)?),
                    None if core.tree().get(path).is_some_and(Entry::is_unmaterialised) => {
                        Err(WireErr::Io.into())
                    }
                    None => Ok(()),
                }
            }
            Err(err) => Err(*err),
        };
        let mut fills = lock(&content.fills);
        if Arc::strong_count(&fill) == 1 {
            fills.remove(path);
        }
        result
    }

    fn prepare(&self, core: &Core, entry: &Entry) -> Result<Mutex<Option<Prepared>>, Unfilled> {
        let version = Version {
            hash: entry.meta.hash.ok_or(WireErr::Invalid)?,
            size: entry.meta.size,
        };
        let staging =
            crate::sys::fs::fcntl_dupfd_cloexec(&core.root, 0).map_err(super::wire_errno)?;
        let file = commit::Staged::create(core, staging, 0o600).map_err(|e| wire(&e))?;
        let output = File::from(
            crate::sys::fs::fcntl_dupfd_cloexec(&file.fd, 0).map_err(super::wire_errno)?,
        );
        let landed = (self.source)(version, output).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => Unfilled::Lost,
            io::ErrorKind::StorageFull => WireErr::TooLarge.into(),
            _ => wire(&e).into(),
        })?;
        let stat = sys::stat_key(file.fd.as_fd()).map_err(|e| wire(&e))?;
        if stat.size != version.size
            || super::hash_fd(file.fd.as_fd(), stat.size).map_err(|e| wire(&e))? != version.hash
        {
            return Err(WireErr::Io.into());
        }
        fs::fchmod(&file.fd, Mode::from_bits_truncate(entry.meta.perm as _))
            .map_err(super::wire_errno)?;
        commit::stamp(file.fd.as_fd(), entry.meta.mtime_ns)?;
        fs::fsync(&file.fd).map_err(super::wire_errno)?;
        Ok(Mutex::new(Some(Prepared { file, landed })))
    }

    fn install(
        &self,
        core: &Core,
        path: &RelPath,
        entry: &Entry,
        prepared: Prepared,
    ) -> Result<(), WireErr> {
        if !core.root_intact() {
            return Err(WireErr::Gone);
        }
        let (dir, name) = commit::open_parent(core, path)?;
        let mut tree = core.tree();
        if !tree
            .get(path)
            .is_some_and(|e| e.is_unmaterialised() && e.seq == entry.seq)
        {
            return Err(WireErr::Gone);
        }
        let Prepared { mut file, landed } = prepared;
        let parent = sys::stat_key(dir.as_fd()).map_err(|e| wire(&e))?;
        let original = Mode::from_bits_truncate(parent.mode as _);
        let writable = original | Mode::RWXU;
        let rename = || {
            fs::renameat_with(
                &file.dir,
                file.name.as_str(),
                &dir,
                name,
                RenameFlags::NOREPLACE,
            )
        };
        let result = match rename() {
            Err(crate::sys::fs::Errno::ACCESS) if original != writable => {
                fs::fchmod(&dir, writable).map_err(super::wire_errno)?;
                let result = rename();
                if let Err(err) = fs::fchmod(&dir, original) {
                    core.root_lost();
                    return Err(super::wire_errno(err));
                }
                result
            }
            result => result,
        };
        result.map_err(super::wire_errno)?;
        file.consumed();
        let stat = sys::stat_key(file.fd.as_fd()).map_err(|e| wire(&e))?;
        tree.materialised(path, stat);
        self.promoted.store(true, Ordering::Release);
        core.dirty.store(true, Ordering::Release);
        landed();
        let parent_path = path
            .split_last()
            .and_then(|(d, _)| RelPath::new(d).ok())
            .unwrap_or_else(RelPath::root);
        lock(&self.unsynced).insert(parent_path);
        commit::stamp(dir.as_fd(), parent.mtime_ns)
    }

    pub(crate) fn checkpoint(core: &Core) -> Result<(), WireErr> {
        let Some(content) = &core.content else {
            return Ok(());
        };
        let _save = lock(&content.save);
        let (snapshot, dirs) = {
            let tree = core.tree();
            // after unlink or rename, recovery must interpret absence as a deletion
            if !content.promoted.swap(false, Ordering::AcqRel) {
                return Ok(());
            }
            (persist::snap_index(&tree, None), content.take_unsynced())
        };
        content
            .sync_dirs(core, dirs)
            .and_then(|()| persist::write_index(&content.index, &snapshot.into_disk()))
            .map_err(|e| {
                content.promoted.store(true, Ordering::Release);
                wire(&e)
            })
    }

    // without a lost ignore file nobody can tell what it kept out of the project, so until it is saved again or removed
    // every other change is refused
    pub(crate) fn ready_rules(core: &Core, op: &Op) -> Result<(), WireErr> {
        let Some(content) = &core.content else {
            return Ok(());
        };
        let mut ready = lock(&content.rules_ready);
        if *ready {
            return Ok(());
        }
        let mut paths = Vec::new();
        let mut repos = Vec::new();
        core.tree().walk_matching_paths(
            |name, entry| {
                name.as_str() == ".git"
                    || (entry.is_unmaterialised()
                        && name.as_str().eq_ignore_ascii_case(".gitignore"))
            },
            |path, entry| {
                if let Some((dir, ".git")) = path.split_last()
                    && let Ok(dir) = RelPath::new(dir)
                {
                    repos.push(dir);
                }
                let limit = if path.split_last().is_some_and(|(_, name)| name == ".git") {
                    repo::DOTGIT_MAX as u64
                } else {
                    super::RULE_MAX
                };
                if entry.is_unmaterialised() && entry.meta.size <= limit {
                    paths.push(path.clone());
                }
            },
        );
        let mut lost = Vec::new();
        for path in paths {
            if !Self::ensure_rules(core, &path)? {
                lost.push(path);
            }
        }
        for repo in repos {
            let inspect = || repo::inspect_contained(core.root.as_fd(), &core.root_path, &repo);
            let info = inspect();
            if let Some(dir) = info.gitdir.and_then(|p| {
                p.strip_prefix(&core.root_path)
                    .ok()?
                    .to_str()
                    .and_then(|s| RelPath::new(s).ok())
            }) {
                Self::ensure_child(core, &dir, "commondir", repo::DOTGIT_MAX)?;
            }
            let info = inspect();
            if let Some(index) = info.index_rel {
                Self::ensure_metadata(core, &index, repo::INDEX_MAX)?;
            }
            if let Some(dir) = info.common_rel {
                lost.extend(Self::ensure_child(
                    core,
                    &dir,
                    "info/exclude",
                    repo::EXTRA_PART_MAX,
                )?);
            }
        }
        // git's own files only say where things are, and git makes them anew
        lost.retain(|p| p.split_last().is_none_or(|(_, name)| name != ".git"));
        if !lost.is_empty() {
            let mends = match op {
                Op::Commit { path, .. } | Op::Remove { path, .. } => lost.contains(path),
                Op::Rename { to, .. } => lost.contains(to),
                _ => false,
            };
            return if mends { Ok(()) } else { Err(WireErr::Io) };
        }
        let mut rules = core.rules_w();
        rules_from_tree(core.root.as_fd(), &core.root_path, &core.tree(), &mut rules);
        *ready = true;
        Ok(())
    }

    // false when its content is gone
    fn ensure_rules(core: &Core, path: &RelPath) -> Result<bool, WireErr> {
        match Self::ensure_inner(core, path, false) {
            Ok(()) => Ok(true),
            Err(Unfilled::Lost) => Ok(false),
            Err(Unfilled::Wire(e)) => Err(e),
        }
    }

    // the path when its content is gone
    fn ensure_child(
        core: &Core,
        dir: &RelPath,
        suffix: &str,
        max: usize,
    ) -> Result<Option<RelPath>, WireErr> {
        let Ok(path) = RelPath::new(&format!("{}/{suffix}", dir.as_str())) else {
            return Ok(None);
        };
        let there = Self::ensure_metadata(core, &path, max)?;
        Ok((!there).then_some(path))
    }

    fn ensure_metadata(core: &Core, path: &RelPath, max: usize) -> Result<bool, WireErr> {
        let wanted = core
            .tree()
            .get(path)
            .is_some_and(|e| e.meta.size <= max as u64);
        if wanted {
            Self::ensure_rules(core, path)
        } else {
            Ok(true)
        }
    }
}

pub(crate) fn seed(rules: &Rules, entries: Vec<(RelPath, Meta)>) -> io::Result<Tree> {
    let mut tree = Tree::restored(scan::new_index_id()?, 0, entries.len());
    for (path, mut meta) in entries {
        let domain = match rules.classify(&path, meta.kind == Kind::Dir) {
            Class::GitRo => Domain::GitRo,
            _ => Domain::Synced,
        };
        meta.git_ro = domain == Domain::GitRo && !rules.git_claim();
        if (meta.kind == Kind::File) != meta.hash.is_some()
            || (meta.kind == Kind::Symlink) != meta.link.is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "inconsistent manifest metadata",
            ));
        }
        let stat = StatKey {
            size: meta.size,
            mtime_ns: meta.mtime_ns,
            ..StatKey::default()
        };
        tree.seed(
            &path,
            Entry {
                meta,
                stat,
                domain,
                seq: 0,
            },
        )
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid manifest path: {}", path.as_str()),
            )
        })?;
    }
    Ok(tree)
}

enum Moving {
    // recorded, the directory not renamed yet
    Recorded,
    // renamed on disk, the tree not updated yet
    Renamed,
    // the tree holds the move
    Indexed,
}

// a directory rename's record beside the index, kept until an index that holds the move is saved
pub(crate) struct MoveRecord<'a> {
    core: &'a Core,
    state: Moving,
}

impl MoveRecord<'_> {
    pub(crate) fn renamed(&mut self) {
        self.state = Moving::Renamed;
    }

    pub(crate) fn indexed(&mut self) {
        self.state = Moving::Indexed;
    }
}

impl Drop for MoveRecord<'_> {
    fn drop(&mut self) {
        let Some(content) = &self.core.content else {
            return;
        };
        match self.state {
            // the rename never happened
            Moving::Recorded => {}
            // only the record knows where the unfetched entries went
            Moving::Renamed => {
                content.stranded.store(true, Ordering::Release);
                return;
            }
            Moving::Indexed => {
                content.promoted.store(true, Ordering::Release);
                // the record stays on failure: a restart replays it, and it is moot once an index holds the move
                if Content::checkpoint(self.core).is_err() {
                    return;
                }
            }
        }
        let _ = drop_move(&content.index);
    }
}

fn move_path(index: &Path) -> PathBuf {
    index.with_file_name(MOVE_FILE)
}

fn write_durable(path: &Path, body: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("no parent directory"))?;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    crate::sys::sync_dir(dir)
}

pub(crate) fn drop_move(index: &Path) -> io::Result<()> {
    match std::fs::remove_file(move_path(index)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// what is at `p` without following links, None when nothing is
fn on_disk(root: BorrowedFd<'_>, p: &RelPath) -> io::Result<Option<StatKey>> {
    let (dir, name) = p
        .split_last()
        .ok_or_else(|| io::Error::other("the root has no parent"))?;
    let dir = RelPath::new(dir).map_err(io::Error::other)?;
    let fd = match sys::open_beneath(root, &dir, OFlags::RDONLY | OFlags::DIRECTORY) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match sys::stat_key_at(fd.as_fd(), name) {
        Ok(st) => Ok(Some(st)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn is_dir(st: &StatKey) -> bool {
    sys::kind_of_mode(st.mode) == Some(Kind::Dir)
}

// the pending move record, None when there is none; an unreadable one is dropped
fn read_move(index: &Path) -> io::Result<Option<(RelPath, RelPath)>> {
    let raw = match std::fs::read(move_path(index)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut parts = raw.split(|b| *b == 0).map(|p| {
        std::str::from_utf8(p)
            .ok()
            .and_then(|p| RelPath::new(p).ok())
    });
    let (Some(Some(from)), Some(Some(to)), None) = (parts.next(), parts.next(), parts.next())
    else {
        drop_move(index)?;
        return Ok(None);
    };
    Ok(Some((from, to)))
}

// the recorded rename reached the disk: `from` is gone and `to` is a directory
fn move_landed(root: BorrowedFd<'_>, from: &RelPath, to: &RelPath) -> bool {
    matches!(on_disk(root, from), Ok(None))
        && matches!(on_disk(root, to), Ok(Some(st)) if is_dir(&st))
}

// a rebuild knows a pending renamed entry only at its old path, so it moves it to the new one; the record stays until the index is saved
pub(crate) fn replay_move_entries(
    index: &Path,
    root: BorrowedFd<'_>,
    entries: &mut Vec<(RelPath, Meta)>,
) -> io::Result<()> {
    let Some((from, to)) = read_move(index)? else {
        return Ok(());
    };
    let below = |p: &RelPath, dir: &RelPath| p.starts_with(dir);
    if !move_landed(root, &from, &to)
        || !entries
            .iter()
            .any(|(p, m)| p == &from && m.kind == Kind::Dir)
    {
        return Ok(());
    }
    entries.retain(|(p, _)| !below(p, &to) || below(p, &from));
    for (p, _) in entries.iter_mut() {
        if below(p, &from) {
            *p = RelPath::new(&format!(
                "{}{}",
                to.as_str(),
                &p.as_str()[from.as_str().len()..]
            ))
            .map_err(io::Error::other)?;
        }
    }
    Ok(())
}

// a rename that reached disk but not the saved index moves the index's entries so unfetched ones follow
pub(crate) fn replay_move(
    index: &Path,
    root: BorrowedFd<'_>,
    tree: &mut Tree,
    rules: &Rules,
) -> io::Result<bool> {
    let Some((from, to)) = read_move(index)? else {
        return Ok(false);
    };
    let entry = tree
        .get(&from)
        .filter(|e| e.meta.kind == Kind::Dir)
        .cloned();
    let landed = move_landed(root, &from, &to);
    let domain_of = |p: &RelPath| match rules.classify(p, true) {
        Class::Synced => Some(Domain::Synced),
        Class::GitRo => Some(Domain::GitRo),
        Class::Ignored | Class::Internal => None,
    };
    let (Some(entry), Some(domain), true) = (entry, domain_of(&to), landed) else {
        drop_move(index)?;
        return Ok(false);
    };
    // parents of `to` made after the saved index are indexed from disk, so the move has somewhere to land
    let mut missing = Vec::new();
    let mut up = to.parent();
    while let Some(dir) = up.filter(|d| !d.is_root() && tree.get(d).is_none()) {
        up = dir.parent();
        missing.push(dir);
    }
    for dir in missing.into_iter().rev() {
        let st = match on_disk(root, &dir)? {
            Some(st) if is_dir(&st) => st,
            _ => {
                drop_move(index)?;
                return Ok(false);
            }
        };
        let Some(d) = domain_of(&dir) else {
            drop_move(index)?;
            return Ok(false);
        };
        let meta = super::dir_meta(&st, d == Domain::GitRo && !rules.git_claim());
        tree.observe(
            &dir,
            Observed::Present {
                meta,
                stat: st,
                domain: d,
            },
        );
    }
    let mut meta = entry.meta;
    meta.git_ro = domain == Domain::GitRo && !rules.git_claim();
    tree.observe(
        &to,
        Observed::Present {
            meta,
            stat: entry.stat,
            domain,
        },
    );
    if tree.get(&to).is_none() {
        drop_move(index)?;
        return Ok(false);
    }
    apply::copy_subtree(tree, rules, &from, &to, &mut Vec::new());
    tree.observe(&from, Observed::Absent);
    Ok(true)
}

// whatever else sits at a recreated path is a local change and stays
pub(crate) fn restore_missing(root: BorrowedFd<'_>, entries: &[(RelPath, Meta)]) -> io::Result<()> {
    let mut made = Vec::new();
    for (path, meta) in entries {
        if meta.kind == Kind::File {
            continue;
        }
        let Some((dir, name)) = path.split_last() else {
            continue;
        };
        let Ok(dir) = RelPath::new(dir) else { continue };
        let Ok(parent) = sys::open_beneath(root, &dir, OFlags::RDONLY | OFlags::DIRECTORY) else {
            continue;
        };
        let make = || match &meta.link {
            Some(link) => fs::symlinkat(link.as_str(), &parent, name),
            None => fs::mkdirat(&parent, name, Mode::RWXU),
        };
        let r = match make() {
            Err(Errno::ACCESS) => {
                let st = sys::stat_key(parent.as_fd())?;
                let original = Mode::from_bits_truncate(st.mode as _);
                fs::fchmod(&parent, original | Mode::RWXU)?;
                let r = make();
                fs::fchmod(&parent, original)?;
                r
            }
            r => r,
        };
        match r {
            Ok(()) if meta.kind == Kind::Dir => made.push((path, meta)),
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    for (path, meta) in made.into_iter().rev() {
        let fd = sys::open_beneath(root, path, OFlags::RDONLY | OFlags::DIRECTORY)?;
        fs::fchmod(&fd, Mode::from_bits_truncate(meta.perm as _))?;
        commit::stamp(fd.as_fd(), meta.mtime_ns).map_err(|e| io::Error::other(format!("{e:?}")))?;
    }
    Ok(())
}
