// shared files this node offers to its project's machines on relay and lan projects, and pulling them from others
use super::{
    tmp::{NodeDir, private_dirs, sweep},
    types::{Transport, Tx},
};
use crate::{
    config::{read_private, write_private},
    crypto::trust::{PeerKey, hex, now_unix},
    guest::wipe::Summary,
    net::conn::chunk_buf,
    proto::{
        Body, CHUNK_MAX, Name, RANGE_FILE_MIN, RANGE_UNIT, ReqId,
        peer::{KeyIdB, OBJ_MAX, ObjId, Offer, PeerErr, PeerMsg, PeerReply, Scope},
    },
    sys::{self, fd::AsFd, lock, private},
};
use crossbeam_channel::bounded;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

pub const SHARED_DIR: &str = "shared";
const TEMP_DIR: &str = "temp";
const META_EXT: &str = ".offer";
const META_MAX: u64 = 64 << 10;
// ranges of one pull asked for beyond the one being written
const PULL_AHEAD: usize = 2;
// two ranged pulls of one caller at once, each with its ranges ahead; the node's worker caps still bound the rest
pub const PULLS_PER_CALLER: usize = 2 * (PULL_AHEAD + 1);
// a range refused as busy is asked again after a growing pause, for at most this long in all
const BUSY_WAIT: Duration = Duration::from_secs(3);
const BUSY_PAUSE: Duration = Duration::from_millis(20);
pub const PART_PREFIX: &str = ".proj~pull-";
// a copy being published, renamed to its id once its meta is written
const PUB_PREFIX: &str = ".proj~pub-";
// what a node's temp tree keeps: pulls older than a day go, and the oldest past the cap
const TEMP_AGE: Duration = Duration::from_secs(24 * 3600);
const TEMP_CAP: u64 = 8 << 30;
// a pull written to this recently may still be running and is never taken for the cap
const TEMP_BUSY: Duration = Duration::from_secs(10 * 60);
const PART_SUFFIX: &str = ".part";
const ROOM_PREFIX: &str = "room-";
const COPY_BUF: usize = 256 << 10;
const UNIQUE_TRIES: u32 = 1000;
// what a project's store belongs to and when a node last used it
const KIND_FILE: &str = "kind";
const KIND_MAX: u64 = 256;
// a relay project ends with its session and gets a new id next time, so its idle store goes soon; a lan
// project is only known by its host and name, so its store stays for as long as a return is plausible
const RELAY_IDLE: Duration = Duration::from_secs(2 * 24 * 3600);
const LAN_IDLE: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Debug)]
pub enum Error {
    Name(String),
    NotFile(PathBuf),
    TooLarge(u64),
    Closed,
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(why) => write!(f, "invalid shared name: {why}"),
            Self::NotFile(p) => write!(f, "{} is not a regular file", p.display()),
            Self::TooLarge(n) => write!(
                f,
                "{n} bytes is more than the {OBJ_MAX} a shared file may hold"
            ),
            Self::Closed => f.write_str("the node is shutting down"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn bad_name(s: &str, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{s:?} cannot be a file name on every machine: {why}"),
    )
}

// a name every os can create: proto name rules, nothing ntfs refuses, no device names
pub fn file_name(s: &str) -> io::Result<Name> {
    file_name_on(s, true)
}

// a name this machine can create as one plain directory entry; `windows` adds what ntfs and win32 refuse
pub fn file_name_on(s: &str, windows: bool) -> io::Result<Name> {
    let n = Name::new(s).map_err(|e| bad_name(s, &e.to_string()))?;
    if s.chars().any(|c| c.is_control() || c == '\\') {
        return Err(bad_name(s, "it holds a separator or a control character"));
    }
    if !windows {
        return Ok(n);
    }
    if s.contains(['<', '>', ':', '"', '|', '?', '*']) {
        return Err(bad_name(s, "it holds a separator or a reserved character"));
    }
    if s.ends_with('.') || s.ends_with(' ') {
        return Err(bad_name(s, "it ends with a dot or a space"));
    }
    let stem = s.split('.').next().unwrap_or(s).trim_end_matches(' ');
    let up = stem.to_ascii_uppercase();
    let numbered = |p: &str| {
        up.strip_prefix(p).is_some_and(|d| {
            matches!(
                d,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    if matches!(
        up.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
    {
        return Err(bad_name(s, "it is a reserved device name"));
    }
    Ok(n)
}

// a project id is used as one directory name only when it is plainly one
fn project_component(project: &str) -> String {
    let plain = (1..=64).contains(&project.len())
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        project.to_owned()
    } else {
        hex(&blake3::hash(project.as_bytes()).as_bytes()[..16])
    }
}

fn transport_tag(t: Transport) -> &'static str {
    match t {
        Transport::Lan => "lan",
        Transport::Relay => "relay",
        Transport::Cloud => "cloud",
    }
}

fn idle_limit(t: Transport) -> Option<Duration> {
    match t {
        Transport::Lan => Some(LAN_IDLE),
        Transport::Relay => Some(RELAY_IDLE),
        Transport::Cloud => None,
    }
}

fn stamp_store(dir: &Path, t: Transport, at: u64) -> io::Result<()> {
    write_private(
        dir,
        KIND_FILE,
        format!("{} {at}\n", transport_tag(t)).as_bytes(),
    )
}

// the transport a store was claimed under and when it was last used; a store never claimed is not one of ours
fn store_state(dir: &Path) -> Option<(Transport, u64)> {
    let raw = read_private(&dir.join(KIND_FILE), KIND_MAX).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let mut it = text.split_whitespace();
    let t = match it.next()? {
        "lan" => Transport::Lan,
        "relay" => Transport::Relay,
        "cloud" => Transport::Cloud,
        _ => return None,
    };
    Some((t, it.next()?.parse().ok()?))
}

// a node of some process is running in the store while its temp tree has an owner that is not gone
fn in_use(dir: &Path) -> bool {
    let temp = dir.join(TEMP_DIR);
    sweep(&temp);
    match fs::read_dir(&temp) {
        Ok(mut rd) => rd.next().is_some(),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

// whether the temp tree holds a node besides `own`; dead nodes were swept before, so any other is running
fn other_nodes(temp_root: &Path, own: &str) -> bool {
    match fs::read_dir(temp_root) {
        Ok(rd) => rd.flatten().any(|e| e.file_name() != own),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

// removes the stores under `root` of lan and relay projects that no node has used for their idle limit and
// none holds now, and the unmarked `lan-` stores a node never claimed; cloud stores and anything else stay
fn sweep_stores(root: &Path, keep: &Path, now: u64) -> usize {
    let Ok(rd) = fs::read_dir(root) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let path = e.path();
        if path == keep || !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let unmarked_lan = e.file_name().to_string_lossy().starts_with("lan-");
        let due = |dir: &Path| match store_state(dir) {
            Some((t, last)) => {
                idle_limit(t).is_some_and(|l| now.saturating_sub(last) >= l.as_secs())
            }
            None => unmarked_lan && !dir.join(KIND_FILE).exists(),
        };
        if !due(&path) || in_use(&path) {
            continue;
        }
        // read again right before the removal: a node may have claimed the store since
        if !due(&path) || private::check_dir(&path).is_err() {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            n += 1;
        }
    }
    n
}

// a node's first step in a project: marks the project's store with its transport and the time, then
// removes the idle stores of other lan and relay projects
pub fn claim_store(state: &Path, project: &str, transport: Transport) -> io::Result<()> {
    let root = private_dirs(state, &[SHARED_DIR])?;
    let dir = private_dirs(&root, &[&project_component(project)])?;
    stamp_store(&dir, transport, now_unix())?;
    sweep_stores(&root, &dir, now_unix());
    Ok(())
}

// the stores of the sessions that take part in one lan project here, which differ by mount: each is an empty file
// named like the store. a project is told as its stores always were, by its host and name
fn room_dir(state: &Path, room: &str) -> io::Result<PathBuf> {
    let id = hex(&blake3::hash(room.as_bytes()).as_bytes()[..8]);
    private_dirs(state, &[SHARED_DIR, &format!("{ROOM_PREFIX}{id}")])
}

pub fn enter_room(state: &Path, room: &str, project: &str) -> io::Result<()> {
    let store = project_component(project);
    if !state.join(SHARED_DIR).join(&store).is_dir() {
        return Ok(());
    }
    write_private(&room_dir(state, room)?, &store, b"")
}

// a store that is gone is taken off
pub fn room_stores(state: &Path, room: &str) -> Vec<String> {
    let Ok(dir) = room_dir(state, room) else {
        return Vec::new();
    };
    let names = fs::read_dir(&dir).into_iter().flatten().flatten();
    names
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            let there = state.join(SHARED_DIR).join(n).is_dir();
            if !there {
                let _ = fs::remove_file(dir.join(n));
            }
            there
        })
        .collect()
}

// keeps a store's use time current when its node ends
fn touch_store(dir: &Path) {
    let Some((t, _)) = store_state(dir) else {
        return;
    };
    let _ = stamp_store(dir, t, now_unix());
}

#[derive(Serialize, Deserialize)]
struct Meta {
    offer: Offer,
    mtime_ns: i64,
}

enum Stored {
    Held(Held),
    Foreign,
    Bad,
}

#[derive(Clone)]
struct Held {
    offer: Offer,
    path: PathBuf,
    mtime_ns: i64,
}

impl Held {
    fn expired(&self, now: u64) -> bool {
        self.offer.expires.is_some_and(|e| now >= e)
    }

    fn remove_files(&self) {
        let _ = fs::remove_file(&self.path);
        if self.offer.scope == Scope::Project {
            let _ = fs::remove_file(meta_path(&self.path));
        }
    }
}

fn meta_path(data: &Path) -> PathBuf {
    let mut s = data.as_os_str().to_owned();
    s.push(META_EXT);
    PathBuf::from(s)
}

fn open_nofollow(p: &Path) -> io::Result<File> {
    sys::open_nofollow(OpenOptions::new().read(true), p, false)
}

// one pull a caller has running; the count drops with it
pub struct PullSlot {
    map: Arc<Mutex<HashMap<KeyIdB, usize>>>,
    key: KeyIdB,
}

impl Drop for PullSlot {
    fn drop(&mut self) {
        let mut m = lock(&self.map);
        if let Some(n) = m.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}

// a body ready to stream: the file was opened without following links and matched its offer
pub struct Served {
    pub offer: Offer,
    file: File,
    pub start: u64,
    pub len: u64,
}

impl Served {
    // the body bytes alone, for a reader on this machine
    pub fn into_reader(mut self) -> io::Result<impl Read + Send> {
        self.file.seek(SeekFrom::Start(self.start))?;
        Ok(self.file.take(self.len))
    }

    // the reply, then the bytes in chunks at their file offsets; false once the session is gone or the file fails
    pub fn send(mut self, id: ReqId, tx: &dyn Tx) -> bool {
        let reply = PeerReply::SharedBody {
            offer: self.offer.clone(),
            body: Body::Stream { len: self.len },
        };
        if !tx.send(PeerMsg::Resp { id, res: Ok(reply) }) {
            return false;
        }
        if self.file.seek(SeekFrom::Start(self.start)).is_err() {
            return false;
        }
        let end = self.start + self.len;
        let mut off = self.start;
        while off < end {
            let n = (end - off).min(CHUNK_MAX as u64) as usize;
            let mut buf = chunk_buf(n);
            if self.file.read_exact(&mut buf).is_err() {
                return false;
            }
            let at = off;
            off += n as u64;
            if !tx.chunk(id, at, buf, off == end) {
                return false;
            }
        }
        true
    }
}

pub struct Offers {
    dir: PathBuf,
    temp: NodeDir,
    // the stores of other sessions this node offers from as well, each held as its own is
    joined: Mutex<Vec<(PathBuf, NodeDir)>>,
    publisher: KeyIdB,
    held: Mutex<HashMap<ObjId, Held>>,
    pulls: Arc<Mutex<HashMap<KeyIdB, usize>>>,
    closed: AtomicBool,
}

impl Offers {
    // temp trees of dead nodes go first; project-scope offers that still match their copies come back, and
    // leftovers are only cleared when no other node is running in the store
    pub fn open(state: &Path, project: &str, publisher: KeyIdB) -> io::Result<Self> {
        let dir = private_dirs(state, &[SHARED_DIR, &project_component(project)])?;
        let temp_root = private_dirs(&dir, &[TEMP_DIR])?;
        sweep(&temp_root);
        let temp = NodeDir::create(&temp_root)?;
        let alone = !other_nodes(&temp_root, temp.id());
        let o = Self {
            dir,
            temp,
            joined: Mutex::default(),
            publisher,
            held: Mutex::new(HashMap::new()),
            pulls: Arc::new(Mutex::new(HashMap::new())),
            closed: AtomicBool::new(false),
        };
        o.load(&o.dir, alone);
        Ok(o)
    }

    pub fn join(&self, stores: &[String]) {
        let Some(root) = self.dir.parent() else {
            return;
        };
        let mut joined = lock(&self.joined);
        for name in stores {
            let dir = root.join(name);
            let known = dir == self.dir || joined.iter().any(|(d, _)| *d == dir);
            if known || !matches!(store_state(&dir), Some((Transport::Lan, _))) {
                continue;
            }
            let held = private_dirs(root, &[name, TEMP_DIR]).and_then(|temp| {
                sweep(&temp);
                let node = NodeDir::create(&temp)?;
                let alone = !other_nodes(&temp, node.id());
                Ok((node, alone))
            });
            if let Ok((node, alone)) = held {
                touch_store(&dir);
                self.load(&dir, alone);
                joined.push((dir, node));
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn temp_dir(&self) -> &Path {
        self.temp.path()
    }

    fn load_one(&self, id: ObjId, data: &Path) -> Stored {
        let Some(m) = read_private(&meta_path(data), META_MAX)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Meta>(&raw).ok())
        else {
            return Stored::Bad;
        };
        let o = &m.offer;
        let fits = o.id == id
            && o.scope == Scope::Project
            && o.validate().is_ok()
            && file_name(o.name.as_str()).is_ok();
        if !fits {
            return Stored::Bad;
        }
        if o.publisher != self.publisher {
            return Stored::Foreign;
        }
        let Ok(k) = sys::stat_key_path(data, false) else {
            return Stored::Bad;
        };
        let regular = sys::kind_of_mode(k.mode) == Some(crate::proto::Kind::File);
        let expired = o.expires.is_some_and(|e| now_unix() >= e);
        if !regular || k.size != o.size || k.mtime_ns != m.mtime_ns || expired {
            return Stored::Bad;
        }
        Stored::Held(Held {
            offer: m.offer.clone(),
            path: data.to_path_buf(),
            mtime_ns: m.mtime_ns,
        })
    }

    // anything that does not load cleanly is a leftover of a crash or an edit, and goes. a publish writes its
    // meta before its copy takes the final name, so a copy without a meta is always stray; a staged copy or a
    // meta without its copy may be another node's publish in flight, and goes only when no other node runs
    fn load(&self, dir: &Path, alone: bool) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut found = Vec::new();
        let mut stray = Vec::new();
        for e in rd.flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with(PUB_PREFIX) {
                if alone {
                    stray.push(dir.join(&name));
                }
                continue;
            }
            let stem = name.strip_suffix(META_EXT).unwrap_or(&name);
            match ObjId::from_hex(stem) {
                Some(id) if name.ends_with(META_EXT) => found.push(id),
                Some(_) => {}
                None => continue,
            }
            stray.push(dir.join(&name));
        }
        let mut held = lock(&self.held);
        // another identity's offers under the same state dir are left alone, never served
        let mut kept = Vec::new();
        for id in found {
            let data = dir.join(id.to_hex());
            match self.load_one(id, &data) {
                Stored::Held(h) => {
                    held.insert(id, h);
                }
                Stored::Foreign => {}
                Stored::Bad if !alone && fs::symlink_metadata(&data).is_err() => {
                    kept.push(meta_path(&data));
                    continue;
                }
                Stored::Bad => continue,
            }
            kept.push(meta_path(&data));
            kept.push(data);
        }
        for p in stray.iter().filter(|p| !kept.contains(*p)) {
            let _ = fs::remove_file(p);
        }
    }

    pub fn publish(
        &self,
        src: &Path,
        name: Name,
        scope: Scope,
        keep: Option<Duration>,
    ) -> Result<Offer, Error> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        file_name(name.as_str()).map_err(|e| Error::Name(e.to_string()))?;
        let src = sys::paths::canonicalize(src)?;
        let m = fs::metadata(&src)?;
        if !m.is_file() {
            return Err(Error::NotFile(src));
        }
        if m.len() > OBJ_MAX {
            return Err(Error::TooLarge(m.len()));
        }
        let (parent, leaf) = match (src.parent(), src.file_name().map(|n| n.to_str())) {
            (Some(p), Some(Some(n))) => (p, n),
            (Some(_), Some(None)) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a utf-8 path", src.display()),
                )));
            }
            _ => return Err(Error::NotFile(src.clone())),
        };
        let dir = match scope {
            Scope::Project => self.dir.clone(),
            Scope::Temp => self.temp.path().to_path_buf(),
        };
        let id = ObjId::random().map_err(|_| io::Error::other("system random source failed"))?;
        let data = dir.join(id.to_hex());
        let staged_name = format!("{PUB_PREFIX}{}", id.to_hex());
        let staged = dir.join(&staged_name);
        let flags = sys::fs::OFlags::RDONLY | sys::fs::OFlags::DIRECTORY | sys::fs::OFlags::CLOEXEC;
        let src_dir =
            sys::fs::open(parent, flags, sys::fs::Mode::empty()).map_err(io::Error::from)?;
        let dst_dir =
            sys::fs::open(&dir, flags, sys::fs::Mode::empty()).map_err(io::Error::from)?;
        sys::clone_at(src_dir.as_fd(), leaf, dst_dir.as_fd(), &staged_name)?;
        match self.record(id, &staged, &data, name, scope, keep) {
            Ok(o) => Ok(o),
            Err(e) => {
                let _ = fs::remove_file(&staged);
                let _ = fs::remove_file(&data);
                let _ = fs::remove_file(meta_path(&data));
                Err(e)
            }
        }
    }

    // the copy is what peers get, so its own bytes are hashed and its version kept; it takes its final name last
    fn record(
        &self,
        id: ObjId,
        staged: &Path,
        data: &Path,
        name: Name,
        scope: Scope,
        keep: Option<Duration>,
    ) -> Result<Offer, Error> {
        let mut f = open_nofollow(staged)?;
        let k = sys::stat_key(f.as_fd())?;
        if k.size > OBJ_MAX {
            return Err(Error::TooLarge(k.size));
        }
        let mut h = blake3::Hasher::new();
        let n = io::copy(&mut (&mut f).take(k.size + 1), &mut h)?;
        if n != k.size || sys::stat_key(f.as_fd())?.mtime_ns != k.mtime_ns {
            return Err(Error::Io(io::Error::other(
                "the shared copy changed while it was hashed",
            )));
        }
        // windows renames no file that is still open
        drop(f);
        let created = now_unix();
        let offer = Offer {
            id,
            name,
            size: k.size,
            hash: *h.finalize().as_bytes(),
            scope,
            created,
            expires: keep.map(|d| created.saturating_add(d.as_secs())),
            publisher: self.publisher,
        };
        if scope == Scope::Project {
            let meta = Meta {
                offer: offer.clone(),
                mtime_ns: k.mtime_ns,
            };
            let text = serde_json::to_vec(&meta).map_err(io::Error::other)?;
            let dir = data.parent().unwrap_or(&self.dir);
            write_private(dir, &format!("{}{META_EXT}", id.to_hex()), &text)?;
        }
        fs::rename(staged, data)?;
        let held = Held {
            offer: offer.clone(),
            path: data.to_path_buf(),
            mtime_ns: k.mtime_ns,
        };
        lock(&self.held).insert(id, held);
        Ok(offer)
    }

    pub fn unpublish(&self, id: &ObjId) -> bool {
        let gone = lock(&self.held).remove(id);
        gone.inspect(Held::remove_files).is_some()
    }

    // drops what expired, then looks at what is left under the same lock; nothing is copied but what `f` takes
    fn unexpired<T>(&self, f: impl FnOnce(&HashMap<ObjId, Held>) -> T) -> T {
        let now = now_unix();
        let mut held = lock(&self.held);
        held.retain(|_, h| {
            let dead = h.expired(now);
            if dead {
                h.remove_files();
            }
            !dead
        });
        f(&held)
    }

    pub fn list(&self) -> Vec<Offer> {
        let mut v: Vec<Offer> = self.unexpired(|m| m.values().map(|h| h.offer.clone()).collect());
        v.sort_by_key(|a| (a.created, a.id.0));
        v
    }

    pub fn stat(&self, id: &ObjId) -> Option<Offer> {
        self.unexpired(|m| m.get(id).map(|h| h.offer.clone()))
    }

    // at most PULLS_PER_CALLER at once for one caller
    pub fn pull_slot(&self, caller: &PeerKey) -> Option<PullSlot> {
        let mut m = lock(&self.pulls);
        let n = m.entry(caller.0).or_insert(0);
        if *n >= PULLS_PER_CALLER {
            return None;
        }
        *n += 1;
        Some(PullSlot {
            map: self.pulls.clone(),
            key: caller.0,
        })
    }

    // files of RANGE_FILE_MIN or more only go out in ranges; a copy changed since it was published is refused
    pub fn open_body(&self, id: &ObjId, range: Option<(u64, u32)>) -> Result<Served, PeerErr> {
        if self.closed.load(Ordering::Acquire) {
            return Err(PeerErr::NotFound);
        }
        let (offer, path, mtime_ns) = self
            .unexpired(|m| {
                m.get(id)
                    .map(|h| (h.offer.clone(), h.path.clone(), h.mtime_ns))
            })
            .ok_or(PeerErr::NotFound)?;
        let file = open_nofollow(&path).map_err(|_| PeerErr::Io)?;
        let k = sys::stat_key(file.as_fd()).map_err(|_| PeerErr::Io)?;
        let regular = sys::kind_of_mode(k.mode) == Some(crate::proto::Kind::File);
        if !regular || k.size != offer.size || k.mtime_ns != mtime_ns {
            return Err(PeerErr::Io);
        }
        let size = offer.size;
        let (start, len) = match range {
            None if size >= RANGE_FILE_MIN => return Err(PeerErr::Invalid),
            None => (0, size),
            Some((_, n)) if n > RANGE_UNIT => return Err(PeerErr::Invalid),
            Some((off, _)) if off > size => return Err(PeerErr::Invalid),
            Some((off, n)) => (off, u64::from(n).min(size - off)),
        };
        Ok(Served {
            offer,
            file,
            start,
            len,
        })
    }

    // temp-scope offers and their copies end with the node; project-scope ones stay on disk
    pub fn shutdown(&self) -> io::Result<Summary> {
        self.closed.store(true, Ordering::Release);
        lock(&self.held).retain(|_, h| h.offer.scope == Scope::Project);
        touch_store(&self.dir);
        for (dir, node) in lock(&self.joined).drain(..) {
            touch_store(&dir);
            let _ = node.wipe();
        }
        self.temp.wipe()
    }
}

// where a pulled file goes
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullDest {
    // a directory takes the offer's name; anything else is the file to write; the bool replaces an existing one
    Path(PathBuf, bool),
    Downloads,
    // a fresh directory in the node's temp tree, with this name or the offer's
    Tmp(Option<String>),
}

// the other machine's side of a pull; the peer client implements it over a peer session. ranges are fetched
// from a second thread while an earlier one is written
pub trait PullSource: Sync {
    fn stat(&self, id: ObjId) -> io::Result<Offer>;
    // the body bytes of the whole file, or of one range of at most RANGE_UNIT
    fn fetch(&self, id: ObjId, range: Option<(u64, u32)>) -> io::Result<Box<dyn Read + Send>>;
}

// this node's own store as the other machine's side of a pull
pub struct LocalSource<'a>(pub &'a Offers);

