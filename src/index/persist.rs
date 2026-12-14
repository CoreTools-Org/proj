use super::tree::{Domain, Entry, StatKey, Tree};
use crate::proto::{FILE_MAX, Hash32, IndexId, Kind, LinkTarget, Meta, Name, Seq, SnapEntry};
use crate::sys::ResumeToken;
use rkyv::{
    Archive,
    api::high::{HighDeserializer, HighSerializer, HighValidator},
    bytecheck::CheckBytes,
    rancor,
    ser::allocator::ArenaHandle,
    util::AlignedVec,
};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::JoinHandle,
};

const MAGIC: [u8; 6] = *b"PROJ\0\0";
pub const FORMAT: u16 = 1;
const HEADER: usize = 64;
pub const LOAD_MAX: u64 = 2 << 30;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum FileKind {
    Index = 1,
    GuestTree = 2,
    Lru = 3,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskMeta {
    pub kind: u8,
    pub perm: u16,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub hash: Option<[u8; 32]>,
    pub link: Option<String>,
    pub git_ro: bool,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskStat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub mode: u32,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskNode {
    pub parent: u32,
    pub name: String,
    pub meta: DiskMeta,
    pub stat: DiskStat,
    pub domain: u8,
    pub seq: u64,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskResume {
    pub volume: [u8; 16],
    pub event_id: u64,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskIndex {
    pub index: [u8; 16],
    pub seq: u64,
    pub resume: Option<DiskResume>,
    pub nodes: Vec<DiskNode>,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskSnap {
    pub parent: u32,
    pub name: String,
    pub meta: DiskMeta,
    pub ver: u64,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskGuest {
    pub index: [u8; 16],
    pub seq: u64,
    pub entries: Vec<DiskSnap>,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskLru {
    pub hash: [u8; 32],
    pub size: u64,
    pub used: u64,
}

#[derive(Archive, rkyv::Serialize, rkyv::Deserialize, Clone, Debug, PartialEq)]
pub struct DiskLruFile {
    pub entries: Vec<DiskLru>,
}

fn kind_byte(k: Kind) -> u8 {
    match k {
        Kind::File => 0,
        Kind::Dir => 1,
        Kind::Symlink => 2,
    }
}

pub fn meta_to_disk(m: &Meta) -> DiskMeta {
    DiskMeta {
        kind: kind_byte(m.kind),
        perm: m.perm,
        size: m.size,
        mtime_ns: m.mtime_ns,
        ctime_ns: m.ctime_ns,
        hash: m.hash,
        link: m.link.as_ref().map(|l| l.as_str().to_owned()),
        git_ro: m.git_ro,
    }
}

// local files are still re-validated: a damaged file must cause a rescan, never a bad tree
pub fn meta_from_disk(d: &DiskMeta) -> Option<Meta> {
    let (kind, link) = validated_meta_tags(d.kind, d.link.as_deref(), d.hash, d.size, d.perm)?;
    Some(Meta {
        kind,
        perm: d.perm,
        size: d.size,
        mtime_ns: d.mtime_ns,
        ctime_ns: d.ctime_ns,
        hash: d.hash,
        link,
        git_ro: d.git_ro,
    })
}

fn validated_meta_tags(
    kind: u8,
    link: Option<&str>,
    hash: Option<Hash32>,
    size: u64,
    perm: u16,
) -> Option<(Kind, Option<LinkTarget>)> {
    let kind = match kind {
        0 => Kind::File,
        1 => Kind::Dir,
        2 => Kind::Symlink,
        _ => return None,
    };
    let link = match (link, kind) {
        (Some(s), Kind::Symlink) => Some(LinkTarget::new(s).ok()?),
        (None, Kind::File | Kind::Dir) => None,
        _ => return None,
    };
    // a file without a hash is pending: its hash is learned after the entry was recorded
    if size > FILE_MAX || perm > 0o7777 || (kind != Kind::File && hash.is_some()) {
        return None;
    }
    Some((kind, link))
}

pub fn save<T>(path: &Path, kind: FileKind, v: &T) -> io::Result<()>
where
    T: for<'a> rkyv::Serialize<HighSerializer<AlignedVec, ArenaHandle<'a>, rancor::Error>>,
{
    let body = rkyv::to_bytes::<rancor::Error>(v)
        .map_err(|e| io::Error::other(format!("serialize: {e}")))?;
    let mut hdr = [0u8; HEADER];
    hdr[..6].copy_from_slice(&MAGIC);
    hdr[6] = kind as u8;
    hdr[8..10].copy_from_slice(&FORMAT.to_le_bytes());
    hdr[16..24].copy_from_slice(&(body.len() as u64).to_le_bytes());
    hdr[24..56].copy_from_slice(blake3::hash(&body).as_bytes());
    write_atomic(path, &hdr, &body)
}

// None for a missing, foreign, outdated, truncated or corrupt file; the caller rescans
pub fn load<T>(path: &Path, kind: FileKind) -> Option<T>
where
    T: Archive,
    T::Archived: for<'a> CheckBytes<HighValidator<'a, rancor::Error>>
        + rkyv::Deserialize<T, HighDeserializer<rancor::Error>>,
{
    rkyv::from_bytes::<T, rancor::Error>(&read_body(path, kind)?).ok()
}

fn read_body(path: &Path, kind: FileKind) -> Option<AlignedVec> {
    let mut f = crate::sys::open_nofollow(OpenOptions::new().read(true), path, true).ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() {
        return None;
    }
    let mut hdr = [0u8; HEADER];
    f.read_exact(&mut hdr).ok()?;
    if hdr[..6] != MAGIC || hdr[6] != kind as u8 || hdr[8..10] != FORMAT.to_le_bytes() {
        return None;
    }
    let len = u64::from_le_bytes(hdr[16..24].try_into().ok()?);
    if len > LOAD_MAX || Some(len) != md.len().checked_sub(HEADER as u64) {
        return None;
    }
    let len = usize::try_from(len).ok()?;
    let mut body: AlignedVec = AlignedVec::with_capacity(len);
    body.resize(len, 0);
    f.read_exact(&mut body).ok()?;
    if blake3::hash(&body).as_bytes()[..] != hdr[24..56] {
        return None;
    }
    Some(body)
}

fn write_atomic(path: &Path, hdr: &[u8], body: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(".tmp");
    let tmp = dir.join(tmp_name);
    let res = write_then_rename(&tmp, path, dir, hdr, body);
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn write_then_rename(
    tmp: &Path,
    path: &Path,
    dir: &Path,
    hdr: &[u8],
    body: &[u8],
) -> io::Result<()> {
    let mut f = crate::sys::open_nofollow(
        crate::sys::private_mode(OpenOptions::new().write(true).create(true).truncate(true)),
        tmp,
        false,
    )?;
    f.write_all(hdr)?;
    f.write_all(body)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)?;
    crate::sys::sync_dir(dir)
}

fn domain_byte(d: Domain) -> u8 {
    match d {
        Domain::Synced => 0,
        Domain::GitRo => 1,
    }
}

pub fn save_index(path: &Path, tree: &Tree, resume: Option<ResumeToken>) -> io::Result<()> {
    write_index(path, &snapshot_index(tree, resume))
}

pub fn snapshot_index(tree: &Tree, resume: Option<ResumeToken>) -> DiskIndex {
    snap_index(tree, resume).into_disk()
}

// everything that needs the tree, copied without building a string per entry so its lock is held briefly
pub struct IndexSnap {
    index: IndexId,
    seq: Seq,
    resume: Option<ResumeToken>,
    text: String,
    spans: Vec<(usize, usize)>,
    nodes: Vec<(u32, u32, Entry)>,
}

pub fn snap_index(tree: &Tree, resume: Option<ResumeToken>) -> IndexSnap {
    let mut nodes = Vec::with_capacity(tree.len());
    tree.walk_name_ids(&mut |parent, name, e| nodes.push((parent, name, e.clone())));
    let (mut text, mut spans) = (String::new(), Vec::new());
    tree.copy_names(&mut text, &mut spans);
    IndexSnap {
        index: tree.index_id(),
        seq: tree.seq(),
        resume,
        text,
        spans,
        nodes,
    }
}

impl IndexSnap {
    pub fn into_disk(self) -> DiskIndex {
        let IndexSnap {
            index,
            seq,
            resume,
            text,
            spans,
            nodes,
        } = self;
        let name = |id: u32| {
            spans
                .get(id as usize)
                .and_then(|&(a, n)| text.get(a..a + n))
                .unwrap_or_default()
                .to_owned()
        };
        let nodes = nodes
            .into_iter()
            .map(|(parent, id, e)| {
                let s = &e.stat;
                DiskNode {
                    parent,
                    name: name(id),
                    meta: meta_to_disk(&e.meta),
                    stat: DiskStat {
                        dev: s.dev,
                        ino: s.ino,
                        size: s.size,
                        mtime_ns: s.mtime_ns,
                        ctime_ns: s.ctime_ns,
                        mode: s.mode,
                    },
                    domain: domain_byte(e.domain),
                    seq: e.seq,
                }
            })
            .collect();
        DiskIndex {
            index: index.to_le_bytes(),
            seq,
            resume: resume.map(|r| DiskResume {
                volume: r.volume,
                event_id: r.event_id,
            }),
            nodes,
        }
    }
}

#[derive(Default)]
struct WriterState {
    next: Option<IndexSnap>,
    busy: bool,
    stop: bool,
}

struct WriterShared {
    st: Mutex<WriterState>,
    cv: Condvar,
}

fn wlock(m: &Mutex<WriterState>) -> MutexGuard<'_, WriterState> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// serialises, hashes and syncs index snapshots off the caller's thread, in the order they were taken
pub struct IndexWriter {
    path: PathBuf,
    sh: Arc<WriterShared>,
    failed: Arc<dyn Fn() + Send + Sync>,
    join: Option<JoinHandle<()>>,
}

impl IndexWriter {
    // failed runs after any write that did not reach the disk, so the caller saves again later
    pub fn start(path: PathBuf, failed: Arc<dyn Fn() + Send + Sync>) -> Self {
        let sh = Arc::new(WriterShared {
            st: Mutex::new(WriterState::default()),
            cv: Condvar::new(),
        });
        let (wsh, wpath, wfailed) = (sh.clone(), path.clone(), failed.clone());
        let join = std::thread::Builder::new()
            .name("proj-index".into())
            .spawn(move || {
                let mut st = wlock(&wsh.st);
                loop {
                    if let Some(snap) = st.next.take() {
                        st.busy = true;
                        drop(st);
                        if write_index(&wpath, &snap.into_disk()).is_err() {
                            wfailed();
                        }
                        st = wlock(&wsh.st);
                        st.busy = false;
                        wsh.cv.notify_all();
                    } else if st.stop {
                        return;
                    } else {
                        st = wsh.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                }
            })
            .ok();
        Self {
            path,
            sh,
            failed,
            join,
        }
    }

    // a snapshot still waiting is replaced: only the newest is worth writing, and it is written after any older one
    pub fn submit(&self, snap: IndexSnap) {
        if self.join.is_none() {
            if write_index(&self.path, &snap.into_disk()).is_err() {
                (self.failed)();
            }
            return;
        }
        wlock(&self.sh.st).next = Some(snap);
        self.sh.cv.notify_all();
    }

    // returns once every snapshot submitted so far is on disk or has failed
    pub fn flush(&self) {
        let mut st = wlock(&self.sh.st);
        while st.next.is_some() || st.busy {
            st = self.sh.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for IndexWriter {
    fn drop(&mut self) {
        wlock(&self.sh.st).stop = true;
        self.sh.cv.notify_all();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub fn write_index(path: &Path, d: &DiskIndex) -> io::Result<()> {
    save(path, FileKind::Index, d)
}

fn clean_path(index: &Path) -> PathBuf {
    let mut s = index.as_os_str().to_owned();
    s.push(".clean");
    PathBuf::from(s)
}

fn clean_stamp(tree: &Tree) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[..16].copy_from_slice(&tree.index_id().to_le_bytes());
    b[16..].copy_from_slice(&tree.seq().to_le_bytes());
    b
}

// written only after the final save of an orderly shutdown: the saved seq is then the last one any guest saw
pub fn mark_clean(index: &Path, tree: &Tree) -> io::Result<()> {
    write_atomic(&clean_path(index), &clean_stamp(tree), &[])
}

// consumes the marker, so a crash of this run is never mistaken for a clean exit
pub fn take_clean(index: &Path, tree: &Tree) -> bool {
    let p = clean_path(index);
    let mut got = Vec::new();
    let read = crate::sys::open_nofollow(OpenOptions::new().read(true), &p, true)
        .and_then(|f| f.take(64).read_to_end(&mut got));
    if read.is_err() {
        return false;
    }
    let gone =
        fs::remove_file(&p).is_ok() && p.parent().is_none_or(|d| crate::sys::sync_dir(d).is_ok());
    gone && got[..] == clean_stamp(tree)[..]
}

pub fn load_index(path: &Path) -> Option<(Tree, Option<ResumeToken>)> {
    let body = read_body(path, FileKind::Index)?;
    let d = rkyv::access::<ArchivedDiskIndex, rancor::Error>(&body).ok()?;
    let resume = d.resume.as_ref().map(|r| ResumeToken {
        volume: r.volume,
        event_id: r.event_id.to_native(),
    });
    // borrow the names from the archive until the tree interns them
    let nodes = d.nodes.iter().map(|n| {
        let m = &n.meta;
        let perm = m.perm.to_native();
        let size = m.size.to_native();
        let hash = m.hash.as_ref().copied();
        let (kind, link) = validated_meta_tags(
            m.kind,
            m.link.as_ref().map(|l| l.as_str()),
            hash,
            size,
            perm,
        )?;
        let s = &n.stat;
        let entry = Entry {
            meta: Meta {
                kind,
                perm,
                size,
                mtime_ns: m.mtime_ns.to_native(),
                ctime_ns: m.ctime_ns.to_native(),
                hash,
                link,
                git_ro: m.git_ro,
            },
            stat: StatKey {
                dev: s.dev.to_native(),
                ino: s.ino.to_native(),
                size: s.size.to_native(),
                mtime_ns: s.mtime_ns.to_native(),
                ctime_ns: s.ctime_ns.to_native(),
                mode: s.mode.to_native(),
            },
            domain: disk_domain(n.domain)?,
            seq: n.seq.to_native(),
        };
        Some((n.parent.to_native(), n.name.as_str(), entry))
    });
    Some((restore_index(d.index, d.seq.to_native(), nodes)?, resume))
}

fn disk_domain(domain: u8) -> Option<Domain> {
    match domain {
        0 => Some(Domain::Synced),
        1 => Some(Domain::GitRo),
        _ => None,
    }
}

pub fn index_from_disk(d: DiskIndex) -> Option<(Tree, Option<ResumeToken>)> {
    let nodes = d.nodes.iter().map(|n| {
        let s = &n.stat;
        let stat = StatKey {
            dev: s.dev,
            ino: s.ino,
            size: s.size,
            mtime_ns: s.mtime_ns,
            ctime_ns: s.ctime_ns,
            mode: s.mode,
        };
        let entry = Entry {
            meta: meta_from_disk(&n.meta)?,
            stat,
            domain: disk_domain(n.domain)?,
            seq: n.seq,
        };
        Some((n.parent, n.name.as_str(), entry))
    });
    let resume = d.resume.map(|r| ResumeToken {
        volume: r.volume,
        event_id: r.event_id,
    });
    Some((restore_index(d.index, d.seq, nodes)?, resume))
}

fn restore_index<'a>(
    index: [u8; 16],
    seq: Seq,
    nodes: impl ExactSizeIterator<Item = Option<(u32, &'a str, Entry)>>,
) -> Option<Tree> {
    let mut t = Tree::restored(IndexId::from_le_bytes(index), seq, nodes.len());
    // the archive ids match the append-only tree slots during restore
    for node in nodes {
        let (parent, name, entry) = node?;
        if entry.seq > seq {
            return None;
        }
        t.restore_child(parent, name, entry)?;
    }
    Some(t)
}

pub fn save_guest_tree(
    path: &Path,
    index: IndexId,
    seq: Seq,
    entries: &[SnapEntry],
) -> io::Result<()> {
    let d = DiskGuest {
        index: index.to_le_bytes(),
        seq,
        entries: entries
            .iter()
            .map(|e| DiskSnap {
                parent: e.parent,
                name: e.name.as_str().to_owned(),
                meta: meta_to_disk(&e.meta),
                ver: e.ver,
            })
            .collect(),
    };
    save(path, FileKind::GuestTree, &d)
}

// entries keep the snapshot convention: entry k has id k + 1, id 0 is the root, parent < id
pub fn load_guest_tree(path: &Path) -> Option<(IndexId, Seq, Vec<SnapEntry>)> {
    let d = load::<DiskGuest>(path, FileKind::GuestTree)?;
    let mut dirs: Vec<bool> = Vec::with_capacity(d.entries.len() + 1);
    dirs.push(true);
    let mut out = Vec::with_capacity(d.entries.len());
    for (k, e) in d.entries.iter().enumerate() {
        if (e.parent as usize) > k || !dirs.get(e.parent as usize).copied().unwrap_or(false) {
            return None;
        }
        let meta = meta_from_disk(&e.meta)?;
        dirs.push(meta.kind == Kind::Dir);
        out.push(SnapEntry {
            parent: e.parent,
            name: Name::new(&e.name).ok()?,
            meta,
            ver: e.ver,
        });
    }
    Some((IndexId::from_le_bytes(d.index), d.seq, out))
}

pub fn save_lru(path: &Path, entries: &[(Hash32, u64, u64)]) -> io::Result<()> {
    let d = DiskLruFile {
        entries: entries
            .iter()
            .map(|&(hash, size, used)| DiskLru { hash, size, used })
            .collect(),
    };
    save(path, FileKind::Lru, &d)
}

pub fn load_lru(path: &Path) -> Option<Vec<(Hash32, u64, u64)>> {
    let d = load::<DiskLruFile>(path, FileKind::Lru)?;
    d.entries
        .iter()
        .map(|e| (e.size <= FILE_MAX).then_some((e.hash, e.size, e.used)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tree::Observed;
    use crate::proto::RelPath;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    fn tmp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "proj-persist-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample() -> Tree {
        let mut t = Tree::new(0x1234_5678_9abc_def0_1122_3344_5566_7788);
        let dir = Meta {
            kind: Kind::Dir,
            perm: 0o755,
            size: 0,
            mtime_ns: 1,
            ctime_ns: 2,
            hash: None,
            link: None,
            git_ro: false,
        };
        let file = Meta {
            kind: Kind::File,
            perm: 0o644,
            size: 5,
            mtime_ns: 3,
            ctime_ns: 4,
            hash: Some([9; 32]),
            link: None,
            git_ro: false,
        };
        let link = Meta {
            kind: Kind::Symlink,
            perm: 0o777,
            size: 5,
            mtime_ns: 5,
            ctime_ns: 6,
            hash: None,
            link: Some(LinkTarget::new("a.txt").unwrap()),
            git_ro: false,
        };
        let stat = StatKey {
            dev: 1,
            ino: 2,
            size: 5,
            mtime_ns: 3,
            ctime_ns: 4,
            mode: 0o100_644,
        };
        for (p, m, d) in [
            ("src", &dir, Domain::Synced),
            ("src/a.txt", &file, Domain::Synced),
            ("src/l", &link, Domain::Synced),
            (".git", &dir, Domain::GitRo),
            (".git/HEAD", &file, Domain::GitRo),
        ] {
            let mut m = m.clone();
            m.git_ro = d == Domain::GitRo;
            t.observe(
                &RelPath::new(p).unwrap(),
                Observed::Present {
                    meta: m,
                    stat,
                    domain: d,
                },
            );
        }
        t
    }

    fn snap(t: &Tree) -> Vec<SnapEntry> {
        let mut v = Vec::new();
        t.snapshot(&mut |e| v.push(e));
        v
    }

    // sibling order is not part of the format, so trees compare by full path
    fn by_path(t: &Tree) -> BTreeMap<String, Meta> {
        let mut full = vec![String::new()];
        let mut out = BTreeMap::new();
        for e in snap(t) {
            let parent = &full[e.parent as usize];
            let p = if parent.is_empty() {
                e.name.as_str().to_owned()
            } else {
                format!("{parent}/{}", e.name.as_str())
            };
            full.push(p.clone());
            out.insert(p, e.meta);
        }
        out
    }

    #[test]
    fn index_round_trip() {
        let d = tmp_dir();
        let p = d.join("index.rkyv");
        let t = sample();
        let tok = ResumeToken {
            volume: [7; 16],
            event_id: 42,
        };
        save_index(&p, &t, Some(tok)).unwrap();
        let (u, r) = load_index(&p).unwrap();
        assert_eq!(r, Some(tok));
        assert_eq!(u.index_id(), t.index_id());
        assert_eq!(u.seq(), t.seq());
        assert_eq!(by_path(&u), by_path(&t));
        assert_eq!(u.len(), t.len());
        let rp = RelPath::new("src/a.txt").unwrap();
        assert_eq!(
            u.get(&rp).map(|e| (e.stat, e.seq)),
            t.get(&rp).map(|e| (e.stat, e.seq))
        );
        assert_eq!(u.changes_since(u.seq()).map(|c| c.len()), Some(0));
        assert!(u.changes_since(0).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn archived_and_owned_indexes_restore_the_same_tree() {
        let dir = tmp_dir();
        let path = dir.join("index.rkyv");
        let t = sample();
        let tok = ResumeToken {
            volume: [12; 16],
            event_id: u64::MAX - 1,
        };
        save_index(&path, &t, Some(tok)).unwrap();
        let (owned_tree, owned_resume) =
            index_from_disk(load::<DiskIndex>(&path, FileKind::Index).unwrap()).unwrap();
        let (archived_tree, archived_resume) = load_index(&path).unwrap();
        assert_eq!(
            snapshot_index(&archived_tree, archived_resume),
            snapshot_index(&owned_tree, owned_resume)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_snapshot_written_later_is_the_file_save_index_writes_and_ignores_later_edits() {
        let d = tmp_dir();
        let (direct, split) = (d.join("direct.rkyv"), d.join("split.rkyv"));
        let mut t = sample();
        let tok = ResumeToken {
            volume: [3; 16],
            event_id: 9,
        };
        save_index(&direct, &t, Some(tok)).unwrap();
        let snap_before = snapshot_index(&t, Some(tok));
        let before = by_path(&t);
        let seq = t.seq();

        t = with_pending(t);
        assert_ne!(t.seq(), seq);
        write_index(&split, &snap_before).unwrap();

        assert_eq!(fs::read(&direct).unwrap(), fs::read(&split).unwrap());
        let (u, r) = load_index(&split).unwrap();
        assert_eq!(r, Some(tok));
        assert_eq!(u.seq(), seq);
        assert_eq!(by_path(&u), before);
        let _ = fs::remove_dir_all(&d);
    }

    // the strings are built from the copied name table after the tree is let go, entry for entry as a walk names them
    #[test]
    fn a_snapshot_of_name_ids_builds_the_index_a_walk_of_the_tree_does() {
        let mut t = sample();
        // a reused name, and a slot freed by a removal, in the name table
        let file = t.get(&RelPath::new("src/a.txt").unwrap()).unwrap().clone();
        for p in ["a.txt", "gone.txt"] {
            t.observe(
                &RelPath::new(p).unwrap(),
                Observed::Present {
                    meta: file.meta.clone(),
                    stat: file.stat,
                    domain: Domain::Synced,
                },
            );
        }
        t.observe(&RelPath::new("gone.txt").unwrap(), Observed::Absent);
        let tok = ResumeToken {
            volume: [5; 16],
            event_id: 77,
        };
        let snap = snap_index(&t, Some(tok));
        let mut walked = Vec::new();
        t.walk(&mut |parent, name, e| walked.push((parent, name.as_str().to_owned(), e.clone())));
        t = with_pending(t);
        let disk = snap.into_disk();
        assert_eq!(
            disk.resume,
            Some(DiskResume {
                volume: [5; 16],
                event_id: 77
            })
        );
        assert_eq!(disk.nodes.len(), walked.len());
        for (n, (parent, name, e)) in disk.nodes.iter().zip(&walked) {
            assert_eq!(
                (n.parent, &n.name, &n.meta),
                (*parent, name, &meta_to_disk(&e.meta))
            );
            assert_eq!((n.seq, n.domain), (e.seq, domain_byte(e.domain)));
        }
        assert_ne!(disk.seq, t.seq());
    }

    #[test]
    fn the_index_writer_writes_the_newest_snapshot_last_and_reports_failures() {
        let d = tmp_dir();
        let p = d.join("index.rkyv");
        let fails = Arc::new(AtomicU32::new(0));
        let f = fails.clone();
        let w = IndexWriter::start(
            p.clone(),
            Arc::new(move || {
                f.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let mut t = sample();
        let mut seqs = Vec::new();
        for i in 0..20u64 {
            seqs.push(t.seq());
            w.submit(snap_index(
                &t,
                Some(ResumeToken {
                    volume: [1; 16],
                    event_id: i,
                }),
            ));
            if i == 10 {
                t = with_pending(t);
            }
        }
        w.flush();
        let (u, r) = load_index(&p).unwrap();
        assert_eq!(r.map(|r| r.event_id), Some(19));
        assert_eq!(u.seq(), *seqs.last().unwrap());
        assert_eq!(by_path(&u), by_path(&t));
        assert_eq!(fails.load(Ordering::SeqCst), 0);
        drop(w);

        let f = fails.clone();
        let bad = IndexWriter::start(
            d.join("missing").join("index.rkyv"),
            Arc::new(move || {
                f.fetch_add(1, Ordering::SeqCst);
            }),
        );
        bad.submit(snap_index(&t, None));
        bad.flush();
        assert_eq!(fails.load(Ordering::SeqCst), 1);
        drop(bad);
        let _ = fs::remove_dir_all(&d);
    }

    fn with_pending(mut t: Tree) -> Tree {
        let mut m = t
            .get(&RelPath::new("src/a.txt").unwrap())
            .unwrap()
            .meta
            .clone();
        m.hash = None;
        m.size = 77;
        let stat = StatKey {
            dev: 1,
            ino: 99,
            size: 77,
            mtime_ns: 3,
            ctime_ns: 4,
            mode: 0o100_644,
        };
        for p in ["src/pending.txt", ".git/pending-ref"] {
            let domain = if p.starts_with(".git") {
                Domain::GitRo
            } else {
                Domain::Synced
            };
            let mut m = m.clone();
            m.git_ro = domain == Domain::GitRo;
            t.observe(
                &RelPath::new(p).unwrap(),
                Observed::Present {
                    meta: m,
                    stat,
                    domain,
                },
            );
        }
        t
    }

    #[test]
    fn a_pending_entry_survives_a_save_and_load_and_stays_pending() {
        let d = tmp_dir();
        let p = d.join("index.rkyv");
        let t = with_pending(sample());
        assert_eq!(t.pending(), 2);
        save_index(&p, &t, None).unwrap();
        let (mut u, _) = load_index(&p).unwrap();
        assert_eq!(by_path(&u), by_path(&t));
        assert_eq!(u.pending(), 2);
        assert_eq!(u.seq(), t.seq());
        let rp = RelPath::new("src/pending.txt").unwrap();
        let (a, b) = (u.get(&rp).unwrap(), t.get(&rp).unwrap());
        assert!(a.is_pending());
        assert_eq!((a.stat, a.seq, a.domain), (b.stat, b.seq, b.domain));
        let (ver, stat) = (a.seq, a.stat);

        // the loaded tree can still learn the hash for the version it saved
        assert!(u.set_hash(&rp, ver, &stat, [5; 32]));
        assert_eq!(u.pending(), 1);

        let g = d.join("tree.rkyv");
        let entries = snap(&t);
        assert!(
            entries
                .iter()
                .any(|e| e.meta.hash.is_none() && e.meta.kind == Kind::File)
        );
        save_guest_tree(&g, 5, 9, &entries).unwrap();
        assert_eq!(load_guest_tree(&g), Some((5, 9, entries)));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn only_files_may_lack_a_hash_and_only_files_may_have_one() {
        let base = |kind: u8, hash: Option<[u8; 32]>, link: Option<&str>| DiskMeta {
            kind,
            perm: 0o644,
            size: 1,
            mtime_ns: 0,
            ctime_ns: 0,
            hash,
            link: link.map(str::to_owned),
            git_ro: false,
        };
        assert!(meta_from_disk(&base(0, None, None)).is_some_and(|m| m.hash.is_none()));
        assert_eq!(
            meta_from_disk(&base(0, Some([1; 32]), None)).and_then(|m| m.hash),
            Some([1; 32])
        );
        assert!(meta_from_disk(&base(1, Some([1; 32]), None)).is_none());
        assert!(meta_from_disk(&base(2, Some([1; 32]), Some("t"))).is_none());
        assert!(meta_from_disk(&base(1, None, None)).is_some());
        assert!(meta_from_disk(&base(2, None, Some("t"))).is_some());
        assert!(meta_from_disk(&base(0, None, Some("t"))).is_none());
    }

    #[test]
    fn clean_marker_is_single_use_and_bound_to_the_saved_seq() {
        let d = tmp_dir();
        let p = d.join("index.rkyv");
        let t = sample();
        assert!(!take_clean(&p, &t));
        mark_clean(&p, &t).unwrap();
        assert!(take_clean(&p, &t));
        assert!(!take_clean(&p, &t));
        mark_clean(&p, &t).unwrap();
        let mut later = sample();
        later.observe(
            &RelPath::new("src/b.txt").unwrap(),
            Observed::Present {
                meta: t
                    .get(&RelPath::new("src/a.txt").unwrap())
                    .unwrap()
                    .meta
                    .clone(),
                stat: StatKey::default(),
                domain: Domain::Synced,
            },
        );
        assert!(!take_clean(&p, &later));
        assert!(!take_clean(&p, &t));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_files_mean_rescan() {
        let d = tmp_dir();
        let p = d.join("index.rkyv");
        assert!(load_index(&p).is_none());
        save_index(&p, &sample(), None).unwrap();
        let good = fs::read(&p).unwrap();

        let mut flipped = good.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x40;
        fs::write(&p, &flipped).unwrap();
        assert!(load_index(&p).is_none());

        fs::write(&p, &good[..good.len() - 3]).unwrap();
        assert!(load_index(&p).is_none());

        fs::write(&p, &good[..10]).unwrap();
        assert!(load_index(&p).is_none());

        let mut magic = good.clone();
        magic[0] = b'X';
        fs::write(&p, &magic).unwrap();
        assert!(load_index(&p).is_none());

        let mut version = good.clone();
        version[8] = version[8].wrapping_add(1);
        fs::write(&p, &version).unwrap();
        assert!(load_index(&p).is_none());

        // a valid header and checksum over bytes that are not a DiskIndex must fail validation
        let garbage = vec![0xffu8; 200];
        let mut forged = good[..HEADER].to_vec();
        forged[16..24].copy_from_slice(&(garbage.len() as u64).to_le_bytes());
        forged[24..56].copy_from_slice(blake3::hash(&garbage).as_bytes());
        forged.extend_from_slice(&garbage);
        fs::write(&p, &forged).unwrap();
        assert!(load_index(&p).is_none());

        fs::write(&p, &good).unwrap();
        assert!(load_guest_tree(&p).is_none());
        assert!(load_index(&p).is_some());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn structurally_invalid_trees_are_rejected() {
        let d = tmp_dir();
        let p = d.join("index.rkyv");
        let meta = meta_to_disk(&Meta {
            kind: Kind::Dir,
            perm: 0o755,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            hash: None,
            link: None,
            git_ro: false,
        });
        let stat = DiskStat {
            dev: 0,
            ino: 0,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            mode: 0,
        };
        let node = |parent: u32, name: &str| DiskNode {
            parent,
            name: name.to_owned(),
            meta: meta.clone(),
            stat: stat.clone(),
            domain: 0,
            seq: 1,
        };
        let cases = [
            vec![node(1, "a")],
            vec![node(0, "a"), node(5, "b")],
            vec![node(0, "a/b")],
            vec![node(0, "..")],
            vec![node(0, "a"), node(0, "a")],
        ];
        for nodes in cases {
            save(
                &p,
                FileKind::Index,
                &DiskIndex {
                    index: [0; 16],
                    seq: 1,
                    resume: None,
                    nodes,
                },
            )
            .unwrap();
            assert!(load_index(&p).is_none());
        }
        save(
            &p,
            FileKind::Index,
            &DiskIndex {
                index: [0; 16],
                seq: 1,
                resume: None,
                nodes: vec![node(0, "a"), node(1, "b")],
            },
        )
        .unwrap();
        assert_eq!(load_index(&p).map(|(t, _)| t.len()), Some(2));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn guest_tree_and_lru_round_trip() {
        let d = tmp_dir();
        let t = sample();
        let entries = snap(&t);
        assert!(entries.iter().all(|e| e.ver > 0));
        let g = d.join("tree.rkyv");
        save_guest_tree(&g, 5, 9, &entries).unwrap();
        assert_eq!(load_guest_tree(&g), Some((5, 9, entries)));
        let l = d.join("lru.bin");
        let items = vec![([1u8; 32], 10, 100), ([2u8; 32], 20, 200)];
        save_lru(&l, &items).unwrap();
        assert_eq!(load_lru(&l), Some(items));
        assert!(load_index(&l).is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