impl PullSource for LocalSource<'_> {
    fn stat(&self, id: ObjId) -> io::Result<Offer> {
        self.0
            .stat(&id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such shared file"))
    }

    fn fetch(&self, id: ObjId, range: Option<(u64, u32)>) -> io::Result<Box<dyn Read + Send>> {
        let served = self.0.open_body(&id, range).map_err(|e| {
            let kind = match e {
                PeerErr::NotFound => io::ErrorKind::NotFound,
                PeerErr::Invalid => io::ErrorKind::InvalidInput,
                PeerErr::Busy => io::ErrorKind::ResourceBusy,
                _ => io::ErrorKind::Other,
            };
            io::Error::new(kind, "the shared file cannot be read")
        })?;
        Ok(Box::new(served.into_reader()?))
    }
}

pub fn downloads_dir() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        crate::sys::paths::known_folder(crate::sys::paths::Known::Downloads).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the downloads folder is unknown")
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(p) = crate::config::abs_env("XDG_DOWNLOAD_DIR") {
            return Ok(p);
        }
        Ok(crate::config::home()?.join("Downloads"))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(crate::config::home()?.join("Downloads"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Existing {
    Refuse,
    Replace,
    // `name (1).ext` and so on, as a browser saves downloads
    Number,
}

fn numbered(name: &str, i: u32) -> String {
    if i == 0 {
        return name.to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({i}).{ext}"),
        _ => format!("{name} ({i})"),
    }
}

fn part_name(id: &ObjId) -> String {
    format!("{PART_PREFIX}{}{PART_SUFFIX}", id.to_hex())
}

fn exists_nofollow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

fn refuse_existing(p: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{} already exists; pass --to PATH --force to replace it",
            p.display()
        ),
    )
}

// a part file of ours left by an earlier pull, or a fresh one created exclusively without following links
fn open_part(path: &Path, resume: bool, size: u64) -> io::Result<(File, u64)> {
    if resume {
        let mut o = OpenOptions::new();
        o.read(true).write(true);
        // anything else at the part name, a planted link included, is removed below and never opened
        if let Ok(f) = sys::open_nofollow(&mut o, path, false) {
            let m = f.metadata()?;
            if m.is_file() && private::is_mine(path) && m.len() <= size {
                return Ok((f, m.len()));
            }
        }
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut o = OpenOptions::new();
    o.read(true).write(true).create_new(true);
    Ok((sys::open_nofollow(&mut o, path, false)?, 0))
}

fn copy_exact(r: &mut dyn Read, w: &mut File, h: &mut blake3::Hasher, n: u64) -> io::Result<()> {
    let mut buf = vec![0u8; COPY_BUF];
    let mut left = n;
    while left > 0 {
        let want = left.min(COPY_BUF as u64) as usize;
        let got = match r.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the other machine sent less than it offered",
                ));
            }
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        w.write_all(&buf[..got])?;
        h.update(&buf[..got]);
        left -= got as u64;
    }
    let mut extra = [0u8; 1];
    loop {
        match r.read(&mut extra) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the other machine sent more than it offered",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

type Fetched = io::Result<Box<dyn Read + Send>>;

// the ranges from `have` on, written in order while up to PULL_AHEAD more are asked for; what was written before
// an error stays in the file in order, so a later pull resumes from it
fn pull_ranges(
    src: &dyn PullSource,
    offer: &Offer,
    have: u64,
    f: &mut File,
    h: &mut blake3::Hasher,
) -> io::Result<()> {
    let ranges: Vec<(u64, u64)> = (have..offer.size)
        .step_by(RANGE_UNIT as usize)
        .map(|off| (off, (offer.size - off).min(u64::from(RANGE_UNIT))))
        .collect();
    thread::scope(|s| {
        let (tx, rx) = bounded::<Fetched>(PULL_AHEAD - 1);
        let asks = &ranges;
        s.spawn(move || {
            for &(off, n) in asks {
                let r = fetch_busy(src, offer.id, (off, n as u32));
                let failed = r.is_err();
                if tx.send(r).is_err() || failed {
                    return;
                }
            }
        });
        for &(_, n) in &ranges {
            let mut r = rx
                .recv()
                .map_err(|_| io::Error::other("the range fetcher stopped"))??;
            copy_exact(&mut r, f, h, n)?;
        }
        Ok(())
    })
}

// one range, asked again while the other machine is busy with this one's other pulls, up to BUSY_WAIT
fn fetch_busy(src: &dyn PullSource, id: ObjId, range: (u64, u32)) -> Fetched {
    let until = std::time::Instant::now() + BUSY_WAIT;
    let mut pause = BUSY_PAUSE;
    loop {
        match src.fetch(id, Some(range)) {
            Err(e) if e.kind() == io::ErrorKind::ResourceBusy => {
                let left = until.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(e);
                }
                thread::sleep(pause.min(left));
                pause = (pause * 2).min(BUSY_WAIT / 4);
            }
            r => return r,
        }
    }
}

fn mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the pulled file does not match the offer's hash; it was deleted",
    )
}

// fetches into `.proj~pull-<id>.part` beside the destination, verifies the hash, then renames without following a link;
// a ranged pull that fails keeps its part so the next pull to the same place resumes from it
pub fn pull_into(
    dir: &Path,
    name: &str,
    existing: Existing,
    offer: &Offer,
    src: &dyn PullSource,
) -> io::Result<PathBuf> {
    pull_to(dir, name, existing, offer, src, true)
}

// the same pull into a fresh temp directory that no later pull comes back to: a failed one leaves nothing behind
pub fn pull_fresh(
    dir: &Path,
    name: &str,
    offer: &Offer,
    src: &dyn PullSource,
) -> io::Result<PathBuf> {
    pull_to(dir, name, Existing::Refuse, offer, src, false)
}

fn pull_to(
    dir: &Path,
    name: &str,
    existing: Existing,
    offer: &Offer,
    src: &dyn PullSource,
    resume: bool,
) -> io::Result<PathBuf> {
    offer
        .validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if name.starts_with(crate::proto::path::TMP_PREFIX) {
        return Err(bad_name(name, "proj keeps that prefix for its own files"));
    }
    let target = dir.join(name);
    if existing == Existing::Refuse && exists_nofollow(&target) {
        return Err(refuse_existing(&target));
    }
    if existing == Existing::Replace && fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is a directory", target.display()),
        ));
    }
    let part = dir.join(part_name(&offer.id));
    let ranged = offer.size >= RANGE_FILE_MIN;
    let (mut f, have) = open_part(&part, ranged && resume, offer.size)?;
    let mut h = blake3::Hasher::new();
    let got = (|| -> io::Result<()> {
        if have > 0 {
            f.seek(SeekFrom::Start(0))?;
            let n = io::copy(&mut (&mut f).take(have), &mut h)?;
            if n != have {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the partial file shrank while it was read",
                ));
            }
        }
        f.seek(SeekFrom::Start(have))?;
        if ranged {
            pull_ranges(src, offer, have, &mut f, &mut h)?;
        } else {
            let mut r = src.fetch(offer.id, None)?;
            copy_exact(&mut r, &mut f, &mut h, offer.size)?;
        }
        f.sync_all()
    })();
    drop(f);
    if let Err(e) = got {
        // a ranged pull keeps what arrived intact so the next attempt resumes from it
        if !(ranged && resume) || e.kind() == io::ErrorKind::InvalidData {
            let _ = fs::remove_file(&part);
        }
        return Err(e);
    }
    if *h.finalize().as_bytes() != offer.hash {
        let _ = fs::remove_file(&part);
        return Err(mismatch());
    }
    finish(dir, &part, name, existing).inspect_err(|_| {
        let _ = fs::remove_file(&part);
    })
}

// size and newest change of a tree, read without following links
fn tree_use(p: &Path, depth: u32) -> (u64, SystemTime) {
    let Ok(m) = fs::symlink_metadata(p) else {
        return (0, SystemTime::UNIX_EPOCH);
    };
    let at = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    if !m.is_dir() {
        return (m.len(), at);
    }
    let Ok(rd) = fs::read_dir(p) else {
        return (0, at);
    };
    rd.flatten()
        .filter(|_| depth > 0)
        .map(|e| tree_use(&e.path(), depth - 1))
        .fold((0, at), |(n, t), (en, et)| {
            (n.saturating_add(en), t.max(et))
        })
}

// the node's temp tree kept in bounds while the node runs: pull directories untouched for a day go, then the
// least recently written ones while the tree is over its cap, never one written in the last minutes
pub fn sweep_temp(node_dir: &Path, now: SystemTime) -> usize {
    sweep_temp_with(node_dir, now, TEMP_AGE, TEMP_CAP)
}

fn sweep_temp_with(node_dir: &Path, now: SystemTime, age: Duration, cap: u64) -> usize {
    let Ok(rd) = fs::read_dir(node_dir) else {
        return 0;
    };
    let mut dirs: Vec<(SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| {
            let (n, at) = tree_use(&e.path(), 8);
            (at, n, e.path())
        })
        .collect();
    dirs.sort_by_key(|d| d.0);
    let idle = |at: SystemTime| now.duration_since(at).unwrap_or_default();
    let mut total: u64 = dirs.iter().map(|d| d.1).sum();
    let mut gone = 0;
    for (at, n, p) in dirs {
        let old = idle(at) >= age;
        let over = total > cap && idle(at) >= TEMP_BUSY;
        if (old || over) && fs::remove_dir_all(&p).is_ok() {
            total = total.saturating_sub(n);
            gone += 1;
        }
    }
    gone
}

fn finish(dir: &Path, part: &Path, name: &str, existing: Existing) -> io::Result<PathBuf> {
    let flags = sys::fs::OFlags::RDONLY | sys::fs::OFlags::DIRECTORY | sys::fs::OFlags::CLOEXEC;
    let dfd = sys::fs::open(dir, flags, sys::fs::Mode::empty())?;
    let part_leaf = part
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("part file name"))?;
    match existing {
        Existing::Refuse => {
            sys::rename_noreplace(dfd.as_fd(), part_leaf, name).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    refuse_existing(&dir.join(name))
                } else {
                    e
                }
            })?;
            Ok(dir.join(name))
        }
        // rename replaces whatever entry is there, a link included, and never writes through it
        Existing::Replace => {
            if fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.is_dir()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is a directory", dir.join(name).display()),
                ));
            }
            fs::rename(part, dir.join(name))?;
            Ok(dir.join(name))
        }
        Existing::Number => {
            for i in 0..UNIQUE_TRIES {
                let n = numbered(name, i);
                match sys::rename_noreplace(dfd.as_fd(), part_leaf, &n) {
                    Ok(()) => return Ok(dir.join(n)),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            Err(refuse_existing(&dir.join(name)))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::peer::tmp::tests::state;
    use std::sync::atomic::AtomicUsize;

    pub(crate) const ME: KeyIdB = [7; 32];

    pub(crate) type Chunk = (ReqId, u64, Vec<u8>, bool);

    // a tx that keeps everything it is handed
    #[derive(Default)]
    pub(crate) struct Sink {
        pub msgs: Mutex<Vec<PeerMsg>>,
        pub chunks: Mutex<Vec<Chunk>>,
        pub closed: AtomicBool,
    }

    impl Tx for Sink {
        fn send(&self, msg: PeerMsg) -> bool {
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            lock(&self.msgs).push(msg);
            true
        }

        fn chunk(&self, id: ReqId, off: u64, data: Vec<u8>, last: bool) -> bool {
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            lock(&self.chunks).push((id, off, data, last));
            true
        }
    }

    // serves pulls straight from another node's offers, through the same Served path a session uses
    pub(crate) struct Direct<'a> {
        pub from: &'a Offers,
        pub fetches: AtomicUsize,
        // the byte at this offset of every body is flipped
        pub corrupt: Option<u64>,
        // fetches past this many fail
        pub fail_after: Option<usize>,
    }

    impl<'a> Direct<'a> {
        pub(crate) fn new(from: &'a Offers) -> Self {
            Self {
                from,
                fetches: AtomicUsize::new(0),
                corrupt: None,
                fail_after: None,
            }
        }
    }

    impl PullSource for Direct<'_> {
        fn stat(&self, id: ObjId) -> io::Result<Offer> {
            self.from
                .stat(&id)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }

        fn fetch(&self, id: ObjId, range: Option<(u64, u32)>) -> io::Result<Box<dyn Read + Send>> {
            let n = self.fetches.fetch_add(1, Ordering::SeqCst);
            if self.fail_after.is_some_and(|max| n >= max) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "link dropped",
                ));
            }
            let served = self
                .from
                .open_body(&id, range)
                .map_err(|e| io::Error::other(format!("{e:?}")))?;
            let sink = Sink::default();
            assert!(served.send(9, &sink));
            let mut body = Vec::new();
            for (_, off, data, _) in lock(&sink.chunks).iter() {
                assert_eq!(*off, range.map_or(0, |r| r.0) + body.len() as u64);
                body.extend_from_slice(data);
            }
            if let Some(at) = self.corrupt {
                let start = range.map_or(0, |r| r.0);
                if at >= start && at < start + body.len() as u64 {
                    body[(at - start) as usize] ^= 0xff;
                }
            }
            Ok(Box::new(io::Cursor::new(body)))
        }
    }

    pub(crate) fn content(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    #[test]
    fn names_that_some_machine_cannot_create_are_refused() {
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "CON",
            "con.txt",
            "Lpt1",
            "COM9.log",
            "nul",
            "aux.tar.gz",
            "x:y",
            "q?",
            "trail.",
            "trail ",
            "tab\tname",
            ".proj~pull-x",
        ] {
            assert!(file_name(bad).is_err(), "{bad:?} was accepted");
        }
        for good in [
            "report.txt",
            "a b.tar.gz",
            "con-fig",
            "COM10",
            "lpt",
            "é.bin",
            ".hidden",
        ] {
            assert!(file_name(good).is_ok(), "{good:?} was refused");
        }
    }

    #[test]
    fn publish_copies_hashes_lists_and_stats() {
        let st = state("offers-publish");
        let o = Offers::open(&st, "proj-1", ME).unwrap();
        let src = st.join("src.bin");
        let data = content(200_000, 3);
        fs::write(&src, &data).unwrap();
        let offer = o
            .publish(
                &src,
                name("src.bin"),
                Scope::Project,
                Some(Duration::from_secs(60)),
            )
            .unwrap();
        assert_eq!(offer.size, data.len() as u64);
        assert_eq!(offer.hash, *blake3::hash(&data).as_bytes());
        assert_eq!(offer.publisher, ME);
        assert_eq!(offer.expires, Some(offer.created + 60));
        let copy = o.dir().join(offer.id.to_hex());
        assert_eq!(fs::read(&copy).unwrap(), data);
        assert!(
            st.join(SHARED_DIR)
                .join("proj-1")
                .join(format!("{}.offer", offer.id.to_hex()))
                .exists()
        );
        fs::write(&src, b"changed after publishing").unwrap();
        assert_eq!(o.stat(&offer.id), Some(offer.clone()));
        assert_eq!(o.list(), vec![offer.clone()]);
        assert!(matches!(
            o.publish(&st, name("dir"), Scope::Temp, None),
            Err(Error::NotFile(_))
        ));
        assert!(matches!(
            o.publish(&src, name("CON"), Scope::Temp, None),
            Err(Error::Name(_))
        ));
        assert!(o.unpublish(&offer.id));
        assert!(!copy.exists());
        assert!(o.list().is_empty());
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn bodies_stream_in_chunks_and_ranges() {
        let st = state("offers-serve");
        let o = Offers::open(&st, "p", ME).unwrap();
        let src = st.join("f");
        let data = content(150_000, 1);
        fs::write(&src, &data).unwrap();
        let offer = o.publish(&src, name("f.bin"), Scope::Temp, None).unwrap();
        let sink = Sink::default();
        assert!(o.open_body(&offer.id, None).unwrap().send(4, &sink));
        let msgs = lock(&sink.msgs);
        assert!(matches!(
            &msgs[0],
            PeerMsg::Resp { id: 4, res: Ok(PeerReply::SharedBody { body: Body::Stream { len }, .. }) }
                if *len == data.len() as u64
        ));
        let chunks = lock(&sink.chunks);
        assert_eq!(chunks.len(), 3);
        assert!(
            chunks
                .iter()
                .all(|c| c.2.len() <= CHUNK_MAX && c.2.len() <= 64 << 10)
        );
        assert!(chunks.iter().take(2).all(|c| !c.3) && chunks[2].3);
        let joined: Vec<u8> = chunks.iter().flat_map(|c| c.2.clone()).collect();
        assert_eq!(joined, data);
        drop((msgs, chunks));
        let sink = Sink::default();
        assert!(
            o.open_body(&offer.id, Some((100_000, 70_000)))
                .unwrap()
                .send(5, &sink)
        );
        let chunks = lock(&sink.chunks);
        assert_eq!(chunks[0].1, 100_000);
        let joined: Vec<u8> = chunks.iter().flat_map(|c| c.2.clone()).collect();
        assert_eq!(joined, &data[100_000..]);
        assert!(matches!(
            o.open_body(&offer.id, Some((200_000, 1))),
            Err(PeerErr::Invalid)
        ));
        assert!(matches!(
            o.open_body(&ObjId([1; 16]), None),
            Err(PeerErr::NotFound)
        ));
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_modified_copy_is_refused() {
        let st = state("offers-modified");
        let o = Offers::open(&st, "p", ME).unwrap();
        let src = st.join("f");
        fs::write(&src, b"original contents").unwrap();
        let offer = o.publish(&src, name("f"), Scope::Project, None).unwrap();
        let copy = o.dir().join(offer.id.to_hex());
        fs::write(&copy, b"tampered contents!").unwrap();
        assert!(matches!(o.open_body(&offer.id, None), Err(PeerErr::Io)));
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_caller_has_at_most_four_pulls_at_once() {
        let st = state("offers-cap");
        let o = Offers::open(&st, "p", ME).unwrap();
        let (a, b) = (PeerKey([1; 32]), PeerKey([2; 32]));
        let slots: Vec<PullSlot> = (0..PULLS_PER_CALLER)
            .map(|_| o.pull_slot(&a).unwrap())
            .collect();
        assert!(o.pull_slot(&a).is_none());
        let other = o.pull_slot(&b).unwrap();
        drop(slots.into_iter().next());
        assert!(o.pull_slot(&a).is_some());
        drop(other);
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn temp_offers_end_with_the_node_and_project_ones_come_back() {
        let st = state("offers-life");
        let src = st.join("f");
        fs::write(&src, b"kept across runs").unwrap();
        let o = Offers::open(&st, "p", ME).unwrap();
        let t = o.publish(&src, name("t"), Scope::Temp, None).unwrap();
        let p = o.publish(&src, name("p"), Scope::Project, None).unwrap();
        let temp_copy = o.temp_dir().join(t.id.to_hex());
        assert!(temp_copy.exists());
        o.shutdown().unwrap();
        assert!(!temp_copy.exists() && !o.temp_dir().exists());
        let again = Offers::open(&st, "p", ME).unwrap();
        assert_eq!(again.list(), vec![p.clone()]);
        assert!(again.open_body(&p.id, None).is_ok());
        let foreign = Offers::open(&st, "p", [8; 32]).unwrap();
        assert!(
            foreign.list().is_empty(),
            "another identity's offers were served"
        );
        again.shutdown().unwrap();
        foreign.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_crashed_nodes_temp_offers_are_swept_at_the_next_start() {
        let st = state("offers-crash");
        let first = Offers::open(&st, "p", ME).unwrap();
        let temp_root = first.temp_dir().parent().unwrap().to_path_buf();
        first.shutdown().unwrap();
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
            .args(if cfg!(windows) {
                &["/C", "exit"][..]
            } else {
                &[][..]
            })
            .spawn()
            .unwrap();
        let dead = child.id();
        child.wait().unwrap();
        // what a node killed mid-run leaves: no lock held, its owner pid gone, a temp copy inside
        let node = temp_root.join("0123456789abcdef");
        private::create_new_dir(&node).unwrap();
        let owner = format!("pid {dead}\nstarted 1\n");
        write_private(&node, crate::peer::tmp::OWNER_FILE, owner.as_bytes()).unwrap();
        fs::write(node.join(ObjId([3; 16]).to_hex()), b"temp copy").unwrap();
        let next = Offers::open(&st, "p", ME).unwrap();
        assert!(!node.exists(), "the dead node's temp offers survived");
        assert!(next.list().is_empty());
        next.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn expired_offers_disappear() {
        let st = state("offers-expiry");
        let src = st.join("f");
        fs::write(&src, b"brief").unwrap();
        let o = Offers::open(&st, "p", ME).unwrap();
        let x = o
            .publish(&src, name("x"), Scope::Project, Some(Duration::ZERO))
            .unwrap();
        assert!(o.list().is_empty());
        assert!(!o.dir().join(x.id.to_hex()).exists());
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    fn pull_fixture(tag: &str, size: usize) -> (PathBuf, Offers, Offer, Vec<u8>) {
        let st = state(tag);
        let o = Offers::open(&st, "p", ME).unwrap();
        let src = st.join("src");
        let data = content(size, 9);
        fs::write(&src, &data).unwrap();
        let offer = o
            .publish(&src, name("data.bin"), Scope::Temp, None)
            .unwrap();
        (st, o, offer, data)
    }

    fn dest(st: &Path) -> PathBuf {
        let d = st.join("dest");
        fs::create_dir(&d).unwrap();
        d
    }

    #[test]
    fn a_pull_lands_verified_and_refuses_an_existing_file() {
        let (st, o, offer, data) = pull_fixture("pull-basic", 100_000);
        let d = dest(&st);
        let src = Direct::new(&o);
        let got = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap();
        assert_eq!(got, d.join("data.bin"));
        assert_eq!(fs::read(&got).unwrap(), data);
        assert!(!d.join(part_name(&offer.id)).exists());
        let e = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        fs::write(&got, b"old").unwrap();
        pull_into(&d, "data.bin", Existing::Replace, &offer, &src).unwrap();
        assert_eq!(fs::read(&got).unwrap(), data);
        let n = pull_into(&d, "data.bin", Existing::Number, &offer, &src).unwrap();
        assert_eq!(n, d.join("data (1).bin"));
        assert_eq!(fs::read(&n).unwrap(), data);
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_hash_mismatch_deletes_the_partial_file() {
        let (st, o, offer, _) = pull_fixture("pull-mismatch", 70_000);
        let d = dest(&st);
        let mut src = Direct::new(&o);
        src.corrupt = Some(12_345);
        let e = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(!d.join("data.bin").exists());
        assert!(!d.join(part_name(&offer.id)).exists());
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_large_pull_resumes_after_truncation_and_a_dropped_link() {
        let size = RANGE_FILE_MIN as usize + 3 * RANGE_UNIT as usize / 2;
        let (st, o, offer, data) = pull_fixture("pull-resume", size);
        let d = dest(&st);
        let mut src = Direct::new(&o);
        src.fail_after = Some(5);
        let e = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        let part = d.join(part_name(&offer.id));
        let have = fs::metadata(&part).unwrap().len();
        assert_eq!(have, 5 * u64::from(RANGE_UNIT));
        // a torn tail: the partial file is cut short of a range boundary
        let f = OpenOptions::new().write(true).open(&part).unwrap();
        f.set_len(have - 1000).unwrap();
        drop(f);
        let src = Direct::new(&o);
        let got = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap();
        let fetched = src.fetches.load(Ordering::SeqCst);
        let total = size.div_ceil(RANGE_UNIT as usize);
        assert!(
            fetched < total,
            "{fetched} fetches for {total} ranges: nothing was resumed"
        );
        assert_eq!(fs::read(&got).unwrap(), data);
        assert!(!part.exists());
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    // a source whose bodies count as in flight from their fetch until they are dropped, and are slow to start
    struct Window<'a> {
        inner: Direct<'a>,
        open: Arc<AtomicUsize>,
        max: Arc<AtomicUsize>,
    }

    struct Counted {
        body: Box<dyn Read + Send>,
        open: Arc<AtomicUsize>,
        max: Arc<AtomicUsize>,
    }

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // none ends before as many as there are to be were asked for
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while self.max.load(Ordering::SeqCst) <= PULL_AHEAD && std::time::Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.body.read(buf)
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.open.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl PullSource for Window<'_> {
        fn stat(&self, id: ObjId) -> io::Result<Offer> {
            self.inner.stat(id)
        }

        fn fetch(&self, id: ObjId, range: Option<(u64, u32)>) -> io::Result<Box<dyn Read + Send>> {
            let body = self.inner.fetch(id, range)?;
            let now = self.open.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(now, Ordering::SeqCst);
            Ok(Box::new(Counted {
                body,
                open: self.open.clone(),
                max: self.max.clone(),
            }))
        }
    }

    // a source that holds the serving node's pull slot for each body until it is dropped, and is busy past the cap
    struct Slotted<'a> {
        inner: Direct<'a>,
        caller: PeerKey,
        busy: AtomicUsize,
        // fetches refused as busy before any slot is looked at
        refuse_first: usize,
    }

    struct SlotBody {
        body: Box<dyn Read + Send>,
        _slot: PullSlot,
        started: bool,
    }

    impl Read for SlotBody {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.started {
                self.started = true;
                std::thread::sleep(Duration::from_millis(10));
            }
            self.body.read(buf)
        }
    }

    impl PullSource for Slotted<'_> {
        fn stat(&self, id: ObjId) -> io::Result<Offer> {
            self.inner.stat(id)
        }

        fn fetch(&self, id: ObjId, range: Option<(u64, u32)>) -> io::Result<Box<dyn Read + Send>> {
            let busy = || {
                self.busy.fetch_add(1, Ordering::SeqCst);
                io::Error::new(io::ErrorKind::ResourceBusy, "the target is busy")
            };
            if self.busy.load(Ordering::SeqCst) < self.refuse_first {
                return Err(busy());
            }
            let slot = self.inner.from.pull_slot(&self.caller).ok_or_else(busy)?;
            Ok(Box::new(SlotBody {
                body: self.inner.fetch(id, range)?,
                _slot: slot,
                started: false,
            }))
        }
    }

    #[test]
    fn two_ranged_pulls_of_one_caller_at_once_both_complete() {
        let size = RANGE_FILE_MIN as usize + 2 * RANGE_UNIT as usize + 3;
        let (st, o, offer, data) = pull_fixture("pull-two", size);
        let src = Slotted {
            inner: Direct::new(&o),
            caller: PeerKey([4; 32]),
            busy: AtomicUsize::new(0),
            refuse_first: 0,
        };
        let (d1, d2) = (st.join("one"), st.join("two"));
        fs::create_dir(&d1).unwrap();
        fs::create_dir(&d2).unwrap();
        let (r1, r2) = std::thread::scope(|s| {
            let a = s.spawn(|| pull_into(&d1, "data.bin", Existing::Refuse, &offer, &src));
            let b = s.spawn(|| pull_into(&d2, "data.bin", Existing::Refuse, &offer, &src));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_eq!(fs::read(r1.unwrap()).unwrap(), data);
        assert_eq!(fs::read(r2.unwrap()).unwrap(), data);
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_busy_range_is_asked_again_and_a_source_busy_for_too_long_ends_the_pull() {
        let size = RANGE_FILE_MIN as usize + 5;
        let (st, o, offer, data) = pull_fixture("pull-busy", size);
        let d = dest(&st);
        let src = Slotted {
            inner: Direct::new(&o),
            caller: PeerKey([5; 32]),
            busy: AtomicUsize::new(0),
            refuse_first: 3,
        };
        let got = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap();
        assert_eq!(fs::read(&got).unwrap(), data);
        assert!(src.busy.load(Ordering::SeqCst) >= 3);

        let src = Slotted {
            inner: Direct::new(&o),
            caller: PeerKey([6; 32]),
            busy: AtomicUsize::new(0),
            refuse_first: usize::MAX,
        };
        let t0 = std::time::Instant::now();
        let e = pull_into(&d, "again.bin", Existing::Refuse, &offer, &src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        assert!(t0.elapsed() >= BUSY_WAIT && t0.elapsed() < BUSY_WAIT * 3);
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_large_pull_keeps_a_bounded_window_of_ranges_in_flight_and_writes_them_in_order() {
        let size = RANGE_FILE_MIN as usize + 3 * RANGE_UNIT as usize + 17;
        let (st, o, offer, data) = pull_fixture("pull-window", size);
        let d = dest(&st);
        let src = Window {
            inner: Direct::new(&o),
            open: Arc::new(AtomicUsize::new(0)),
            max: Arc::new(AtomicUsize::new(0)),
        };
        let got = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap();
        assert_eq!(fs::read(&got).unwrap(), data);
        assert_eq!(
            src.inner.fetches.load(Ordering::SeqCst),
            size.div_ceil(RANGE_UNIT as usize),
            "each range is asked for once"
        );
        assert_eq!(
            src.max.load(Ordering::SeqCst),
            1 + PULL_AHEAD,
            "the one being written and the ones asked for ahead of it"
        );
        assert_eq!(src.open.load(Ordering::SeqCst), 0);
        const { assert!(PULL_AHEAD < PULLS_PER_CALLER) };
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_destination_is_replaced_never_followed() {
        let (st, o, offer, data) = pull_fixture("pull-link", 5_000);
        let d = dest(&st);
        let victim = st.join("victim");
        fs::write(&victim, b"must survive").unwrap();
        std::os::unix::fs::symlink(&victim, d.join("data.bin")).unwrap();
        let src = Direct::new(&o);
        let e = pull_into(&d, "data.bin", Existing::Refuse, &offer, &src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        pull_into(&d, "data.bin", Existing::Replace, &offer, &src).unwrap();
        assert!(
            !fs::symlink_metadata(d.join("data.bin"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(d.join("data.bin")).unwrap(), data);
        assert_eq!(fs::read(&victim).unwrap(), b"must survive");
        // a link planted at the part name is removed, not written through
        std::os::unix::fs::symlink(&victim, d.join(part_name(&offer.id))).unwrap();
        pull_into(&d, "again.bin", Existing::Refuse, &offer, &src).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"must survive");
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_node_beside_a_live_one_leaves_unfinished_publishes_alone_and_reaps_stray_copies() {
        let st = state("offers-beside");
        let first = Offers::open(&st, "p", ME).unwrap();
        // the other node's publishes in flight: a copy still staged, and a meta whose copy is not renamed yet
        let staged = first
            .dir()
            .join(format!("{PUB_PREFIX}{}", ObjId([5; 16]).to_hex()));
        fs::write(&staged, b"being hashed").unwrap();
        let meta = meta_path(&first.dir().join(ObjId([6; 16]).to_hex()));
        fs::write(&meta, b"{}").unwrap();
        // a copy with no meta is never a publish in flight
        let stray = first.dir().join(ObjId([7; 16]).to_hex());
        fs::write(&stray, b"left by a crash").unwrap();
        let second = Offers::open(&st, "p", ME).unwrap();
        assert!(staged.exists(), "a live node's staged publish was deleted");
        assert!(meta.exists(), "a live node's publish was deleted");
        assert!(!stray.exists(), "a copy without a meta stayed");
        first.shutdown().unwrap();
        second.shutdown().unwrap();
        let alone = Offers::open(&st, "p", ME).unwrap();
        assert!(
            !staged.exists() && !meta.exists(),
            "leftovers with no node running stayed"
        );
        alone.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_publish_names_its_copy_only_after_its_meta_and_leaves_nothing_staged() {
        let st = state("offers-staged");
        let o = Offers::open(&st, "p", ME).unwrap();
        let src = st.join("f");
        fs::write(&src, b"published").unwrap();
        let offer = o.publish(&src, name("f"), Scope::Project, None).unwrap();
        let names: Vec<String> = fs::read_dir(o.dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with(PUB_PREFIX)),
            "{names:?}"
        );
        assert!(o.dir().join(offer.id.to_hex()).exists());
        assert!(meta_path(&o.dir().join(offer.id.to_hex())).exists());
        // a node started beside this one keeps the finished publish
        let other = Offers::open(&st, "p", ME).unwrap();
        assert_eq!(other.list(), vec![offer]);
        o.shutdown().unwrap();
        other.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_failed_pull_into_a_fresh_temp_directory_leaves_no_part_behind() {
        let size = RANGE_FILE_MIN as usize + 3 * RANGE_UNIT as usize / 2;
        let (st, o, offer, _) = pull_fixture("pull-fresh", size);
        let d = dest(&st);
        let mut src = Direct::new(&o);
        src.fail_after = Some(3);
        let e = pull_fresh(&d, "data.bin", &offer, &src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
        o.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn the_temp_tree_sweep_drops_day_old_pulls_then_the_oldest_past_the_cap() {
        let st = state("temp-sweep");
        let node = st.join("node");
        fs::create_dir(&node).unwrap();
        fs::write(node.join("owner"), b"pid 1").unwrap();
        let pull = |n: &str, bytes: usize| {
            let d = node.join(n);
            fs::create_dir(&d).unwrap();
            fs::write(d.join("f.bin"), vec![1u8; bytes]).unwrap();
            d
        };
        let (a, b, c) = (pull("a", 100), pull("b", 300), pull("c", 300));
        let now = SystemTime::now();
        let hour = Duration::from_secs(3600);
        // nothing is old and the tree is under its cap
        assert_eq!(sweep_temp_with(&node, now, hour, 1000), 0);
        // seen from two hours later, every pull is old
        assert_eq!(sweep_temp_with(&node, now + 2 * hour, hour, 1000), 3);
        assert!(!a.exists() && !b.exists() && !c.exists());
        assert!(node.join("owner").exists());
        let (a, b, c) = (pull("a", 300), pull("b", 300), pull("c", 300));
        // over the cap, but everything was written just now: a pull may still be running
        assert_eq!(sweep_temp_with(&node, now, hour * 24, 500), 0);
        // later, still under the age limit: the least recently written go until the tree fits
        let later = now + TEMP_BUSY + Duration::from_secs(1);
        let gone = sweep_temp_with(&node, later, hour * 24, 500);
        assert_eq!(gone, 2);
        let left = [&a, &b, &c].iter().filter(|p| p.exists()).count();
        assert_eq!(left, 1);
        fs::remove_dir_all(&st).unwrap();
    }

    fn aged_store(st: &Path, project: &str, t: Transport, days: u64) -> PathBuf {
        let dir = private_dirs(st, &[SHARED_DIR, project]).unwrap();
        stamp_store(&dir, t, now_unix() - days * 24 * 3600).unwrap();
        fs::write(dir.join("keep.txt"), b"data").unwrap();
        dir
    }

    #[test]
    fn idle_lan_and_relay_stores_are_swept_and_everything_else_stays() {
        let st = state("offers-sweep");
        let old_relay = aged_store(&st, "relay-old", Transport::Relay, 3);
        let new_relay = aged_store(&st, "relay-new", Transport::Relay, 0);
        let new_lan = aged_store(&st, "lan-new", Transport::Lan, 10);
        let old_lan = aged_store(&st, "lan-old", Transport::Lan, 31);
        let cloud = aged_store(&st, "cloud-old", Transport::Cloud, 400);
        let unmarked = private_dirs(&st, &[SHARED_DIR, "unmarked"]).unwrap();
        let held = Offers::open(&st, "relay-held", ME).unwrap();
        stamp_store(held.dir(), Transport::Relay, now_unix() - 5 * 24 * 3600).unwrap();
        claim_store(&st, "mine", Transport::Relay).unwrap();
        for gone in [&old_relay, &old_lan] {
            assert!(!gone.exists(), "{} was not swept", gone.display());
        }
        for kept in [&new_relay, &new_lan, &cloud, &unmarked, held.dir()] {
            assert!(kept.exists(), "{} was swept", kept.display());
        }
        let mine = st.join(SHARED_DIR).join("mine");
        assert_eq!(store_state(&mine).map(|(t, _)| t), Some(Transport::Relay));
        // ending a node counts as use, so its store is not idle yet
        held.shutdown().unwrap();
        claim_store(&st, "mine", Transport::Relay).unwrap();
        assert!(held.dir().exists());
        stamp_store(held.dir(), Transport::Relay, now_unix() - 5 * 24 * 3600).unwrap();
        claim_store(&st, "mine", Transport::Relay).unwrap();
        assert!(!held.dir().exists(), "an idle store with no node stayed");
        assert!(cloud.exists() && unmarked.exists());
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_lan_store_that_no_node_claimed_goes_and_other_unmarked_ones_stay() {
        let st = state("offers-unclaimed");
        let root = private_dirs(&st, &[SHARED_DIR]).unwrap();
        let old_lan = private_dirs(&root, &["lan-0123456789abcdef"]).unwrap();
        let other = private_dirs(&root, &["0123456789abcdef"]).unwrap();
        claim_store(&st, "mine", Transport::Lan).unwrap();
        assert!(!old_lan.exists(), "an unclaimed lan store stayed");
        assert!(other.exists());
        fs::remove_dir_all(&st).unwrap();
    }
}
