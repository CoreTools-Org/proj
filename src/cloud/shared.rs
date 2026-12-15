// cloud shared storage of one project: everything is sealed on this machine before it leaves, and the keeper
// hands the project key to every roster machine this one has approved
use crate::cloud::api::{
    Api, FkWrapPost, KeysPost, KeysSaved, MissingKey, NewSharedObject, PartAck, SharedAccount,
    SharedBody, SharedCreated, SharedError, SharedKeys, SharedList, SharedObject, SharedPatch,
    SharedSettings, SharedWrap, WrapPost,
};
use crate::crypto::{
    approvals::{Approvals, EpochMarks, Mark, Standing, project_token, storable_name},
    shared::{
        BATCH, CHUNK, ContentReader, ContentWriter, FileKey, MAX_PLAIN, Meta, PREFIX_LEN,
        ProjectKey, Summary, ciphertext_len, content_prefix, fk_wrap_epoch, new_obj_id, obj_hex,
        open_meta, parse_obj_hex, rewrap_file_key, rotate, seal_meta, unwrap_file_key, unwrap_key,
        wrap_file_key, wrap_header, wrap_key,
    },
    trust::{Identity, PeerKey, PublicKeys, ensure_private_dir, hex, now_unix},
};
use crate::peer::offers::file_name_on;
use crate::proto::{
    Name,
    peer::{ObjId, Offer, Scope},
};
use crate::sys::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{AtFlags, Errno, Mode, OFlags},
    lock,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use crossbeam_channel::{Receiver, Sender, bounded};
use rayon::prelude::*;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    fs::{self, File},
    io::{self, BufReader, BufWriter, IsTerminal, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

// the server's limit on one object, ciphertext included
pub const OBJECT_MAX: u64 = 4 << 30;
// the part size the server uses when an answer that named it was lost
const PART_SIZE: u64 = 8 << 20;
// a part is held in memory while it is sent; anything larger is refused
const PART_MAX: u64 = 64 << 20;
const PARTS_IN_FLIGHT: usize = 4;
const TRIES: u32 = 6;
// an upload that failed for a passing reason is resumed after a wait that starts at the first and doubles to the
// longest; it is given up once the waits since its last progress add up to the budget
const RESUME_FIRST: Duration = Duration::from_secs(1);
const RESUME_LONGEST: Duration = Duration::from_secs(30);
const RESUME_BUDGET: Duration = Duration::from_secs(15 * 60);
// backoff steps announced on a terminal before the retrying goes on quietly
const RESUME_ANNOUNCED: u32 = 6;
// a failed rotation is tried again after a wait that starts at the first and doubles to the longest, which is the
// server's own rotation limit
const ROTATE_RETRY_FIRST: Duration = Duration::from_secs(5);
const ROTATE_RETRY_LONGEST: Duration = Duration::from_secs(600);
const RANGE_LEN: u64 = 16 << 20;
// ranges of a download fetched while an earlier one is read
const RANGES_AHEAD: usize = 2;
const COPY_BUF: usize = 1 << 20;
const WRAPS_PER_POST: usize = 512;
const FK_WRAPS_PER_POST: usize = 1000;
// key rounds one tick may take: create or rotate, then repair
const KEEPER_ROUNDS: usize = 4;
// a machine handed a key stores its own wrap of it, so the key outlives the machine that handed it over
const SELF_WRAP_EVERY: Duration = Duration::from_secs(30 * 60);

// the shared routes, so the client logic runs the same against the real api and a test double
pub trait SharedStore: Send + Sync {
    fn list(&self, project: &str) -> Result<SharedList, SharedError>;
    fn create(&self, project: &str, body: &NewSharedObject) -> Result<SharedCreated, SharedError>;
    fn put_part(
        &self,
        project: &str,
        obj: &str,
        n: u32,
        data: &[u8],
    ) -> Result<PartAck, SharedError>;
    fn complete(
        &self,
        project: &str,
        obj: &str,
        content_hash: &str,
    ) -> Result<SharedObject, SharedError>;
    fn body(
        &self,
        project: &str,
        obj: &str,
        range: Option<(u64, u64)>,
    ) -> Result<SharedBody, SharedError>;
    fn update(
        &self,
        project: &str,
        obj: &str,
        patch: &SharedPatch,
    ) -> Result<SharedObject, SharedError>;
    fn delete(&self, project: &str, obj: &str) -> Result<(), SharedError>;
    fn keys(&self, project: &str) -> Result<SharedKeys, SharedError>;
    fn save_keys(&self, project: &str, body: &KeysPost) -> Result<KeysSaved, SharedError>;
    fn settings(&self, project: &str) -> Result<SharedSettings, SharedError>;
    fn set_retention(&self, project: &str, retention: &str) -> Result<String, SharedError>;
    // the server's host, which scopes approvals and epoch marks
    fn server(&self) -> String;
}

impl SharedStore for Api {
    fn server(&self) -> String {
        crate::cloud::session::url_host(self.base()).to_owned()
    }

    fn list(&self, project: &str) -> Result<SharedList, SharedError> {
        self.shared_list(project)
    }

    fn create(&self, project: &str, body: &NewSharedObject) -> Result<SharedCreated, SharedError> {
        self.shared_create(project, body)
    }

    fn put_part(
        &self,
        project: &str,
        obj: &str,
        n: u32,
        data: &[u8],
    ) -> Result<PartAck, SharedError> {
        self.shared_put_part(project, obj, n, data)
    }

    fn complete(
        &self,
        project: &str,
        obj: &str,
        content_hash: &str,
    ) -> Result<SharedObject, SharedError> {
        self.shared_complete(project, obj, content_hash)
    }

    fn body(
        &self,
        project: &str,
        obj: &str,
        range: Option<(u64, u64)>,
    ) -> Result<SharedBody, SharedError> {
        self.shared_body(project, obj, range)
    }

    fn update(
        &self,
        project: &str,
        obj: &str,
        patch: &SharedPatch,
    ) -> Result<SharedObject, SharedError> {
        self.shared_update(project, obj, patch)
    }

    fn delete(&self, project: &str, obj: &str) -> Result<(), SharedError> {
        self.shared_delete(project, obj)
    }

    fn keys(&self, project: &str) -> Result<SharedKeys, SharedError> {
        self.shared_keys(project)
    }

    fn save_keys(&self, project: &str, body: &KeysPost) -> Result<KeysSaved, SharedError> {
        self.shared_save_keys(project, body)
    }

    fn settings(&self, project: &str) -> Result<SharedSettings, SharedError> {
        self.shared_settings(project)
    }

    fn set_retention(&self, project: &str, retention: &str) -> Result<String, SharedError> {
        self.shared_set_retention(project, retention)
    }
}

#[derive(Debug)]
pub enum Error {
    Api(SharedError),
    // this machine holds no key for the epoch yet; an approved machine that has it adds one
    NoKey { epoch: u32 },
    NoMatch(String),
    Ambiguous(String, Vec<String>),
    Locked { id: String, lock: Lock },
    NotReady(String),
    Exists(PathBuf),
    BadName(String),
    TooLarge(u64),
    Integrity(String),
    // the object was stored, but the lifetime asked for was refused
    KeepRefused { id: String, cause: Box<Error> },
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api(e) => e.fmt(f),
            Error::NoKey { epoch } => write!(
                f,
                "this machine has no shared key for epoch {epoch} yet; it arrives once a machine that has it and approved this one runs proj"
            ),
            Error::NoMatch(s) => write!(f, "no shared file matches '{s}' (see `proj shared ls`)"),
            Error::Ambiguous(s, all) => {
                write!(f, "'{s}' matches several shared files: {}", all.join(", "))
            }
            Error::Locked { id, lock } => match lock {
                Lock::NoKey { epoch } => write!(
                    f,
                    "shared file {id} is locked: this machine has no key for epoch {epoch} yet"
                ),
                Lock::Damaged => write!(
                    f,
                    "shared file {id} does not open with the project key; it is damaged or was not made for this project"
                ),
            },
            Error::NotReady(s) => write!(f, "shared file '{s}' is still being uploaded"),
            Error::Exists(p) => write!(f, "{} exists; pass --force to replace it", p.display()),
            Error::BadName(n) => write!(f, "'{n}' cannot be used as a local file name"),
            Error::TooLarge(n) => write!(
                f,
                "a shared file holds at most {} bytes once encrypted; this one needs {n}",
                OBJECT_MAX
            ),
            Error::Integrity(m) => write!(f, "shared file failed verification: {m}"),
            Error::KeepRefused { id, cause } => {
                write!(
                    f,
                    "uploaded as {id}, but its lifetime was not changed: {cause}"
                )
            }
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<SharedError> for Error {
    fn from(e: SharedError) -> Self {
        Error::Api(e)
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<Errno> for Error {
    fn from(e: Errno) -> Self {
        Error::Io(e.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lock {
    NoKey { epoch: u32 },
    Damaged,
}

#[derive(Clone, Debug)]
pub enum Content {
    Open(Meta),
    Locked(Lock),
}

// one object as this machine sees it: decrypted meta when it holds the key, locked otherwise
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub obj: [u8; 16],
    pub scope: Scope,
    pub ready: bool,
    // ciphertext bytes
    pub size: u64,
    pub epoch: u32,
    pub content_hash: Option<[u8; 32]>,
    pub created_at: String,
    pub expires_at: Option<u64>,
    pub publisher_key: Option<PeerKey>,
    pub publisher_name: Option<String>,
    pub mine: bool,
    pub content: Content,
    fk: Option<Arc<FileKey>>,
}

impl Entry {
    pub fn name(&self) -> Option<&str> {
        match &self.content {
            Content::Open(m) => Some(m.name.as_str()),
            Content::Locked(_) => None,
        }
    }

    pub fn offer(&self) -> Option<Offer> {
        match &self.content {
            Content::Open(m) => Some(offer_of(&self.obj, m, self.scope, self.expires_at)),
            Content::Locked(_) => None,
        }
    }

    fn label(&self) -> String {
        match self.name() {
            Some(n) => format!("{n} ({})", &self.id[..8]),
            None => self.id.clone(),
        }
    }
}

fn offer_of(obj: &[u8; 16], m: &Meta, scope: Scope, expires: Option<u64>) -> Offer {
    Offer {
        id: ObjId(*obj),
        name: m.name.clone(),
        size: m.plain_size,
        hash: m.blake3_plain,
        scope,
        created: m.created,
        expires,
        publisher: m.publisher,
    }
}

// what an uploaded object's lifetime becomes, on top of the project retention
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Retention,
    Forever,
    Until(u64),
}

impl Keep {
    fn patch(self) -> Option<SharedPatch> {
        let expires_at = match self {
            Keep::Retention => return None,
            Keep::Forever => None,
            Keep::Until(t) => Some(rfc3339(t)),
        };
        Some(SharedPatch {
            scope: None,
            expires_at: Some(expires_at),
        })
    }
}

// where a download lands: into a directory under the file's shared name, or at an exact path
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dest {
    Into(PathBuf),
    At(PathBuf),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub retention: String,
    pub objects: u64,
    pub bytes: u64,
    pub ready_objects: u64,
    pub ready_bytes: u64,
    pub temp_objects: u64,
    pub object_max: u64,
    pub objects_max: u64,
    pub writable: bool,
    pub account: Option<SharedAccount>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapperStanding {
    Unknown,
    Denied,
    // approved, yet its wrap did not open
    Approved,
    Malformed,
}

// a wrap addressed to this machine that it did not trust or could not open
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedWrap {
    pub epoch: u32,
    pub wrapper: Option<PeerKey>,
    pub standing: WrapperStanding,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct KeyStatus {
    pub epoch: Option<u32>,
    pub rotate: bool,
    // this machine holds the key of the latest epoch
    pub held: bool,
    pub missing: Vec<MissingKey>,
    pub refused: Vec<RefusedWrap>,
    // the highest epoch this machine ever held here, and since when
    pub mark: Option<Mark>,
    // set to that epoch when the server names an older one, or none: nothing is sealed or rotated then
    pub behind: Option<u32>,
    // epochs whose key this machine holds only through another machine's wrap
    pub foreign: Vec<u32>,
}

#[derive(Default)]
struct Ring {
    keys: BTreeMap<u32, Arc<ProjectKey>>,
    // never lower than an epoch this machine held
    epoch: Option<u32>,
    rotate: bool,
    behind: bool,
    fetched: bool,
}

enum Trusted {
    Yes(PublicKeys),
    Denied,
    Unknown,
}

pub type Pause = Arc<dyn Fn(Duration) + Send + Sync>;
pub type Notice = Arc<dyn Fn(&str) + Send + Sync>;

// one line over whatever the command is drawing, and only where a person is watching
fn stderr_notice(line: &str) {
    if io::stderr().is_terminal() {
        eprintln!("\r\x1b[2K{line}");
    }
}

pub struct Shared {
    store: Arc<dyn SharedStore>,
    project: String,
    identity: Arc<Identity>,
    // read for this project only: an approval anywhere else hands out no key and opens no wrap
    approvals: Arc<Approvals>,
    // the project's token for the epoch marks, the same scope the approvals are read in
    scope: String,
    marks: EpochMarks,
    spool: PathBuf,
    ring: Mutex<Ring>,
    pause: Pause,
    notice: Notice,
    range_len: u64,
}

fn decode(what: &str) -> Error {
    Error::Api(SharedError::Decode(format!(
        "the server sent a malformed {what}"
    )))
}

fn scope_of(s: &str) -> Result<Scope, Error> {
    match s {
        "temp" => Ok(Scope::Temp),
        "project" => Ok(Scope::Project),
        _ => Err(decode("object scope")),
    }
}

pub fn scope_word(s: Scope) -> &'static str {
    match s {
        Scope::Temp => "temp",
        Scope::Project => "project",
    }
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
        *o = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(out)
}

fn expiry(at: Option<&str>) -> Option<u64> {
    at.and_then(crate::tui::views::common::parse_rfc3339)
}

// the owner's local recovery after the server lost its newest key epochs: the mark this machine holds and the
// latest epoch the server names now
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpochReset {
    pub mark: u32,
    pub server: Option<u32>,
}

#[derive(Debug)]
pub enum ResetError {
    NotOwner,
    NoMark,
    NotBelow { mark: u32, server: Option<u32> },
    Failed(Error),
    // the mark was lowered but the audit line could not be written
    Unlogged(io::Error),
}

impl fmt::Display for ResetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResetError::NotOwner => f.write_str("only the project's owner can reset the epoch mark"),
            ResetError::NoMark => f.write_str(
                "this machine holds no shared key mark for the project, so there is nothing to reset",
            ),
            ResetError::NotBelow { mark, server } => write!(
                f,
                "the server's latest epoch ({}) is not below this machine's mark ({mark}); nothing to reset",
                server.map_or_else(|| "none".to_owned(), |e| e.to_string())
            ),
            ResetError::Failed(e) => e.fmt(f),
            ResetError::Unlogged(e) => write!(
                f,
                "the mark was lowered, but the audit line in {RESET_AUDIT_FILE} could not be written: {e}"
            ),
        }
    }
}

impl std::error::Error for ResetError {}

pub const RESET_AUDIT_FILE: &str = "shared.jsonl";

#[derive(Serialize)]
struct EpochResetLine<'a> {
    ts_ms: u64,
    kind: &'static str,
    server: String,
    project: &'a str,
    name: &'a str,
    from: u32,
    to: Option<u32>,
}

// one private append-only json line under the audit directory the exec audit uses
fn append_audit_line(dir: &Path, name: &str, entry: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(entry).map_err(io::Error::other)?;
    line.push(b'\n');
    crate::sys::private::ensure_dir(dir)?;
    let path = dir.join(name);
    match crate::sys::private::open(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => match crate::sys::private::create(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                crate::sys::private::open(&path)?;
            }
            Err(e) => return Err(e),
        },
        Err(e) => return Err(e),
    }
    let mut o = fs::OpenOptions::new();
    o.append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
    o.open(&path)?.write_all(&line)
}

fn rolled_back(named: Option<u32>, mark: u32) -> String {
    let named = named.map_or_else(
        || "no shared key epoch".to_owned(),
        |e| format!("epoch {e}"),
    );
    format!(
        "the server names {named}, but this machine already held epoch {mark} of this project's key; \
         nothing is sealed or rotated until the server names epoch {mark} or later again"
    )
}

fn backoff(tries: u32, hint: Duration) -> Duration {
    let grown = Duration::from_millis(250u64 << tries.min(6));
    hint.max(grown).min(Duration::from_secs(30))
}

// a file name this machine can create without it meaning anything but one plain entry in the directory
fn local_name_ok(name: &str) -> bool {
    file_name_on(name, cfg!(windows)).is_ok()
}

// "YYYY-MM-DDTHH:MM:SSZ" of a unix time
pub fn rfc3339(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

// exact object id, exact name, then a unique prefix of a name or of an id (at least 4 hex digits)
pub fn resolve<'a>(entries: &'a [Entry], spec: &str) -> Result<&'a Entry, Error> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(Error::NoMatch(spec.to_owned()));
    }
    if let Some(e) = entries.iter().find(|e| e.id == spec) {
        return Ok(e);
    }
    let pick = |hits: Vec<&'a Entry>| -> Result<Option<&'a Entry>, Error> {
        match hits.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            many => Err(Error::Ambiguous(
                spec.to_owned(),
                many.iter().map(|e| e.label()).collect(),
            )),
        }
    };
    if let Some(e) = pick(entries.iter().filter(|e| e.name() == Some(spec)).collect())? {
        return Ok(e);
    }
    let hexy = spec.len() >= 4 && spec.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let hits = entries
        .iter()
        .filter(|e| {
            e.name().is_some_and(|n| n.starts_with(spec)) || (hexy && e.id.starts_with(spec))
        })
        .collect();
    pick(hits)?.ok_or_else(|| Error::NoMatch(spec.to_owned()))
}

// the encrypted copy of a file waiting in the spool; dropped with the upload
struct Spool(PathBuf);

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// where the parts of a prepared upload come from
enum Source {
    // sealed once into the spool, from a reader that cannot be read twice
    Spool(Spool),
    // sealed again from the file on each pass under one prefix; every chunk must still match the hash it had
    // when the meta was sealed before it is sealed, so the prefix never covers two different plaintexts
    File {
        file: File,
        prefix: [u8; PREFIX_LEN],
        chunks: Vec<[u8; 32]>,
    },
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the file changed while it was uploaded",
    )
}

// as many bytes as fit, short only at the end of the stream
fn fill(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

// a file's length, the blake3 of all of it and the blake3 of each chunk
type FileHashes = (u64, [u8; 32], Vec<[u8; 32]>);

// read once from the start
fn hash_chunks(mut f: &File) -> Result<FileHashes, Error> {
    f.seek(SeekFrom::Start(0))?;
    let mut buf = Zeroizing::new(vec![0u8; BATCH * CHUNK]);
    let (mut len, mut whole, mut chunks) = (0u64, blake3::Hasher::new(), Vec::new());
    loop {
        let n = fill(&mut f, &mut buf)?;
        len += n as u64;
        if len > MAX_PLAIN {
            return Err(Error::TooLarge(ciphertext_len(len).unwrap_or(u64::MAX)));
        }
        whole.update_rayon(&buf[..n]);
        chunks.extend(
            buf[..n]
                .par_chunks(CHUNK)
                .map(|c| *blake3::hash(c).as_bytes())
                .collect::<Vec<_>>(),
        );
        if n < buf.len() {
            return Ok((len, *whole.finalize().as_bytes(), chunks));
        }
    }
}

// the file again from its start into `w`, each chunk checked against `chunks` before it is written
fn feed_checked(mut f: &File, chunks: &[[u8; 32]], w: &mut impl Write) -> io::Result<()> {
    f.seek(SeekFrom::Start(0))?;
    let mut buf = Zeroizing::new(vec![0u8; BATCH * CHUNK]);
    let mut at = 0;
    loop {
        let n = fill(&mut f, &mut buf)?;
        let got = n.div_ceil(CHUNK);
        let same = chunks.get(at..at + got).is_some_and(|want| {
            buf[..n]
                .par_chunks(CHUNK)
                .zip(want)
                .all(|(c, h)| blake3::hash(c) == blake3::Hash::from_bytes(*h))
        });
        if !same {
            return Err(changed());
        }
        w.write_all(&buf[..n])?;
        at += got;
        if n < buf.len() {
            break;
        }
    }
    if at != chunks.len() {
        return Err(changed());
    }
    Ok(())
}

type Part = (u32, Vec<u8>);

// ciphertext cut into the server's parts; a part fills and goes to an uploader unless the server has it
struct Parts<'a> {
    tx: Sender<Part>,
    part: usize,
    buf: Vec<u8>,
    n: u32,
    done: &'a BTreeSet<u32>,
    stop: &'a AtomicBool,
}

impl Parts<'_> {
    fn emit(&mut self) -> io::Result<()> {
        let n = self.n;
        self.n += 1;
        if self.done.contains(&n) {
            self.buf.clear();
            return Ok(());
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("the upload stopped"));
        }
        let buf = std::mem::replace(&mut self.buf, Vec::with_capacity(self.part));
        self.tx
            .send((n, buf))
            .map_err(|_| io::Error::other("the upload stopped"))
    }

    // the last part, whatever its length
    fn close(mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.emit()
    }
}

impl Write for Parts<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            let k = rest.len().min(self.part - self.buf.len());
            self.buf.extend_from_slice(&rest[..k]);
            rest = &rest[k..];
            if self.buf.len() == self.part {
                self.emit()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// a sealed file ready to upload; `Shared::upload` may be called again with it to resume after a failure
pub struct Prepared {
    obj: [u8; 16],
    id: String,
    scope: Scope,
    epoch: u32,
    fk: FileKey,
    meta: Meta,
    sealed: String,
    fk_wrap: String,
    size: u64,
    // known once every byte was sealed: at prepare from the spool, after the first pass from a file
    content_hash: Option<[u8; 32]>,
    source: Source,
    part_size: Option<u64>,
    done: BTreeSet<u32>,
    created: bool,
    // a create went out and its answer never came, so the object may exist already
    create_sent: bool,
}

impl Prepared {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn ciphertext_len(&self) -> u64 {
        self.size
    }

    // parts the server acknowledged so far
    pub fn parts_done(&self) -> usize {
        self.done.len()
    }

    pub fn offer(&self) -> Offer {
        offer_of(&self.obj, &self.meta, self.scope, None)
    }

    // grows with every step the server has taken: the object created, each part acknowledged
    fn progress(&self) -> usize {
        self.done.len() + usize::from(self.created)
    }
}

// how long to wait before an upload that failed with `e` is resumed; None when resuming cannot help
fn resume_hint(e: &Error) -> Option<Duration> {
    match e {
        Error::Api(SharedError::Status { status, .. }) if *status >= 500 => {
            Some(Duration::from_secs(2))
        }
        Error::Api(a) => a.retry_after(),
        _ => None,
    }
}

// between three quarters of `d` and `d`, so uploads that failed together do not resume together
fn jittered(d: Duration, r: u8) -> Duration {
    d - (d / 4).mul_f64(f64::from(r) / 255.0)
}

fn random_byte() -> u8 {
    let mut b = [0u8; 1];
    match getrandom::fill(&mut b) {
        Ok(()) => b[0],
        Err(_) => 0,
    }
}

impl Shared {
    pub fn new(
        store: Arc<dyn SharedStore>,
        project: &str,
        identity: Arc<Identity>,
        approvals: Arc<Approvals>,
        spool: PathBuf,
    ) -> Self {
        let server = store.server();
        Self {
            store,
            project: project.to_owned(),
            identity,
            marks: EpochMarks::new(approvals.dir()),
            scope: project_token(&server, project),
            approvals: approvals.in_project(&server, project),
            spool,
            ring: Mutex::new(Ring::default()),
            pause: Arc::new(thread::sleep),
            notice: Arc::new(stderr_notice),
            range_len: RANGE_LEN,
        }
    }

    pub fn with_pause(mut self, pause: Pause) -> Self {
        self.pause = pause;
        self
    }

    pub fn with_notice(mut self, notice: Notice) -> Self {
        self.notice = notice;
        self
    }

    pub fn project(&self) -> &str {
        &self.project
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    fn retrying<T>(&self, mut f: impl FnMut() -> Result<T, SharedError>) -> Result<T, SharedError> {
        let mut tries = 0u32;
        loop {
            match f() {
                Err(e) => match e.retry_after() {
                    Some(hint) if tries + 1 < TRIES => {
                        tries += 1;
                        (self.pause)(backoff(tries, hint));
                    }
                    _ => return Err(e),
                },
                ok => return ok,
            }
        }
    }

    fn trusted(&self, key: &PeerKey) -> Trusted {
        if *key == self.identity.id() {
            return Trusted::Yes(self.identity.public.clone());
        }
        match self.approvals.standing(key) {
            Standing::Approved(a) if a.public.id() == *key => Trusted::Yes(a.public),
            Standing::Denied(_) => Trusted::Denied,
            Standing::Approved(_) | Standing::Unknown => Trusted::Unknown,
        }
    }

    // the wrapper's public keys come from this machine's approvals only, never from the wrap or the server
    fn open_wrap(&self, w: &SharedWrap) -> Result<ProjectKey, RefusedWrap> {
        let refuse = |wrapper, standing, reason: String| RefusedWrap {
            epoch: w.epoch,
            wrapper,
            standing,
            reason,
        };
        let Some(claimed) = PeerKey::from_b64(&w.wrapper_key_id) else {
            return Err(refuse(
                None,
                WrapperStanding::Malformed,
                format!(
                    "ignored a shared key wrap for epoch {}: its wrapper key id is malformed",
                    w.epoch
                ),
            ));
        };
        let fpr = claimed.fpr_hex();
        let raw = STANDARD.decode(w.wrap.trim()).unwrap_or_default();
        if wrap_header(&raw) != Some((w.epoch, claimed)) {
            return Err(refuse(
                Some(claimed),
                WrapperStanding::Malformed,
                format!(
                    "ignored a shared key wrap for epoch {} from {fpr}: it does not match its listing",
                    w.epoch
                ),
            ));
        }
        let public = match self.trusted(&claimed) {
            Trusted::Yes(p) => p,
            Trusted::Denied => {
                return Err(refuse(
                    Some(claimed),
                    WrapperStanding::Denied,
                    format!("ignored a shared key wrap from {fpr}: that machine is denied here"),
                ));
            }
            Trusted::Unknown => {
                return Err(refuse(
                    Some(claimed),
                    WrapperStanding::Unknown,
                    format!(
                        "ignored a shared key wrap from {fpr}: that machine is not approved here"
                    ),
                ));
            }
        };
        match unwrap_key(&self.identity, &public, &self.project, &raw) {
            Ok((e, k)) if e == w.epoch => Ok(k),
            _ => Err(refuse(
                Some(claimed),
                WrapperStanding::Approved,
                format!(
                    "a shared key wrap for epoch {} from {fpr} does not open",
                    w.epoch
                ),
            )),
        }
    }

    // fetches this machine's wraps and opens the ones from trusted wrappers; an epoch below the highest one this
    // machine held is a rollback by the server and is reported, never followed
    pub fn refresh_keys(&self) -> Result<KeyStatus, Error> {
        let view = self.retrying(|| self.store.keys(&self.project))?;
        let me = self.identity.id();
        let held: BTreeSet<u32> = lock(&self.ring).keys.keys().copied().collect();
        let mut refused = Vec::new();
        let mut fresh = Vec::new();
        for w in view.wraps.iter().filter(|w| !held.contains(&w.epoch)) {
            match self.open_wrap(w) {
                Ok(k) => fresh.push((w.epoch, Arc::new(k))),
                Err(r) => refused.push(r),
            }
        }
        let top = {
            let mut ring = lock(&self.ring);
            for (e, k) in fresh {
                ring.keys.entry(e).or_insert(k);
            }
            ring.keys.keys().next_back().copied()
        };
        let mark = match top {
            Some(e) => Some(self.marks.raise(&self.scope, e, now_unix())?),
            None => self.marks.get(&self.scope)?,
        };
        let behind = mark
            .filter(|m| view.epoch.is_none_or(|e| e < m.epoch))
            .map(|m| m.epoch);
        let mut ring = lock(&self.ring);
        let mut foreign: Vec<u32> = view
            .wraps
            .iter()
            .filter(|w| {
                PeerKey::from_b64(&w.wrapper_key_id) != Some(me) && ring.keys.contains_key(&w.epoch)
            })
            .map(|w| w.epoch)
            .collect();
        foreign.sort_unstable();
        foreign.dedup();
        refused.retain(|r| !ring.keys.contains_key(&r.epoch));
        ring.epoch = ring.epoch.max(view.epoch);
        ring.rotate = view.rotate;
        ring.behind = behind.is_some();
        ring.fetched = true;
        Ok(KeyStatus {
            epoch: view.epoch,
            rotate: view.rotate,
            held: view.epoch.is_some_and(|e| ring.keys.contains_key(&e)),
            missing: view.missing,
            refused,
            mark,
            behind,
            foreign,
        })
    }

    fn key(&self, epoch: u32) -> Option<Arc<ProjectKey>> {
        lock(&self.ring).keys.get(&epoch).cloned()
    }

    fn remember(&self, epoch: u32, key: ProjectKey) -> Result<(), Error> {
        {
            let mut ring = lock(&self.ring);
            ring.keys.insert(epoch, Arc::new(key));
            if ring.epoch.is_none_or(|e| e < epoch) {
                ring.epoch = Some(epoch);
            }
            ring.rotate = false;
        }
        self.marks.raise(&self.scope, epoch, now_unix())?;
        Ok(())
    }

    // what lowering this machine's mark to the server's latest epoch would change, for an owner only; the role is
    // the one the server gave for this account, never a local flag
    pub fn epoch_reset_plan(&self, role: &str) -> Result<EpochReset, ResetError> {
        if role != "owner" {
            return Err(ResetError::NotOwner);
        }
        let server = self
            .retrying(|| self.store.keys(&self.project))
            .map_err(|e| ResetError::Failed(e.into()))?
            .epoch;
        let mark = self
            .marks
            .get(&self.scope)
            .map_err(|e| ResetError::Failed(e.into()))?
            .ok_or(ResetError::NoMark)?;
        if server.is_some_and(|e| e >= mark.epoch) {
            return Err(ResetError::NotBelow {
                mark: mark.epoch,
                server,
            });
        }
        Ok(EpochReset {
            mark: mark.epoch,
            server,
        })
    }

    // lowers this project's mark, and only it, to the epoch `plan` showed, then writes the audit line in `audit_dir`
    pub fn reset_epoch(
        &self,
        plan: &EpochReset,
        name: &str,
        audit_dir: &Path,
    ) -> Result<(), ResetError> {
        let now = now_unix();
        self.marks
            .lower(&self.scope, plan.mark, plan.server, now)
            .map_err(|e| ResetError::Failed(e.into()))?;
        let line = EpochResetLine {
            ts_ms: crate::exec::now_ms(),
            kind: "epoch-reset",
            server: self.store.server(),
            project: &self.project,
            name,
            from: plan.mark,
            to: plan.server,
        };
        append_audit_line(audit_dir, RESET_AUDIT_FILE, &line).map_err(ResetError::Unlogged)
    }

    // the latest epoch and its key, for sealing a new object; never one below an epoch this machine held
    fn current_key(&self) -> Result<(u32, Arc<ProjectKey>), Error> {
        let known = {
            let r = lock(&self.ring);
            match r.epoch {
                Some(e) if r.fetched && !r.rotate && !r.behind => {
                    r.keys.get(&e).map(|k| (e, k.clone()))
                }
                _ => None,
            }
        };
        if let Some(k) = known {
            return Ok(k);
        }
        let st = self.refresh_keys()?;
        if let Some(m) = st.behind {
            return Err(Error::Integrity(rolled_back(st.epoch, m)));
        }
        let Some(e) = st.epoch else {
            return Err(SharedError::NoEpoch.into());
        };
        if st.rotate {
            return Err(SharedError::RotateRequired.into());
        }
        self.key(e).map(|k| (e, k)).ok_or(Error::NoKey { epoch: e })
    }

    fn entry(&self, o: &SharedObject) -> Result<Entry, Error> {
        let obj = parse_obj_hex(&o.id).ok_or_else(|| decode("object id"))?;
        let content_hash = match o.content_hash.as_deref() {
            Some(h) => Some(unhex32(h).ok_or_else(|| decode("content hash"))?),
            None => None,
        };
        let (content, fk) = match self.key(o.epoch) {
            None => (Content::Locked(Lock::NoKey { epoch: o.epoch }), None),
            Some(pk) => match self.open_object(&pk, &obj, o) {
                Some((m, fk)) => (Content::Open(m), Some(Arc::new(fk))),
                None => (Content::Locked(Lock::Damaged), None),
            },
        };
        Ok(Entry {
            id: o.id.clone(),
            obj,
            scope: scope_of(&o.scope)?,
            ready: o.state == "ready",
            size: o.size,
            epoch: o.epoch,
            content_hash,
            created_at: o.created_at.clone(),
            expires_at: expiry(o.expires_at.as_deref()),
            publisher_key: PeerKey::from_b64(&o.publisher.key_id),
            publisher_name: o.publisher.name.clone(),
            mine: o.publisher.mine,
            content,
            fk,
        })
    }

    fn open_object(
        &self,
        pk: &ProjectKey,
        obj: &[u8; 16],
        o: &SharedObject,
    ) -> Option<(Meta, FileKey)> {
        let fk_wrap = STANDARD.decode(o.fk_wrap.trim()).ok()?;
        let fk = unwrap_file_key(pk, o.epoch, &self.project, obj, &fk_wrap).ok()?;
        let sealed = STANDARD.decode(o.meta.trim()).ok()?;
        let meta = open_meta(&fk, &self.project, obj, &sealed).ok()?;
        Some((meta, fk))
    }

    fn entries(&self, list: &SharedList) -> Result<Vec<Entry>, Error> {
        let stale = {
            let r = lock(&self.ring);
            !r.fetched || list.objects.iter().any(|o| !r.keys.contains_key(&o.epoch))
        };
        if stale {
            self.refresh_keys()?;
        }
        list.objects.iter().map(|o| self.entry(o)).collect()
    }

    // every object, ready or uploading; names only where this machine holds the object's key
    pub fn list(&self) -> Result<Vec<Entry>, Error> {
        let list = self.retrying(|| self.store.list(&self.project))?;
        self.entries(&list)
    }

    pub fn usage(&self) -> Result<Usage, Error> {
        let list = self.retrying(|| self.store.list(&self.project))?;
        let s = self.retrying(|| self.store.settings(&self.project))?;
        Ok(Usage {
            retention: s.retention,
            objects: list.count,
            bytes: list.bytes,
            ready_objects: list.ready_count,
            ready_bytes: list.ready_bytes,
            temp_objects: list.temp_count,
            object_max: s.object_max,
            objects_max: s.objects_max,
            writable: s.writable,
            account: s.account,
        })
    }

    pub fn settings(&self) -> Result<SharedSettings, Error> {
        Ok(self.retrying(|| self.store.settings(&self.project))?)
    }

    // owner only; the server applies it to every live object at once
    pub fn set_retention(&self, retention: &str) -> Result<String, Error> {
        Ok(self.store.set_retention(&self.project, retention.trim())?)
    }

    pub fn delete(&self, spec: &str) -> Result<Entry, Error> {
        let all = self.list()?;
        let e = resolve(&all, spec)?.clone();
        self.store.delete(&self.project, &e.id)?;
        Ok(e)
    }

    // a new scope, a new lifetime, or both
    pub fn set_lifetime(
        &self,
        spec: &str,
        scope: Option<Scope>,
        keep: Keep,
    ) -> Result<Entry, Error> {
        let all = self.list()?;
        let e = resolve(&all, spec)?.clone();
        let mut patch = keep.patch().unwrap_or_default();
        patch.scope = scope.map(|s| scope_word(s).to_owned());
        let o = self.store.update(&self.project, &e.id, &patch)?;
        self.entry(&o)
    }

    // seals what a reader gives into the spool: ciphertext, its blake3, the sealed meta and the wrapped file key
    pub fn prepare(
        &self,
        src: impl Read,
        name: Name,
        mode: u32,
        scope: Scope,
    ) -> Result<Prepared, Error> {
        let (epoch, pk) = self.current_key()?;
        let obj = new_obj_id()?;
        let fk = FileKey::generate()?;
        ensure_private_dir(&self.spool)?;
        let path = self.spool.join(format!("{}.ct", obj_hex(&obj)));
        let file = crate::sys::private::create(&path)?;
        let spool = Spool(path);
        let mut w = ContentWriter::batched(BufWriter::with_capacity(COPY_BUF, file), &fk, &obj)?;
        io::copy(&mut BufReader::with_capacity(COPY_BUF, src), &mut w)?;
        let sum = w.finish()?;
        if sum.ciphertext_len > OBJECT_MAX {
            return Err(Error::TooLarge(sum.ciphertext_len));
        }
        let meta = self.meta(name, mode, sum.plain_len, sum.plaintext_blake3);
        let (sealed, fk_wrap) = self.seal_for(epoch, &pk, &obj, &fk, &meta)?;
        Ok(Prepared {
            obj,
            id: obj_hex(&obj),
            scope,
            epoch,
            fk,
            meta,
            sealed,
            fk_wrap,
            size: sum.ciphertext_len,
            content_hash: Some(sum.ciphertext_blake3),
            source: Source::Spool(spool),
            part_size: None,
            done: BTreeSet::new(),
            created: false,
            create_sent: false,
        })
    }

    // hashes a file for the meta, whole and chunk by chunk; its parts are sealed from it as they are sent
    pub fn prepare_file(
        &self,
        file: File,
        name: Name,
        mode: u32,
        scope: Scope,
    ) -> Result<Prepared, Error> {
        let (epoch, pk) = self.current_key()?;
        let (plain_len, whole, chunks) = hash_chunks(&file)?;
        let size = ciphertext_len(plain_len)
            .filter(|n| *n <= OBJECT_MAX)
            .ok_or_else(|| Error::TooLarge(ciphertext_len(plain_len).unwrap_or(u64::MAX)))?;
        let obj = new_obj_id()?;
        let fk = FileKey::generate()?;
        let prefix = content_prefix()?;
        let meta = self.meta(name, mode, plain_len, whole);
        let (sealed, fk_wrap) = self.seal_for(epoch, &pk, &obj, &fk, &meta)?;
        Ok(Prepared {
            obj,
            id: obj_hex(&obj),
            scope,
            epoch,
            fk,
            meta,
            sealed,
            fk_wrap,
            size,
            content_hash: None,
            source: Source::File {
                file,
                prefix,
                chunks,
            },
            part_size: None,
            done: BTreeSet::new(),
            created: false,
            create_sent: false,
        })
    }

    fn meta(&self, name: Name, mode: u32, plain_size: u64, blake3_plain: [u8; 32]) -> Meta {
        Meta {
            name,
            plain_size,
            blake3_plain,
            mode,
            created: now_unix(),
            publisher: self.identity.id().0,
        }
    }

    // the sealed meta, and the file key wrapped under the project key of `epoch`
    fn seal_for(
        &self,
        epoch: u32,
        pk: &ProjectKey,
        obj: &[u8; 16],
        fk: &FileKey,
        meta: &Meta,
    ) -> Result<(String, String), Error> {
        let sealed = STANDARD.encode(seal_meta(fk, &self.project, obj, meta)?);
        let fk_wrap = STANDARD.encode(wrap_file_key(pk, epoch, &self.project, obj, fk)?);
        Ok((sealed, fk_wrap))
    }

    fn create(&self, p: &mut Prepared) -> Result<(), Error> {
        let mut rewrapped = false;
        let mut sent = p.create_sent;
        loop {
            let body = NewSharedObject {
                id: p.id.clone(),
                scope: scope_word(p.scope).to_owned(),
                size: p.size,
                epoch: p.epoch,
                meta: p.sealed.clone(),
                fk_wrap: p.fk_wrap.clone(),
                content_hash: p.content_hash.as_ref().map(|h| hex(h)),
            };
            let r = self.retrying(|| {
                let r = self.store.create(&self.project, &body);
                sent |= r.as_ref().is_err_and(|e| e.retry_after().is_some());
                r
            });
            p.create_sent = sent;
            match r {
                Ok(c) => {
                    if c.id != p.id || c.part_size == 0 || c.part_size > PART_MAX {
                        return Err(decode("object creation answer"));
                    }
                    p.part_size = Some(c.part_size);
                    p.created = true;
                    return Ok(());
                }
                // a create whose answer was lost made the object already
                Err(SharedError::Conflict(m)) if sent => {
                    let list = self.retrying(|| self.store.list(&self.project))?;
                    let ours = list.objects.iter().find(|o| {
                        o.id == p.id
                            && o.state == "uploading"
                            && o.size == p.size
                            && o.publisher.mine
                    });
                    match ours {
                        Some(o) if o.parts == p.size.div_ceil(PART_SIZE) as u32 => {
                            p.part_size = Some(PART_SIZE);
                            p.created = true;
                            return Ok(());
                        }
                        _ => return Err(SharedError::Conflict(m).into()),
                    }
                }
                Err(SharedError::StaleEpoch(_)) if !rewrapped => {
                    rewrapped = true;
                    self.refresh_keys()?;
                    let (epoch, pk) = self.current_key()?;
                    p.fk_wrap =
                        STANDARD.encode(wrap_file_key(&pk, epoch, &self.project, &p.obj, &p.fk)?);
                    p.epoch = epoch;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    // parts the server has not acknowledged yet, a few at a time, from the spool or sealed from the file
    fn send_parts(&self, p: &mut Prepared) -> Result<(), Error> {
        let part = p.part_size.ok_or_else(|| decode("part size"))?;
        let parts = p.size.div_ceil(part) as u32;
        let todo: Vec<u32> = (1..=parts).filter(|n| !p.done.contains(n)).collect();
        if todo.is_empty() && p.content_hash.is_some() {
            return Ok(());
        }
        match &p.source {
            Source::Spool(_) => self.spool_parts(p, part, todo),
            Source::File { .. } => self.sealed_parts(p, part),
        }
    }

    // each part read from the spool when it is sent
    fn spool_parts(&self, p: &mut Prepared, part: u64, todo: Vec<u32>) -> Result<(), Error> {
        let Source::Spool(spool) = &p.source else {
            return Err(decode("upload source"));
        };
        let workers = PARTS_IN_FLIGHT.min(todo.len());
        let queue = Mutex::new(todo.into_iter());
        let acked = Mutex::new(Vec::new());
        let failed: Mutex<Option<Error>> = Mutex::new(None);
        let stop = AtomicBool::new(false);
        let (path, size, id) = (&spool.0, p.size, p.id.as_str());
        thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    let run = || -> Result<(), Error> {
                        let mut f = crate::sys::private::open(path)?;
                        let mut buf = Vec::new();
                        while !stop.load(Ordering::Relaxed) {
                            let Some(n) = lock(&queue).next() else {
                                return Ok(());
                            };
                            let start = u64::from(n - 1) * part;
                            buf.resize(part.min(size - start) as usize, 0);
                            f.seek(SeekFrom::Start(start))?;
                            f.read_exact(&mut buf)?;
                            let ack =
                                self.retrying(|| self.store.put_part(&self.project, id, n, &buf))?;
                            if ack.n != n {
                                return Err(decode("part acknowledgement"));
                            }
                            lock(&acked).push(n);
                        }
                        Ok(())
                    };
                    if let Err(e) = run() {
                        stop.store(true, Ordering::Relaxed);
                        lock(&failed).get_or_insert(e);
                    }
                });
            }
        });
        p.done
            .extend(acked.into_inner().unwrap_or_else(|e| e.into_inner()));
        match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // seals the file in one pass on all cores, cutting the ciphertext into parts that go to the uploaders as they
    // fill; at most one part waits beside those being sent, and the parts the server has are only hashed
    fn sealed_parts(&self, p: &mut Prepared, part: u64) -> Result<(), Error> {
        let Source::File {
            file,
            prefix,
            chunks,
        } = &p.source
        else {
            return Err(decode("upload source"));
        };
        let part = usize::try_from(part).map_err(|_| decode("part size"))?;
        let acked = Mutex::new(Vec::new());
        let failed: Mutex<Option<Error>> = Mutex::new(None);
        let stop = AtomicBool::new(false);
        let (id, done, fk, obj) = (p.id.as_str(), &p.done, &p.fk, &p.obj);
        let (acked_r, failed_r, stop_r) = (&acked, &failed, &stop);
        let sealed = thread::scope(|s| {
            let (tx, rx) = bounded::<Part>(0);
            for _ in 0..PARTS_IN_FLIGHT {
                let rx = rx.clone();
                s.spawn(move || {
                    for (n, buf) in rx.iter() {
                        let r = self
                            .retrying(|| self.store.put_part(&self.project, id, n, &buf))
                            .map_err(Error::from)
                            .and_then(|ack| {
                                if ack.n == n {
                                    Ok(())
                                } else {
                                    Err(decode("part acknowledgement"))
                                }
                            });
                        match r {
                            Ok(()) => lock(acked_r).push(n),
                            Err(e) => {
                                stop_r.store(true, Ordering::Relaxed);
                                lock(failed_r).get_or_insert(e);
                                return;
                            }
                        }
                    }
                });
            }
            drop(rx);
            let sink = Parts {
                tx,
                part,
                buf: Vec::with_capacity(part),
                n: 1,
                done,
                stop: stop_r,
            };
            let mut w = ContentWriter::batched_with_prefix(sink, fk, obj, *prefix)?;
            feed_checked(file, chunks, &mut w)?;
            let (sum, sink) = w.finish_into()?;
            sink.close()?;
            Ok::<_, io::Error>(sum)
        });
        p.done
            .extend(acked.into_inner().unwrap_or_else(|e| e.into_inner()));
        if let Some(e) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        let sum = sealed.map_err(|e| match e.kind() {
            io::ErrorKind::InvalidData => Error::Integrity(e.to_string()),
            _ => Error::Io(e),
        })?;
        if sum.ciphertext_len != p.size
            || sum.plain_len != p.meta.plain_size
            || sum.plaintext_blake3 != p.meta.blake3_plain
        {
            return Err(Error::Integrity(changed().to_string()));
        }
        p.content_hash = Some(sum.ciphertext_blake3);
        Ok(())
    }

    // creates the object if it is not yet, sends the parts still missing and completes it
    pub fn upload(&self, p: &mut Prepared) -> Result<SharedObject, Error> {
        if !p.created {
            self.create(p)?;
        }
        self.send_parts(p)?;
        let hash = hex(&p
            .content_hash
            .ok_or_else(|| Error::Integrity("the upload was never sealed whole".into()))?);
        let mut resent = false;
        loop {
            match self.retrying(|| self.store.complete(&self.project, &p.id, &hash)) {
                Ok(o) => return Ok(o),
                Err(SharedError::PartsMissing(_)) if !resent => {
                    resent = true;
                    p.done.clear();
                    self.send_parts(p)?;
                }
                Err(e @ SharedError::ContentMismatch(_)) => {
                    // the server removed the upload with its parts
                    p.created = false;
                    p.done.clear();
                    return Err(e.into());
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    // uploads, and resumes from the parts the server has while the failure is one that passes: a lost connection,
    // a busy or restarting server. the waits since the last progress are bounded by RESUME_BUDGET, and progress
    // starts them over
    fn upload_resuming(&self, p: &mut Prepared) -> Result<SharedObject, Error> {
        let mut waited = Duration::ZERO;
        let mut delay = RESUME_FIRST;
        let mut stage = 0u32;
        let mut seen = p.progress();
        loop {
            let e = match self.upload(p) {
                Ok(o) => return Ok(o),
                Err(e) => e,
            };
            let Some(hint) = resume_hint(&e) else {
                return Err(e);
            };
            if p.progress() > seen {
                seen = p.progress();
                waited = Duration::ZERO;
                delay = RESUME_FIRST;
                stage = 0;
            }
            if waited >= RESUME_BUDGET {
                return Err(match e {
                    Error::Api(cause) => SharedError::GaveUp {
                        waited_secs: waited.as_secs(),
                        cause: Box::new(cause),
                    }
                    .into(),
                    e => e,
                });
            }
            let wait = jittered(delay, random_byte()).max(hint);
            if stage < RESUME_ANNOUNCED {
                (self.notice)(&format!(
                    "upload interrupted: {e}; {} of its parts are stored, resuming in {}s",
                    p.parts_done(),
                    wait.as_secs()
                ));
            }
            stage += 1;
            (self.pause)(wait);
            waited += wait;
            delay = (delay * 2).min(RESUME_LONGEST);
        }
    }

    // seals, uploads and completes what a reader gives; an upload that cannot go on is removed so it holds no quota
    pub fn put_reader(
        &self,
        src: impl Read,
        name: Name,
        mode: u32,
        scope: Scope,
        keep: Keep,
    ) -> Result<Offer, Error> {
        let p = self.prepare(src, name, mode, scope)?;
        self.put_prepared(p, keep)
    }

    fn put_prepared(&self, mut p: Prepared, keep: Keep) -> Result<Offer, Error> {
        let done = match self.upload_resuming(&mut p) {
            Ok(o) => o,
            Err(e) => {
                if p.created {
                    let _ = self.store.delete(&self.project, &p.id);
                }
                return Err(e);
            }
        };
        let mut offer = p.offer();
        offer.expires = expiry(done.expires_at.as_deref());
        if let Some(patch) = keep.patch() {
            match self.store.update(&self.project, &p.id, &patch) {
                Ok(o) => offer.expires = expiry(o.expires_at.as_deref()),
                Err(e) => {
                    return Err(Error::KeepRefused {
                        id: p.id.clone(),
                        cause: Box::new(e.into()),
                    });
                }
            }
        }
        Ok(offer)
    }

    // a regular file, never through a final symlink; the name defaults to the file's own
    pub fn put_path(
        &self,
        path: &Path,
        name: Option<Name>,
        scope: Scope,
        keep: Keep,
    ) -> Result<Offer, Error> {
        let f = crate::sys::open_nofollow(fs::OpenOptions::new().read(true), path, true)?;
        let md = f.metadata()?;
        if !md.is_file() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            )));
        }
        if md.len() > MAX_PLAIN || ciphertext_len(md.len()).is_none_or(|n| n > OBJECT_MAX) {
            return Err(Error::TooLarge(
                ciphertext_len(md.len()).unwrap_or(u64::MAX),
            ));
        }
        let name = match name {
            Some(n) => n,
            None => {
                let raw = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                Name::new(raw).map_err(|_| Error::BadName(raw.to_owned()))?
            }
        };
        #[cfg(unix)]
        let mode = std::os::unix::fs::PermissionsExt::mode(&md.permissions()) & 0o777;
        #[cfg(not(unix))]
        let mode = 0o644;
        let p = self.prepare_file(f, name, mode, scope)?;
        self.put_prepared(p, keep)
    }

    // downloads a ready object by id, name or unique prefix; returns the final path
    pub fn get(&self, spec: &str, dest: &Dest, force: bool) -> Result<PathBuf, Error> {
        let all = self.list()?;
        let ready: Vec<Entry> = all.iter().filter(|e| e.ready).cloned().collect();
        match resolve(&ready, spec) {
            Ok(e) => self.fetch(e, dest, force),
            Err(Error::NoMatch(s)) if resolve(&all, spec).is_ok() => Err(Error::NotReady(s)),
            Err(e) => Err(e),
        }
    }

    pub fn fetch(&self, e: &Entry, dest: &Dest, force: bool) -> Result<PathBuf, Error> {
        let (meta, fk) = match (&e.content, &e.fk) {
            (Content::Open(m), Some(fk)) => (m, fk.clone()),
            (Content::Locked(l), _) => {
                return Err(Error::Locked {
                    id: e.id.clone(),
                    lock: l.clone(),
                });
            }
            (Content::Open(_), None) => {
                return Err(Error::Locked {
                    id: e.id.clone(),
                    lock: Lock::Damaged,
                });
            }
        };
        if !e.ready {
            return Err(Error::NotReady(e.id.clone()));
        }
        let want = e
            .content_hash
            .ok_or_else(|| Error::Integrity("the server lists no content hash".into()))?;
        let (dir, name) = place(dest, &meta.name)?;
        let target = dir.join(&name);
        if !force && fs::symlink_metadata(&target).is_ok() {
            return Err(Error::Exists(target));
        }
        let dirfd = crate::sys::fs::open(
            dir.as_path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let tmp = Temp::create(dirfd.as_fd(), &e.id)?;
        let failed = Arc::new(Mutex::new(None));
        let ranges = Ranges {
            store: self.store.clone(),
            project: self.project.clone(),
            obj: e.id.clone(),
            size: e.size,
            etag: hex(&want),
            pause: self.pause.clone(),
            range_len: self.range_len,
            failed: failed.clone(),
        };
        let sum = thread::scope(|s| -> io::Result<Summary> {
            let ahead = Ahead::new(s, ranges);
            let mut r = ContentReader::batched(ahead, &fk, &e.obj)?;
            let mut w = BufWriter::with_capacity(COPY_BUF, tmp.file()?);
            io::copy(&mut r, &mut w)?;
            let f = w.into_inner().map_err(|e| e.into_error())?;
            let sum = r.finish()?;
            #[cfg(unix)]
            f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(
                if meta.mode & 0o111 != 0 { 0o700 } else { 0o600 },
            ))?;
            f.sync_all()?;
            Ok(sum)
        })
        .map_err(|io| match lock(&failed).take() {
            Some(e) => e,
            None if io.kind() == io::ErrorKind::InvalidData => Error::Integrity(io.to_string()),
            None => Error::Io(io),
        })?;
        if sum.ciphertext_len != e.size || sum.ciphertext_blake3 != want {
            return Err(Error::Integrity(
                "the ciphertext does not match the hash the server recorded".into(),
            ));
        }
        if sum.plain_len != meta.plain_size || sum.plaintext_blake3 != meta.blake3_plain {
            return Err(Error::Integrity(
                "the content does not match the blake3 its publisher sealed".into(),
            ));
        }
        tmp.commit(&name, force).map_err(|e| match e {
            Error::Io(io) if io.kind() == io::ErrorKind::AlreadyExists => {
                Error::Exists(target.clone())
            }
            e => e,
        })?;
        let _ = crate::sys::sync_dir(&dir);
        Ok(target)
    }
}

fn place(dest: &Dest, shared: &Name) -> Result<(PathBuf, String), Error> {
    let (dir, name) = match dest {
        Dest::Into(d) => (d.clone(), shared.as_str().to_owned()),
        Dest::At(p) if fs::metadata(p).is_ok_and(|m| m.is_dir()) => {
            (p.clone(), shared.as_str().to_owned())
        }
        Dest::At(p) => {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::BadName(p.display().to_string()))?;
            let parent = match p.parent() {
                Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                _ => PathBuf::from("."),
            };
            (parent, name.to_owned())
        }
    };
    if !local_name_ok(&name) {
        return Err(Error::BadName(name));
    }
    Ok((dir, name))
}

// an exclusively created, never-followed sibling of the destination; removed unless committed
struct Temp<'a> {
    dir: BorrowedFd<'a>,
    name: String,
    fd: Option<OwnedFd>,
    live: bool,
}

impl<'a> Temp<'a> {
    fn create(dir: BorrowedFd<'a>, id: &str) -> Result<Self, Error> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for _ in 0..8 {
            let mut r = [0u8; 8];
            getrandom::fill(&mut r).map_err(|_| io::Error::other("system random source failed"))?;
            let name = format!(
                "{}pull-{}-{}.part",
                crate::proto::path::TMP_PREFIX,
                &id[..16.min(id.len())],
                hex(&r)
            );
            match crate::sys::fs::openat(
                dir,
                name.as_str(),
                flags,
                Mode::from_bits_truncate(0o600 as _),
            ) {
                Ok(fd) => {
                    return Ok(Self {
                        dir,
                        name,
                        fd: Some(fd),
                        live: true,
                    });
                }
                Err(Errno::EXIST) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::Io(io::ErrorKind::AlreadyExists.into()))
    }

    fn file(&self) -> io::Result<File> {
        let fd = self
            .fd
            .as_ref()
            .ok_or_else(|| io::Error::other("temp file used twice"))?;
        Ok(File::from(fd.try_clone()?))
    }

    // the final rename names the entry itself: an existing link there is replaced, never followed
    fn commit(mut self, name: &str, force: bool) -> Result<(), Error> {
        self.fd = None;
        if force {
            crate::sys::fs::renameat(self.dir, self.name.as_str(), self.dir, name)?;
        } else {
            crate::sys::rename_noreplace(self.dir, &self.name, name)?;
        }
        self.live = false;
        Ok(())
    }
}

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        self.fd = None;
        if self.live {
            let _ = crate::sys::fs::unlinkat(self.dir, self.name.as_str(), AtFlags::empty());
        }
    }
}

// what fetching the ciphertext of one object needs; each range is read whole by its own reader
#[derive(Clone)]
struct Ranges {
    store: Arc<dyn SharedStore>,
    project: String,
    obj: String,
    size: u64,
    etag: String,
    pause: Pause,
    range_len: u64,
    failed: Arc<Mutex<Option<Error>>>,
}

impl Ranges {
    // the bytes from `start` up to `stop`, resumed where a body broke off
    fn bytes(self, start: u64, stop: u64) -> io::Result<Vec<u8>> {
        let len = usize::try_from(stop - start).map_err(|_| io::Error::other("range too large"))?;
        let mut r = RangeReader {
            at: self,
            off: start,
            stop,
            end: 0,
            cur: None,
            failures: 0,
        };
        let mut v = vec![0u8; len];
        r.read_exact(&mut v)?;
        Ok(v)
    }
}

// the ciphertext as one stream: the range being read and RANGES_AHEAD more fetched beside it, in order
struct Ahead<'s, 'e> {
    scope: &'s thread::Scope<'s, 'e>,
    ranges: Ranges,
    next: u64,
    pending: std::collections::VecDeque<Receiver<io::Result<Vec<u8>>>>,
    cur: Vec<u8>,
    pos: usize,
}

impl<'s, 'e> Ahead<'s, 'e> {
    fn new(scope: &'s thread::Scope<'s, 'e>, ranges: Ranges) -> Self {
        let mut a = Self {
            scope,
            ranges,
            next: 0,
            pending: Default::default(),
            cur: Vec::new(),
            pos: 0,
        };
        a.launch();
        a
    }

    fn launch(&mut self) {
        while self.pending.len() < RANGES_AHEAD && self.next < self.ranges.size {
            let start = self.next;
            let stop = (start + self.ranges.range_len).min(self.ranges.size);
            self.next = stop;
            let (tx, rx) = bounded(1);
            let ranges = self.ranges.clone();
            self.scope.spawn(move || {
                let _ = tx.send(ranges.bytes(start, stop));
            });
            self.pending.push_back(rx);
        }
    }
}

impl Read for Ahead<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.cur.len() {
            let Some(rx) = self.pending.pop_front() else {
                return Ok(0);
            };
            self.cur = rx
                .recv()
                .map_err(|_| io::Error::other("a range fetch stopped"))??;
            self.pos = 0;
            self.launch();
        }
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// one span of the ciphertext, fetched in ranges; a dropped range resumes where it broke off
struct RangeReader {
    at: Ranges,
    off: u64,
    // where this reader's span ends
    stop: u64,
    end: u64,
    cur: Option<Box<dyn Read + Send>>,
    failures: u32,
}

impl RangeReader {
    fn give_up(&self, e: Error) -> io::Error {
        let msg = e.to_string();
        *lock(&self.at.failed) = Some(e);
        io::Error::other(msg)
    }

    fn retry(&mut self, e: Error, hint: Duration) -> io::Result<()> {
        self.cur = None;
        self.failures += 1;
        if self.failures >= TRIES {
            return Err(self.give_up(e));
        }
        (self.at.pause)(backoff(self.failures, hint));
        Ok(())
    }

    fn open(&mut self) -> io::Result<()> {
        let last = (self.off + self.at.range_len).min(self.stop) - 1;
        loop {
            match self
                .at
                .store
                .body(&self.at.project, &self.at.obj, Some((self.off, last)))
            {
                Ok(b) => {
                    if b.range != Some((self.off, last, self.at.size)) {
                        return Err(self.give_up(Error::Integrity(
                            "the server answered a different byte range".into(),
                        )));
                    }
                    if b.etag.as_deref().is_some_and(|t| t != self.at.etag) {
                        return Err(self.give_up(Error::Integrity(
                            "the object changed while it was downloaded".into(),
                        )));
                    }
                    self.cur = Some(b.reader);
                    self.end = last + 1;
                    return Ok(());
                }
                Err(e) => match e.retry_after() {
                    Some(hint) => self.retry(e.into(), hint)?,
                    None => return Err(self.give_up(e.into())),
                },
            }
        }
    }
}

impl Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.off >= self.stop {
            return Ok(0);
        }
        loop {
            if self.cur.is_none() {
                self.open()?;
            }
            let want = buf.len().min((self.end - self.off) as usize);
            let Some(cur) = self.cur.as_mut() else {
                continue;
            };
            match cur.read(&mut buf[..want]) {
                Ok(0) => {
                    let e = SharedError::Transport("the download ended early".into());
                    self.retry(e.into(), Duration::from_secs(1))?;
                }
                Ok(n) => {
                    self.off += n as u64;
                    self.failures = 0;
                    if self.off == self.end {
                        self.cur = None;
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let e = SharedError::Transport(format!("the download broke off: {e}"));
                    self.retry(e.into(), Duration::from_secs(1))?;
                }
            }
        }
    }
}

// the local front end that can run the short-code check with another machine
pub trait KeyApprover: Send + Sync {
    // blocks until the user compared the code or declined; on true the caller has recorded the approval
    // in this machine's approvals store already
    fn approve(&self, who: &PeerKey, name: &Name) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeeperEvent {
    // this machine holds the key of the latest epoch
    Ready { epoch: u32 },
    // this machine has no key yet; an approved machine that has it adds one on its next run
    Waiting,
    Created { epoch: u32 },
    Repaired { count: u64 },
    Rotated { epoch: u32, rewrapped: u64 },
    NeedsApproval { who: PeerKey, name: Name },
    Refused { reason: String },
}

const DENY_ROTATE_REFUSED: &str = "a machine denied here may hold the project key, but the server did not \
     start a new key epoch; new files stay under the current key until it does";

// keeps the project key where it belongs without anyone running a command: makes the first epoch, rotates
// after someone lost access, and wraps the key for every roster machine this one has approved
pub struct Keeper {
    shared: Arc<Shared>,
    approver: Arc<dyn KeyApprover>,
    // keys the user declined during this keeper's life; asked again only after a restart
    declined: HashSet<PeerKey>,
    // when this machine last stored its own wrap of an epoch it holds through another machine's
    self_wrapped: HashMap<u32, Instant>,
    // denied keys the project key was rotated away from, kept while they stay denied
    rotated: HashSet<PeerKey>,
    // the denied keys when this keeper first looked; only for those does the time of the deny say whether it came
    // after the epoch this machine holds, any other key was denied while this keeper ran
    inherited: Option<HashSet<PeerKey>>,
    // the refusal of a rotation after a deny is reported once until it succeeds or nothing is left to rotate for
    refusal_told: bool,
    // failed rotations in a row, and how soon the worker should run another tick to try again
    rotate_failures: u32,
    retry: Option<Duration>,
}

// how long before a failed rotation is tried again: the server's own wait when it named one, else a backoff that
// never passes the server's rotation limit
fn rotate_retry(failures: u32, e: &Error) -> Duration {
    let hint = match e {
        Error::Api(SharedError::EpochNotDue {
            retry_after: Some(s),
        }) => return Duration::from_secs(s.saturating_add(1)).min(ROTATE_RETRY_LONGEST),
        Error::Api(a) => a.retry_after().unwrap_or_default(),
        _ => Duration::ZERO,
    };
    let grown = ROTATE_RETRY_FIRST * (1u32 << failures.saturating_sub(1).min(7));
    hint.max(grown).min(ROTATE_RETRY_LONGEST)
}

fn display_name(raw: &str, key: &PeerKey) -> Name {
    match Name::new(raw.trim()) {
        Ok(n) => storable_name(&n, key),
        Err(_) => Name::new(&key.fpr_hex()).expect("hex digits are a valid name"),
    }
}

fn b64(v: &[u8]) -> String {
    STANDARD.encode(v)
}

// a tick may take several rounds; each finding is reported once
fn note(ev: &mut Vec<KeeperEvent>, e: KeeperEvent) {
    if !ev.contains(&e) {
        ev.push(e);
    }
}

impl Keeper {
    pub fn new(shared: Arc<Shared>, approver: Arc<dyn KeyApprover>) -> Self {
        Self {
            shared,
            approver,
            declined: HashSet::new(),
            self_wrapped: HashMap::new(),
            rotated: HashSet::new(),
            inherited: None,
            refusal_told: false,
            rotate_failures: 0,
            retry: None,
        }
    }

    // set while a rotation after a deny is still owed: the worker runs another tick after this long
    pub fn retry_in(&self) -> Option<Duration> {
        self.retry
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    // a peers channel text frame; a rotation notice for this project runs a tick at once
    pub fn on_peer_text(&mut self, text: &str) -> Option<Result<Vec<KeeperEvent>, Error>> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let ours = v["t"] == "shared_rotate" && v["project"] == self.shared.project.as_str();
        ours.then(|| self.tick())
    }

    // asks the front end once per key; true when the key is approved now
    fn ask(&mut self, key: &PeerKey, name: &Name) -> bool {
        if self.declined.contains(key) {
            return false;
        }
        let yes = self.approver.approve(key, name);
        let approved = yes && matches!(self.shared.trusted(key), Trusted::Yes(_));
        if !approved {
            self.declined.insert(*key);
        }
        approved
    }

    pub fn tick(&mut self) -> Result<Vec<KeeperEvent>, Error> {
        let mut ev = Vec::new();
        let mut may_rotate = true;
        self.retry = None;
        for _ in 0..KEEPER_ROUNDS {
            let st = self.shared.refresh_keys()?;
            if let Some(m) = st.behind {
                note(
                    &mut ev,
                    KeeperEvent::Refused {
                        reason: rolled_back(st.epoch, m),
                    },
                );
                return Ok(ev);
            }
            self.self_wrap(&st);
            if self.review(&st, &mut ev) {
                continue;
            }
            let denied = self.denied_holders(&st);
            if denied.is_empty() {
                self.refusal_told = false;
                self.rotate_failures = 0;
            }
            match st.epoch {
                None => match self.bootstrap() {
                    Ok(epoch) => ev.push(KeeperEvent::Created { epoch }),
                    Err(Error::Api(
                        SharedError::EpochNotDue { .. } | SharedError::StaleEpoch(_),
                    )) => {}
                    Err(Error::Api(SharedError::Forbidden(_))) => {
                        ev.push(KeeperEvent::Waiting);
                        return Ok(ev);
                    }
                    Err(e) => return Err(e),
                },
                Some(_) if !st.held => {
                    ev.push(KeeperEvent::Waiting);
                    return Ok(ev);
                }
                Some(epoch) if (st.rotate || !denied.is_empty()) && may_rotate => {
                    let base = st.mark.map_or(epoch, |m| m.epoch.max(epoch));
                    match self.rotate(base) {
                        Ok((epoch, rewrapped)) => {
                            self.rotated.extend(denied);
                            self.refusal_told = false;
                            self.rotate_failures = 0;
                            ev.push(KeeperEvent::Rotated { epoch, rewrapped });
                        }
                        Err(Error::Api(SharedError::StaleEpoch(_))) => {}
                        Err(Error::Api(SharedError::Forbidden(_))) => {
                            self.rotated.extend(denied);
                            may_rotate = false;
                        }
                        Err(e @ Error::Api(SharedError::EpochNotDue { .. })) => {
                            self.rotate_failures = self.rotate_failures.saturating_add(1);
                            self.retry = Some(rotate_retry(self.rotate_failures, &e));
                            if !st.rotate && !self.refusal_told {
                                self.refusal_told = true;
                                note(
                                    &mut ev,
                                    KeeperEvent::Refused {
                                        reason: DENY_ROTATE_REFUSED.into(),
                                    },
                                );
                            }
                            may_rotate = false;
                        }
                        Err(e) => {
                            self.rotate_failures = self.rotate_failures.saturating_add(1);
                            self.retry = Some(rotate_retry(self.rotate_failures, &e));
                            return Err(e);
                        }
                    }
                }
                Some(epoch) => {
                    if self.repair(epoch, &st.missing, &mut ev)? {
                        continue;
                    }
                    ev.push(KeeperEvent::Ready { epoch });
                    return Ok(ev);
                }
            }
        }
        let st = self.shared.refresh_keys()?;
        ev.push(match st.epoch {
            Some(epoch) if st.held => KeeperEvent::Ready { epoch },
            _ => KeeperEvent::Waiting,
        });
        Ok(ev)
    }

    // reports wraps this machine ignored, and asks about unknown wrappers; true when one was approved just now
    fn review(&mut self, st: &KeyStatus, ev: &mut Vec<KeeperEvent>) -> bool {
        let mut approved = false;
        for r in &st.refused {
            note(
                ev,
                KeeperEvent::Refused {
                    reason: r.reason.clone(),
                },
            );
            if let (WrapperStanding::Unknown, Some(w)) = (r.standing, r.wrapper) {
                let name = display_name("", &w);
                if self.ask(&w, &name) {
                    approved = true;
                } else {
                    note(ev, KeeperEvent::NeedsApproval { who: w, name });
                }
            }
        }
        approved
    }

    // keys denied here that may hold the current epoch's key and were not rotated away from yet: any key denied while
    // this keeper ran, and one denied before it by the time of the deny, if that came after this machine took the
    // epoch; never a key the server lists as lacking it
    fn denied_holders(&mut self, st: &KeyStatus) -> Vec<PeerKey> {
        let denied = self.shared.approvals.denied();
        let now: HashSet<PeerKey> = denied.iter().map(|d| d.key).collect();
        self.rotated.retain(|k| now.contains(k));
        let inherited = self.inherited.get_or_insert_with(|| now.clone());
        inherited.retain(|k| now.contains(k));
        let Some(mark) = st.mark else {
            return Vec::new();
        };
        let me = self.shared.identity.id();
        let lacking: HashSet<PeerKey> = st
            .missing
            .iter()
            .filter_map(|m| PeerKey::from_b64(&m.key_id))
            .collect();
        denied
            .iter()
            .filter(|d| d.key != me && !lacking.contains(&d.key) && !self.rotated.contains(&d.key))
            .filter(|d| !inherited.contains(&d.key) || d.unix >= mark.since)
            .map(|d| d.key)
            .collect()
    }

    // stores this machine's own wrap of each epoch it holds only through another machine's, at most once per
    // SELF_WRAP_EVERY; the server keeps that copy when the other machine leaves. a failure waits for the next turn
    fn self_wrap(&mut self, st: &KeyStatus) {
        let now = Instant::now();
        self.self_wrapped.retain(|e, _| st.foreign.contains(e));
        for &e in &st.foreign {
            if self
                .self_wrapped
                .get(&e)
                .is_some_and(|t| now.saturating_duration_since(*t) < SELF_WRAP_EVERY)
            {
                continue;
            }
            self.self_wrapped.insert(e, now);
            let Some(pk) = self.shared.key(e) else {
                continue;
            };
            let Ok(wrap) = self.own_wrap(e, &pk) else {
                continue;
            };
            let body = KeysPost {
                epoch: e,
                new_epoch: false,
                wraps: vec![wrap],
                fk_wraps: Vec::new(),
            };
            let sh = &self.shared;
            let _ = sh.store.save_keys(&sh.project, &body);
        }
    }

    fn own_wrap(&self, epoch: u32, key: &ProjectKey) -> Result<WrapPost, Error> {
        let me = self.shared.identity.id().to_b64();
        let wrap = wrap_key(
            &self.shared.identity,
            &self.shared.identity.public,
            &self.shared.project,
            epoch,
            key,
        )?;
        Ok(WrapPost {
            recipient_key_id: me.clone(),
            wrapper_key_id: me,
            wrap: b64(&wrap),
        })
    }

    // epoch 1 holds this machine's own wrap; the roster then shows up as missing and is repaired
    fn bootstrap(&self) -> Result<u32, Error> {
        let rot = rotate(&self.shared.identity, &[], &self.shared.project, 0)?;
        let body = KeysPost {
            epoch: rot.epoch,
            new_epoch: true,
            wraps: vec![self.own_wrap(rot.epoch, &rot.key)?],
            fk_wraps: Vec::new(),
        };
        self.shared.store.save_keys(&self.shared.project, &body)?;
        self.shared.remember(rot.epoch, rot.key)?;
        Ok(rot.epoch)
    }

    // a new epoch after `current`, the highest this machine knows of, with every file key it can open moved onto
    // it; content is not touched
    fn rotate(&self, current: u32) -> Result<(u32, u64), Error> {
        let sh = &self.shared;
        let list = sh.retrying(|| sh.store.list(&sh.project))?;
        let rot = rotate(&sh.identity, &[], &sh.project, current)?;
        let mut fk_wraps = Vec::new();
        for o in &list.objects {
            let (Some(obj), Ok(raw)) = (parse_obj_hex(&o.id), STANDARD.decode(o.fk_wrap.trim()))
            else {
                continue;
            };
            let Some(old) = fk_wrap_epoch(&raw).and_then(|e| sh.key(e).map(|k| (e, k))) else {
                continue;
            };
            if let Ok(w) = rewrap_file_key(
                (&old.1, old.0),
                (&rot.key, rot.epoch),
                &sh.project,
                &obj,
                &raw,
            ) {
                fk_wraps.push(FkWrapPost {
                    id: o.id.clone(),
                    fk_wrap: b64(&w),
                });
            }
        }
        let mut batches = fk_wraps.chunks(FK_WRAPS_PER_POST);
        let first = KeysPost {
            epoch: rot.epoch,
            new_epoch: true,
            wraps: vec![self.own_wrap(rot.epoch, &rot.key)?],
            fk_wraps: batches.next().map(<[_]>::to_vec).unwrap_or_default(),
        };
        let mut rewrapped = sh.store.save_keys(&sh.project, &first)?.rewrapped;
        sh.remember(rot.epoch, rot.key)?;
        for batch in batches {
            let body = KeysPost {
                epoch: rot.epoch,
                new_epoch: false,
                wraps: Vec::new(),
                fk_wraps: batch.to_vec(),
            };
            rewrapped += sh
                .retrying(|| sh.store.save_keys(&sh.project, &body))?
                .rewrapped;
        }
        Ok((rot.epoch, rewrapped))
    }

    // wraps the key for missing roster machines this one approved, asking about the ones it has not;
    // true when the epoch moved on meanwhile
    fn repair(
        &mut self,
        epoch: u32,
        missing: &[MissingKey],
        ev: &mut Vec<KeeperEvent>,
    ) -> Result<bool, Error> {
        let Some(pk) = self.shared.key(epoch) else {
            return Ok(false);
        };
        let me = self.shared.identity.id();
        let mut wraps = Vec::new();
        for m in missing {
            let Some(key) = PeerKey::from_b64(&m.key_id) else {
                note(
                    ev,
                    KeeperEvent::Refused {
                        reason: "the server listed a malformed machine key".into(),
                    },
                );
                continue;
            };
            if key == me {
                continue;
            }
            let name = display_name(&m.name, &key);
            let public = match self.shared.trusted(&key) {
                Trusted::Yes(p) => p,
                Trusted::Denied => {
                    note(
                        ev,
                        KeeperEvent::Refused {
                            reason: format!(
                                "{} ({}) is denied on this machine, so it gets no shared key from it",
                                name.as_str(),
                                key.fpr_hex()
                            ),
                        },
                    );
                    continue;
                }
                Trusted::Unknown => {
                    if !self.ask(&key, &name) {
                        note(ev, KeeperEvent::NeedsApproval { who: key, name });
                        continue;
                    }
                    match self.shared.trusted(&key) {
                        Trusted::Yes(p) => p,
                        _ => continue,
                    }
                }
            };
            let wrap = wrap_key(
                &self.shared.identity,
                &public,
                &self.shared.project,
                epoch,
                &pk,
            )?;
            wraps.push(WrapPost {
                recipient_key_id: m.key_id.clone(),
                wrapper_key_id: me.to_b64(),
                wrap: b64(&wrap),
            });
        }
        let mut stored = 0;
        for batch in wraps.chunks(WRAPS_PER_POST) {
            let body = KeysPost {
                epoch,
                new_epoch: false,
                wraps: batch.to_vec(),
                fk_wraps: Vec::new(),
            };
            let sh = &self.shared;
            match sh.retrying(|| sh.store.save_keys(&sh.project, &body)) {
                Ok(saved) => stored += saved.stored,
                Err(SharedError::StaleEpoch(_) | SharedError::NotFound(_)) => return Ok(true),
                Err(e) => return Err(e.into()),
            }
        }
        if stored > 0 {
            ev.push(KeeperEvent::Repaired { count: stored });
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::api::map_shared;
    use crate::crypto::approvals::{Approval, Via};
    use crate::proto::hs::Ceiling;
    use std::sync::atomic::AtomicUsize;

    const PROJECT: &str = "prj_shared_test";
    const SERVER: &str = "proj.test";

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmpdir(tag: &str) -> Dir {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!("proj-test-shared-{tag}-{}", hex(&r)));
        crate::sys::private::create_new_dir(&d).unwrap();
        Dir(d)
    }

    fn err(status: u16, code: &str, message: &str) -> SharedError {
        let body = serde_json::json!({ "error": code, "message": message }).to_string();
        map_shared("https://proj.test", status, &body, None)
    }

    struct Obj {
        scope: String,
        state: String,
        size: u64,
        epoch: u32,
        meta: String,
        fk_wrap: String,
        hash: String,
        parts: BTreeMap<u32, Vec<u8>>,
        body: Vec<u8>,
        creator: PeerKey,
        expires: Option<String>,
    }

    // the server's rules for shared storage, kept in memory
    #[derive(Default)]
    struct World {
        part_size: u64,
        objects: BTreeMap<String, Obj>,
        epochs: BTreeSet<u32>,
        // (epoch, recipient) -> (wrapper, wrap)
        wraps: BTreeMap<(u32, [u8; 32]), ([u8; 32], String)>,
        roster: Vec<(PeerKey, String, &'static str)>,
        rotate: bool,
        fail_part: BTreeMap<u32, u32>,
        part_puts: Vec<u32>,
        cut_bodies: u32,
        body_calls: u32,
        retention: String,
        lose_create: bool,
        // creates refused as a dead network would, once a lost create has gone out
        create_down: u32,
        // new key epochs refused with this status, one per entry, before the server accepts one
        keys_fail: Vec<u16>,
        forget_part: Option<u32>,
        // a server that starts a new epoch whenever an editor asks, as one must for a rotation after a local deny
        rotate_on_request: bool,
        // a server that keeps another live machine's wrap over a machine's own copy
        keep_foreign: bool,
        self_wrap_posts: u32,
        // a server that cannot be reached when the keys are asked for
        keys_down: bool,
    }

    impl World {
        fn on_roster(&self, k: &[u8; 32]) -> bool {
            self.roster.iter().any(|(r, _, _)| r.0 == *k)
        }

        fn missing(&self, epoch: u32) -> Vec<MissingKey> {
            self.roster
                .iter()
                .filter(|(k, _, _)| !self.wraps.contains_key(&(epoch, k.0)))
                .map(|(k, name, role)| MissingKey {
                    key_id: k.to_b64(),
                    machine_id: format!("m-{}", k.fpr_hex()),
                    name: name.clone(),
                    role: (*role).to_owned(),
                    ephemeral: false,
                })
                .collect()
        }

        // what members::remove and a machine revoke do on the server
        fn remove(&mut self, k: &PeerKey) {
            self.roster.retain(|(r, _, _)| r != k);
            let before = self.wraps.len();
            self.wraps.retain(|(_, r), (w, _)| *r != k.0 && *w != k.0);
            if self.wraps.len() != before {
                self.rotate = true;
            }
        }

        fn view(&self, id: &str, o: &Obj, me: &PeerKey) -> SharedObject {
            SharedObject {
                id: id.to_owned(),
                scope: o.scope.clone(),
                state: o.state.clone(),
                size: o.size,
                parts: o.size.div_ceil(self.part_size) as u32,
                parts_done: o.parts.len() as u32,
                epoch: o.epoch,
                meta: o.meta.clone(),
                fk_wrap: o.fk_wrap.clone(),
                content_hash: (!o.hash.is_empty()).then(|| o.hash.clone()),
                created_at: "2026-12-14T10:00:00Z".into(),
                age_secs: 0,
                expires_at: o.expires.clone(),
                session_bound: false,
                publisher: crate::cloud::api::SharedPublisher {
                    machine_id: Some(format!("m-{}", o.creator.fpr_hex())),
                    key_id: o.creator.to_b64(),
                    name: None,
                    mine: o.creator == *me,
                },
            }
        }
    }

    struct Fake {
        world: Arc<Mutex<World>>,
        me: PeerKey,
        role: &'static str,
    }

    impl Fake {
        fn editor(&self) -> Result<(), SharedError> {
            if self.role == "viewer" {
                return Err(err(403, "forbidden", "editors only"));
            }
            Ok(())
        }
    }

    impl SharedStore for Fake {
        fn server(&self) -> String {
            SERVER.to_owned()
        }

        fn list(&self, _: &str) -> Result<SharedList, SharedError> {
            let w = lock(&self.world);
            let objects: Vec<SharedObject> = w
                .objects
                .iter()
                .map(|(id, o)| w.view(id, o, &self.me))
                .collect();
            Ok(SharedList {
                retention: w.retention.clone(),
                epoch: w.epochs.last().copied(),
                rotate: w.rotate,
                count: objects.len() as u64,
                bytes: objects.iter().map(|o| o.size).sum(),
                ready_count: objects.iter().filter(|o| o.state == "ready").count() as u64,
                ready_bytes: objects
                    .iter()
                    .filter(|o| o.state == "ready")
                    .map(|o| o.size)
                    .sum(),
                temp_count: objects.iter().filter(|o| o.scope == "temp").count() as u64,
                objects,
            })
        }

        fn create(&self, _: &str, b: &NewSharedObject) -> Result<SharedCreated, SharedError> {
            self.editor()?;
            let mut w = lock(&self.world);
            if w.create_down > 0 && !w.lose_create {
                w.create_down -= 1;
                return Err(SharedError::Transport("the network is down".into()));
            }
            match w.epochs.last().copied() {
                None => return Err(err(409, "no_epoch", "no key yet")),
                Some(_) if w.rotate => return Err(err(409, "rotate_required", "rotate first")),
                Some(e) if e != b.epoch => {
                    return Err(err(409, "stale_epoch", &format!("latest is {e}")));
                }
                Some(_) => {}
            }
            if parse_obj_hex(&b.id).is_none() {
                return Err(err(400, "bad_request", "bad id"));
            }
            if w.objects.contains_key(&b.id) {
                return Err(err(409, "conflict", "that object id is taken"));
            }
            if b.size == 0 || b.size > OBJECT_MAX {
                return Err(err(413, "too_large", "size"));
            }
            let part = w.part_size;
            w.objects.insert(
                b.id.clone(),
                Obj {
                    scope: b.scope.clone(),
                    state: "uploading".into(),
                    size: b.size,
                    epoch: b.epoch,
                    meta: b.meta.clone(),
                    fk_wrap: b.fk_wrap.clone(),
                    hash: b.content_hash.clone().unwrap_or_default(),
                    parts: BTreeMap::new(),
                    body: Vec::new(),
                    creator: self.me,
                    expires: None,
                },
            );
            if w.lose_create {
                w.lose_create = false;
                return Err(SharedError::Transport("the answer was lost".into()));
            }
            Ok(SharedCreated {
                id: b.id.clone(),
                part_size: part,
                parts: b.size.div_ceil(part) as u32,
            })
        }

        fn put_part(
            &self,
            _: &str,
            obj: &str,
            n: u32,
            data: &[u8],
        ) -> Result<PartAck, SharedError> {
            self.editor()?;
            let mut w = lock(&self.world);
            let part = w.part_size;
            if let Some(left) = w.fail_part.get_mut(&n)
                && *left > 0
            {
                *left -= 1;
                return Err(SharedError::Transport("connection reset".into()));
            }
            let me = self.me;
            let forget = w.forget_part == Some(n);
            let o = w
                .objects
                .get_mut(obj)
                .ok_or_else(|| err(404, "not_found", "no such shared object"))?;
            if o.creator != me {
                return Err(err(403, "forbidden", "only the creator uploads"));
            }
            if o.state != "uploading" {
                return Err(err(409, "conflict", "complete already"));
            }
            let parts = o.size.div_ceil(part) as u32;
            if n == 0 || n > parts {
                return Err(err(400, "bad_request", "part number"));
            }
            let want = part.min(o.size - u64::from(n - 1) * part);
            if data.len() as u64 != want {
                return Err(err(400, "bad_request", "part length"));
            }
            let duplicate = match o.parts.get(&n) {
                Some(d) if d == data => true,
                Some(_) => return Err(err(409, "conflict", "different content")),
                // acknowledged, yet the store never kept it
                None if forget => true,
                None => {
                    o.parts.insert(n, data.to_vec());
                    false
                }
            };
            let parts_done = o.parts.len() as u32;
            if forget && !o.parts.contains_key(&n) {
                w.forget_part = None;
                return Ok(PartAck {
                    n,
                    parts_done,
                    duplicate: false,
                });
            }
            w.part_puts.push(n);
            Ok(PartAck {
                n,
                parts_done,
                duplicate,
            })
        }

        fn complete(&self, _: &str, obj: &str, hash: &str) -> Result<SharedObject, SharedError> {
            self.editor()?;
            let mut w = lock(&self.world);
            let part = w.part_size;
            let me = self.me;
            let o = w
                .objects
                .get_mut(obj)
                .ok_or_else(|| err(404, "not_found", "no such shared object"))?;
            if o.state == "uploading" {
                let parts = o.size.div_ceil(part) as u32;
                if (1..=parts).any(|n| !o.parts.contains_key(&n)) {
                    return Err(err(409, "parts_missing", "parts missing"));
                }
                // as the server: a hash named at create must be the one named now, and the parts must hash to it
                if !o.hash.is_empty() && o.hash != hash {
                    return Err(err(
                        400,
                        "bad_request",
                        "content_hash differs from the one given when the object was created",
                    ));
                }
                let body: Vec<u8> = o.parts.values().flatten().copied().collect();
                if hex(blake3::hash(&body).as_bytes()) != hash {
                    w.objects.remove(obj);
                    return Err(err(422, "content_mismatch", "the upload was removed"));
                }
                o.hash = hash.to_owned();
                o.body = body;
                o.parts.clear();
                o.state = "ready".into();
            }
            let o = &w.objects[obj];
            Ok(w.view(obj, o, &me))
        }

        fn body(
            &self,
            _: &str,
            obj: &str,
            range: Option<(u64, u64)>,
        ) -> Result<SharedBody, SharedError> {
            let mut w = lock(&self.world);
            w.body_calls += 1;
            let cut = w.cut_bodies > 0;
            if cut {
                w.cut_bodies -= 1;
            }
            let o = w
                .objects
                .get(obj)
                .ok_or_else(|| err(404, "not_found", "no such shared object"))?;
            if o.state != "ready" {
                return Err(err(409, "conflict", "still uploading"));
            }
            let size = o.body.len() as u64;
            let (a, b) = range.unwrap_or((0, size - 1));
            if a >= size {
                return Err(err(416, "range_not_satisfiable", "outside"));
            }
            let b = b.min(size - 1);
            let mut slice = o.body[a as usize..=b as usize].to_vec();
            if cut {
                slice.truncate(slice.len() / 2);
            }
            Ok(SharedBody {
                range: Some((a, b, size)),
                etag: Some(o.hash.clone()),
                reader: Box::new(io::Cursor::new(slice)),
            })
        }

        fn update(
            &self,
            _: &str,
            obj: &str,
            patch: &SharedPatch,
        ) -> Result<SharedObject, SharedError> {
            self.editor()?;
            let mut w = lock(&self.world);
            let me = self.me;
            let o = w
                .objects
                .get_mut(obj)
                .ok_or_else(|| err(404, "not_found", "no such shared object"))?;
            if let Some(s) = &patch.scope {
                o.scope = s.clone();
            }
            if let Some(at) = &patch.expires_at {
                o.expires = at.clone();
            }
            let o = &w.objects[obj];
            Ok(w.view(obj, o, &me))
        }

        fn delete(&self, _: &str, obj: &str) -> Result<(), SharedError> {
            self.editor()?;
            lock(&self.world)
                .objects
                .remove(obj)
                .map(|_| ())
                .ok_or_else(|| err(404, "not_found", "no such shared object"))
        }

        fn keys(&self, _: &str) -> Result<SharedKeys, SharedError> {
            let w = lock(&self.world);
            if w.keys_down {
                return Err(SharedError::Transport("connection refused".into()));
            }
            let epoch = w.epochs.last().copied();
            let wraps = w
                .wraps
                .iter()
                .filter(|((_, r), _)| *r == self.me.0)
                .map(|((e, _), (by, wrap))| SharedWrap {
                    epoch: *e,
                    wrapper_key_id: PeerKey(*by).to_b64(),
                    wrap: wrap.clone(),
                    created_at: String::new(),
                })
                .collect();
            let missing = match epoch {
                Some(e) if self.role != "viewer" => w.missing(e),
                _ => Vec::new(),
            };
            Ok(SharedKeys {
                epoch,
                rotate: w.rotate,
                rotate_at: None,
                wraps,
                missing,
            })
        }

        fn save_keys(&self, _: &str, b: &KeysPost) -> Result<KeysSaved, SharedError> {
            self.editor()?;
            let mut w = lock(&self.world);
            let mut recipients = Vec::new();
            for x in &b.wraps {
                if PeerKey::from_b64(&x.wrapper_key_id) != Some(self.me) {
                    return Err(err(
                        403,
                        "forbidden",
                        "a wrap must be made by the calling machine",
                    ));
                }
                let r = PeerKey::from_b64(&x.recipient_key_id)
                    .ok_or_else(|| err(400, "bad_request", "key id"))?;
                if !w.on_roster(&r.0) {
                    return Err(err(403, "forbidden", "not a live machine on this project"));
                }
                if recipients.contains(&r) {
                    return Err(err(400, "bad_request", "one wrap per recipient"));
                }
                recipients.push(r);
            }
            if b.new_epoch && !recipients.contains(&self.me) {
                return Err(err(
                    400,
                    "bad_request",
                    "a new epoch must include the caller",
                ));
            }
            let mut latest = w.epochs.last().copied();
            if !b.new_epoch
                && !b.wraps.is_empty()
                && b.wraps
                    .iter()
                    .all(|x| x.recipient_key_id == x.wrapper_key_id)
            {
                w.self_wrap_posts += 1;
            }
            if b.new_epoch {
                if latest.is_some() && !w.keys_fail.is_empty() {
                    let status = w.keys_fail.remove(0);
                    return Err(err(status, "unavailable", "deploying"));
                }
                if latest.is_some() && !w.rotate && !w.rotate_on_request {
                    return Err(err(409, "epoch_not_due", "not due"));
                }
                let next = latest.map_or(1, |e| e + 1);
                if b.epoch != next {
                    return Err(err(
                        409,
                        "stale_epoch",
                        &format!("the next key epoch is {next}"),
                    ));
                }
                w.epochs.insert(b.epoch);
                w.rotate = false;
                latest = Some(b.epoch);
            } else if !w.epochs.contains(&b.epoch) {
                return Err(err(404, "not_found", "no such key epoch"));
            }
            let latest = latest.unwrap_or(b.epoch);
            if !b.fk_wraps.is_empty() && b.epoch != latest {
                return Err(err(
                    409,
                    "stale_epoch",
                    "file keys go under the latest epoch",
                ));
            }
            let mut stored = 0;
            // a machine's own copy replaces another machine's wrap, and outlives that machine
            for (x, r) in b.wraps.iter().zip(&recipients) {
                let own = *r == self.me && !w.keep_foreign;
                let keep_other = !own
                    && w.wraps
                        .get(&(b.epoch, r.0))
                        .is_some_and(|(by, _)| *by != self.me.0 && w.on_roster(by));
                if !keep_other {
                    w.wraps.insert((b.epoch, r.0), (self.me.0, x.wrap.clone()));
                    stored += 1;
                }
            }
            let mut rewrapped = 0;
            for f in &b.fk_wraps {
                if let Some(o) = w.objects.get_mut(&f.id) {
                    o.epoch = b.epoch;
                    o.fk_wrap = f.fk_wrap.clone();
                    rewrapped += 1;
                }
            }
            let used: BTreeSet<u32> = w.objects.values().map(|o| o.epoch).collect();
            let gone: Vec<u32> = w
                .epochs
                .iter()
                .copied()
                .filter(|e| *e < latest && !used.contains(e))
                .collect();
            for e in gone {
                w.epochs.remove(&e);
                w.wraps.retain(|(we, _), _| *we != e);
            }
            Ok(KeysSaved {
                epoch: b.epoch,
                stored,
                refused: recipients.len() as u64 - stored,
                rewrapped,
                missing: w.missing(b.epoch).into_iter().map(|m| m.key_id).collect(),
            })
        }

        fn settings(&self, _: &str) -> Result<SharedSettings, SharedError> {
            let w = lock(&self.world);
            Ok(SharedSettings {
                retention: w.retention.clone(),
                rotate: w.rotate,
                objects: w.objects.len() as u64,
                bytes: w.objects.values().map(|o| o.size).sum(),
                object_max: OBJECT_MAX,
                objects_max: 1000,
                readable: true,
                writable: self.role != "viewer",
                account: (self.role == "owner").then_some(SharedAccount { used: 1, quota: 2 }),
                ..SharedSettings::default()
            })
        }

        fn set_retention(&self, _: &str, retention: &str) -> Result<String, SharedError> {
            if self.role != "owner" {
                return Err(err(403, "forbidden", "owners only"));
            }
            lock(&self.world).retention = retention.to_owned();
            Ok(retention.to_owned())
        }
    }

    struct Node {
        id: Arc<Identity>,
        approvals: Arc<Approvals>,
        shared: Arc<Shared>,
        dir: Dir,
    }

    fn world(part_size: u64) -> Arc<Mutex<World>> {
        Arc::new(Mutex::new(World {
            part_size,
            retention: "after-session:24h".into(),
            ..World::default()
        }))
    }

    fn node(world: &Arc<Mutex<World>>, name: &str, role: &'static str) -> Node {
        let dir = tmpdir(name);
        let trust = dir.0.join("trust");
        crate::sys::private::create_new_dir(&trust).unwrap();
        let id = Arc::new(Identity::generate().unwrap());
        lock(world).roster.push((id.id(), name.to_owned(), role));
        let (approvals, shared) = open_shared(world, &dir, &id, role);
        Node {
            id,
            approvals,
            shared,
            dir,
        }
    }

    // the shared storage of a node as a fresh process sees it: nothing in memory, only what it stored
    fn open_shared(
        world: &Arc<Mutex<World>>,
        dir: &Dir,
        id: &Arc<Identity>,
        role: &'static str,
    ) -> (Arc<Approvals>, Arc<Shared>) {
        let (approvals, shared) = shared_over(world, dir, id, role);
        (approvals, Arc::new(shared))
    }

    fn shared_over(
        world: &Arc<Mutex<World>>,
        dir: &Dir,
        id: &Arc<Identity>,
        role: &'static str,
    ) -> (Arc<Approvals>, Shared) {
        let approvals = Approvals::load(&dir.0.join("trust"))
            .unwrap()
            .in_project(SERVER, PROJECT);
        let store = Arc::new(Fake {
            world: world.clone(),
            me: id.id(),
            role,
        });
        let mut shared = Shared::new(
            store,
            PROJECT,
            id.clone(),
            approvals.clone(),
            dir.0.join("spool"),
        )
        .with_pause(Arc::new(|_| {}));
        shared.range_len = 64 << 10;
        (approvals, shared)
    }

    fn approval_of(of: &Node) -> Approval {
        Approval {
            key: of.id.id(),
            public: of.id.public.clone(),
            ceiling: Ceiling::Editor,
            name: Name::new("peer").unwrap(),
            added_unix: 1,
            via: Via::Sas,
        }
    }

    fn approve(by: &Node, of: &Node) {
        by.approvals.approve(approval_of(of)).unwrap();
    }

    #[derive(Default)]
    struct Declines(AtomicUsize);

    impl KeyApprover for Declines {
        fn approve(&self, _: &PeerKey, _: &Name) -> bool {
            self.0.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    // a front end whose user accepts the short code of every machine in `known`
    struct Grants {
        approvals: Arc<Approvals>,
        known: Vec<PublicKeys>,
        asked: AtomicUsize,
    }

    impl KeyApprover for Grants {
        fn approve(&self, who: &PeerKey, name: &Name) -> bool {
            self.asked.fetch_add(1, Ordering::Relaxed);
            let Some(public) = self.known.iter().find(|p| p.id() == *who) else {
                return false;
            };
            self.approvals
                .approve(Approval {
                    key: *who,
                    public: public.clone(),
                    ceiling: Ceiling::Editor,
                    name: name.clone(),
                    added_unix: 2,
                    via: Via::Sas,
                })
                .is_ok()
        }
    }

    fn keeper(n: &Node) -> Keeper {
        Keeper::new(n.shared.clone(), Arc::new(Declines::default()))
    }

    fn bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn put(n: &Node, name: &str, data: &[u8]) -> Offer {
        n.shared
            .put_reader(
                data,
                Name::new(name).unwrap(),
                0o644,
                Scope::Project,
                Keep::Retention,
            )
            .unwrap()
    }

    fn out_dir(n: &Node) -> PathBuf {
        let d = n.dir.0.join("out");
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn names_in(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    // two machines that approved each other, with the key made and handed out
    fn pair(part: u64) -> (Arc<Mutex<World>>, Node, Node) {
        let w = world(part);
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        approve(&a, &b);
        approve(&b, &a);
        keeper(&a).tick().unwrap();
        assert_eq!(
            keeper(&b).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 1 }]
        );
        (w, a, b)
    }

    #[test]
    fn a_file_round_trips_between_two_approved_machines_in_many_parts() {
        let w = world(256 << 10);
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        approve(&a, &b);
        approve(&b, &a);
        let ev = keeper(&a).tick().unwrap();
        assert_eq!(
            ev,
            vec![
                KeeperEvent::Created { epoch: 1 },
                KeeperEvent::Repaired { count: 1 },
                KeeperEvent::Ready { epoch: 1 }
            ]
        );
        assert_eq!(
            keeper(&b).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 1 }]
        );

        let data = bytes(3 * (1 << 20) + 12_345, 7);
        let src = a.dir.0.join("report.bin");
        fs::write(&src, &data).unwrap();
        let offer = a
            .shared
            .put_path(&src, None, Scope::Project, Keep::Retention)
            .unwrap();
        assert_eq!(offer.name.as_str(), "report.bin");
        assert_eq!(offer.size, data.len() as u64);
        assert_eq!(offer.hash, *blake3::hash(&data).as_bytes());
        assert_eq!(offer.publisher, a.id.id().0);
        let parts = ciphertext_len(data.len() as u64)
            .unwrap()
            .div_ceil(256 << 10) as usize;
        let mut puts = lock(&w).part_puts.clone();
        puts.sort_unstable();
        assert_eq!(
            puts,
            (1..=parts as u32).collect::<Vec<_>>(),
            "every part once"
        );
        assert!(
            !a.dir.0.join("spool").exists(),
            "a file is sealed as its parts are sent, never into the spool"
        );

        let listed = b.shared.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name(), Some("report.bin"));
        assert!(listed[0].ready && !listed[0].mine);
        assert_eq!(listed[0].offer().unwrap(), offer);

        let out = out_dir(&b);
        let got = b
            .shared
            .get("report", &Dest::Into(out.clone()), false)
            .unwrap();
        assert_eq!(got, out.join("report.bin"));
        assert_eq!(fs::read(&got).unwrap(), data);
        assert_eq!(names_in(&out), vec!["report.bin"]);
        let ranges = listed[0].size.div_ceil(64 << 10) as u32;
        assert_eq!(lock(&w).body_calls, ranges, "fetched in ranges");
    }

    #[test]
    fn an_interrupted_upload_resumes_from_the_parts_already_acknowledged() {
        let (w, a, b) = pair(64 << 10);
        let data = bytes(300 << 10, 3);
        lock(&w).fail_part.insert(3, 100);
        let mut p = a
            .shared
            .prepare(&data[..], Name::new("big").unwrap(), 0o644, Scope::Temp)
            .unwrap();
        let e = a.shared.upload(&mut p).unwrap_err();
        assert!(matches!(e, Error::Api(SharedError::Transport(_))), "{e}");
        assert!(!p.done.contains(&3));
        assert!(p.parts_done() >= 1);
        let first: Vec<u32> = lock(&w).part_puts.clone();

        lock(&w).fail_part.clear();
        let done = a.shared.upload(&mut p).unwrap();
        assert_eq!(done.state, "ready");
        let puts = lock(&w).part_puts.clone();
        let parts = p.size.div_ceil(64 << 10) as u32;
        for n in 1..=parts {
            assert_eq!(
                puts.iter().filter(|x| **x == n).count(),
                1,
                "part {n} sent once"
            );
        }
        assert!(puts.starts_with(&first));

        let out = out_dir(&b);
        let got = b.shared.get(p.id(), &Dest::Into(out), false).unwrap();
        assert_eq!(fs::read(got).unwrap(), data);
    }

    fn file_with(n: &Node, name: &str, data: &[u8]) -> File {
        let path = n.dir.0.join(name);
        fs::write(&path, data).unwrap();
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap()
    }

    #[test]
    fn an_interrupted_file_upload_resumes_by_sealing_the_same_bytes_again() {
        let (w, a, b) = pair(64 << 10);
        let data = bytes(3 * CHUNK + 4_321, 11);
        lock(&w).fail_part.insert(5, 100);
        let f = file_with(&a, "src.bin", &data);
        let mut p = a
            .shared
            .prepare_file(f, Name::new("big").unwrap(), 0o644, Scope::Temp)
            .unwrap();
        assert_eq!(p.content_hash, None, "nothing is sealed before the upload");
        let e = a.shared.upload(&mut p).unwrap_err();
        assert!(matches!(e, Error::Api(SharedError::Transport(_))), "{e}");
        assert!(!p.done.contains(&5));
        let first: Vec<u32> = lock(&w).part_puts.clone();
        assert!(!first.is_empty());

        lock(&w).fail_part.clear();
        let done = a.shared.upload(&mut p).unwrap();
        assert_eq!(done.state, "ready");
        let puts = lock(&w).part_puts.clone();
        for n in 1..=p.size.div_ceil(64 << 10) as u32 {
            assert_eq!(
                puts.iter().filter(|x| **x == n).count(),
                1,
                "part {n} sent once"
            );
        }
        assert!(!a.dir.0.join("spool").exists());
        let out = out_dir(&b);
        let got = b.shared.get(p.id(), &Dest::Into(out), false).unwrap();
        assert_eq!(fs::read(got).unwrap(), data);
    }

    #[test]
    fn a_file_changed_after_it_was_hashed_is_never_sealed_past_the_change() {
        let (w, a, _b) = pair(64 << 10);
        let data = bytes(4 * CHUNK + 99, 13);
        let mut f = file_with(&a, "moving.bin", &data);
        let p = a
            .shared
            .prepare_file(
                f.try_clone().unwrap(),
                Name::new("moving").unwrap(),
                0o644,
                Scope::Temp,
            )
            .unwrap();
        // chunk 2 changes after the meta was sealed with its hash
        f.seek(SeekFrom::Start(2 * CHUNK as u64 + 7)).unwrap();
        f.write_all(b"changed").unwrap();
        let e = a.shared.put_prepared(p, Keep::Retention).unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{e}");
        let changed_at =
            (crate::crypto::shared::HEADER_LEN + 2 * crate::crypto::shared::CHUNK_CT) as u64;
        let last_safe = (changed_at / (64 << 10)) as u32;
        let puts = lock(&w).part_puts.clone();
        assert!(
            puts.iter().all(|n| *n <= last_safe),
            "a part holding the changed chunk went out: {puts:?}"
        );
        assert!(lock(&w).objects.is_empty(), "the failed upload is removed");
    }

    #[test]
    fn a_file_that_grows_or_shrinks_after_it_was_hashed_is_refused() {
        for grow in [true, false] {
            let (w, a, _b) = pair(64 << 10);
            let data = bytes(2 * CHUNK + 10, 17);
            let f = file_with(&a, "size.bin", &data);
            let p = a
                .shared
                .prepare_file(
                    f.try_clone().unwrap(),
                    Name::new("size").unwrap(),
                    0o644,
                    Scope::Temp,
                )
                .unwrap();
            let len = data.len() as u64;
            f.set_len(if grow { len + 1 } else { len - 1 }).unwrap();
            let e = a.shared.put_prepared(p, Keep::Retention).unwrap_err();
            assert!(matches!(e, Error::Integrity(_)), "grow={grow}: {e}");
            assert!(lock(&w).objects.is_empty());
        }
    }

    #[test]
    fn a_download_that_breaks_off_resumes_with_a_range() {
        let (w, a, b) = pair(1 << 20);
        let data = bytes(200 << 10, 9);
        put(&a, "cut.bin", &data);
        lock(&w).cut_bodies = 2;
        let out = out_dir(&b);
        let got = b.shared.get("cut.bin", &Dest::Into(out), false).unwrap();
        assert_eq!(fs::read(got).unwrap(), data);
        let ranges = ciphertext_len(data.len() as u64)
            .unwrap()
            .div_ceil(64 << 10) as u32;
        // a resume asks for a full range from where the body broke off, so the ranges drift by up to a cut each
        let calls = lock(&w).body_calls;
        assert!(
            (ranges + 1..=ranges + 2).contains(&calls),
            "{calls} calls for {ranges} ranges"
        );
    }

    #[test]
    fn tampered_ciphertext_is_refused_and_leaves_nothing_behind() {
        let (w, a, b) = pair(1 << 20);
        let data = bytes(100 << 10, 1);
        let offer = put(&a, "t.bin", &data);
        {
            let mut g = lock(&w);
            let o = g.objects.get_mut(&offer.id.to_hex()).unwrap();
            o.body[5000] ^= 1;
        }
        let out = out_dir(&b);
        let e = b
            .shared
            .get("t.bin", &Dest::Into(out.clone()), false)
            .unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{e}");
        assert!(names_in(&out).is_empty(), "no partial or temp file stays");

        // a server that also rewrites the recorded hash still cannot forge the content
        {
            let mut g = lock(&w);
            let o = g.objects.get_mut(&offer.id.to_hex()).unwrap();
            o.hash = hex(blake3::hash(&o.body).as_bytes());
        }
        let e = b
            .shared
            .get("t.bin", &Dest::Into(out.clone()), false)
            .unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{e}");
        assert!(names_in(&out).is_empty());
    }

    #[test]
    fn meta_or_a_file_key_moved_onto_another_object_does_not_open() {
        let (w, a, b) = pair(1 << 20);
        let one = put(&a, "one", b"first").id.to_hex();
        let two = put(&a, "two", b"second").id.to_hex();
        {
            let mut g = lock(&w);
            let m1 = g.objects[&one].meta.clone();
            let f2 = g.objects[&two].fk_wrap.clone();
            g.objects.get_mut(&two).unwrap().meta = m1;
            g.objects.get_mut(&one).unwrap().fk_wrap = f2;
        }
        for e in b.shared.list().unwrap() {
            assert!(matches!(e.content, Content::Locked(Lock::Damaged)), "{e:?}");
            assert_eq!(e.name(), None);
        }
        let e = b
            .shared
            .get(&two, &Dest::Into(out_dir(&b)), false)
            .unwrap_err();
        assert!(
            matches!(
                &e,
                Error::Locked {
                    lock: Lock::Damaged,
                    ..
                }
            ),
            "{e}"
        );
    }

    #[test]
    fn a_machine_without_the_epoch_key_lists_objects_as_locked() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let c = node(&w, "c", "editor");
        let ev = keeper(&a).tick().unwrap();
        assert!(ev.contains(&KeeperEvent::NeedsApproval {
            who: c.id.id(),
            name: Name::new("c").unwrap()
        }));
        let id = put(&a, "secret.txt", b"only for approved machines")
            .id
            .to_hex();
        assert_eq!(keeper(&c).tick().unwrap(), vec![KeeperEvent::Waiting]);
        let listed = c.shared.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(matches!(
            listed[0].content,
            Content::Locked(Lock::NoKey { epoch: 1 })
        ));
        assert_eq!(listed[0].name(), None);
        assert!(listed[0].offer().is_none());
        let out = out_dir(&c);
        let e = c
            .shared
            .get(&id, &Dest::Into(out.clone()), false)
            .unwrap_err();
        assert!(
            matches!(
                &e,
                Error::Locked {
                    lock: Lock::NoKey { epoch: 1 },
                    ..
                }
            ),
            "{e}"
        );
        assert!(matches!(
            c.shared.get("secret.txt", &Dest::Into(out), false),
            Err(Error::NoMatch(_))
        ));
        let e = c
            .shared
            .put_reader(
                &b"x"[..],
                Name::new("x").unwrap(),
                0,
                Scope::Temp,
                Keep::Retention,
            )
            .unwrap_err();
        assert!(matches!(e, Error::NoKey { epoch: 1 }), "{e}");
    }

    fn entry(id: &str, name: Option<&str>) -> Entry {
        let obj = parse_obj_hex(id).unwrap();
        Entry {
            id: id.to_owned(),
            obj,
            scope: Scope::Project,
            ready: true,
            size: 1,
            epoch: 1,
            content_hash: None,
            created_at: String::new(),
            expires_at: None,
            publisher_key: None,
            publisher_name: None,
            mine: true,
            content: match name {
                Some(n) => Content::Open(Meta {
                    name: Name::new(n).unwrap(),
                    plain_size: 1,
                    blake3_plain: [0; 32],
                    mode: 0,
                    created: 0,
                    publisher: [0; 32],
                }),
                None => Content::Locked(Lock::NoKey { epoch: 1 }),
            },
            fk: None,
        }
    }

    #[test]
    fn names_resolve_by_id_exact_name_and_unique_prefix() {
        let ids = [
            "abcd0000000000000000000000000000",
            "abce0000000000000000000000000000",
            "12340000000000000000000000000000",
            "99990000000000000000000000000000",
        ];
        let all = vec![
            entry(ids[0], Some("app")),
            entry(ids[1], Some("app.log")),
            entry(ids[2], Some("report.pdf")),
            entry(ids[3], None),
        ];
        assert_eq!(
            resolve(&all, ids[3]).unwrap().id,
            ids[3],
            "a locked object by its id"
        );
        assert_eq!(
            resolve(&all, "app").unwrap().id,
            ids[0],
            "an exact name beats a prefix"
        );
        assert_eq!(resolve(&all, "rep").unwrap().id, ids[2]);
        assert_eq!(resolve(&all, "1234").unwrap().id, ids[2], "an id prefix");
        assert_eq!(resolve(&all, " report.pdf ").unwrap().id, ids[2]);
        match resolve(&all, "ap") {
            Err(Error::Ambiguous(_, hits)) => assert_eq!(hits.len(), 2),
            other => panic!("{other:?}"),
        }
        match resolve(&all, "abc") {
            Err(Error::NoMatch(_)) => {}
            other => panic!("a three digit id prefix is too short: {other:?}"),
        }
        assert!(matches!(resolve(&all, "abcd"), Ok(e) if e.id == ids[0]));
        assert!(matches!(resolve(&all, "abc0"), Err(Error::NoMatch(_))));
        assert!(matches!(resolve(&all, ""), Err(Error::NoMatch(_))));
        let twins = vec![entry(ids[0], Some("same")), entry(ids[1], Some("same"))];
        assert!(matches!(resolve(&twins, "same"), Err(Error::Ambiguous(..))));
    }

    #[test]
    fn downloads_never_overwrite_or_follow_what_is_already_there() {
        let (_w, a, b) = pair(1 << 20);
        put(&a, "note.txt", b"new text");
        let out = out_dir(&b);
        fs::write(out.join("note.txt"), b"old").unwrap();
        let e = b
            .shared
            .get("note.txt", &Dest::Into(out.clone()), false)
            .unwrap_err();
        assert!(
            matches!(&e, Error::Exists(p) if *p == out.join("note.txt")),
            "{e}"
        );
        assert_eq!(fs::read(out.join("note.txt")).unwrap(), b"old");
        assert_eq!(names_in(&out), vec!["note.txt"]);
        b.shared
            .get("note.txt", &Dest::Into(out.clone()), true)
            .unwrap();
        assert_eq!(fs::read(out.join("note.txt")).unwrap(), b"new text");
        assert_eq!(names_in(&out), vec!["note.txt"]);

        let exact = out.join("renamed.txt");
        assert_eq!(
            b.shared
                .get("note", &Dest::At(exact.clone()), false)
                .unwrap(),
            exact
        );
        assert_eq!(fs::read(&exact).unwrap(), b"new text");
        let up = b
            .shared
            .get("note", &Dest::At(out.join("missing").join("..")), false);
        #[cfg(unix)]
        assert!(matches!(up, Err(Error::BadName(_))), "{up:?}");
        // win32 resolves `missing\..` by its text to `out`, where note.txt is already
        #[cfg(windows)]
        assert!(matches!(up, Err(Error::Exists(_))), "{up:?}");

        put(&a, "a\\b", b"backslash");
        assert!(matches!(
            b.shared.get("a\\b", &Dest::Into(out.clone()), false),
            Err(Error::BadName(_))
        ));
        assert_eq!(names_in(&out), vec!["note.txt", "renamed.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_destination_is_replaced_and_never_written_through() {
        let (_w, a, b) = pair(1 << 20);
        put(&a, "link.txt", b"shared");
        let out = out_dir(&b);
        let outside = b.dir.0.join("outside.txt");
        fs::write(&outside, b"keep me").unwrap();
        std::os::unix::fs::symlink(&outside, out.join("link.txt")).unwrap();
        let e = b
            .shared
            .get("link.txt", &Dest::Into(out.clone()), false)
            .unwrap_err();
        assert!(matches!(e, Error::Exists(_)), "{e}");
        b.shared
            .get("link.txt", &Dest::Into(out.clone()), true)
            .unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"keep me");
        let md = fs::symlink_metadata(out.join("link.txt")).unwrap();
        assert!(md.file_type().is_file());
        assert_eq!(fs::read(out.join("link.txt")).unwrap(), b"shared");

        // a dangling link is refused as well, so nothing is created where it points
        let target = b.dir.0.join("planted.txt");
        std::os::unix::fs::symlink(&target, out.join("dangling.txt")).unwrap();
        assert!(matches!(
            b.shared
                .get("link.txt", &Dest::At(out.join("dangling.txt")), false),
            Err(Error::Exists(_))
        ));
        assert!(fs::symlink_metadata(&target).is_err());
    }

    #[test]
    fn the_first_editor_creates_epoch_one_and_a_viewer_never_does() {
        let w = world(1 << 20);
        let v = node(&w, "v", "viewer");
        assert_eq!(keeper(&v).tick().unwrap(), vec![KeeperEvent::Waiting]);
        assert!(lock(&w).epochs.is_empty());

        let o = node(&w, "o", "owner");
        approve(&o, &v);
        approve(&v, &o);
        let ev = keeper(&o).tick().unwrap();
        assert_eq!(
            ev,
            vec![
                KeeperEvent::Created { epoch: 1 },
                KeeperEvent::Repaired { count: 1 },
                KeeperEvent::Ready { epoch: 1 }
            ]
        );
        assert_eq!(
            keeper(&o).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 1 }],
            "nothing left to do"
        );
        assert_eq!(
            keeper(&v).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 1 }]
        );
        put(&o, "for-viewers", b"read me");
        let out = out_dir(&v);
        assert_eq!(
            fs::read(v.shared.get("for", &Dest::Into(out), false).unwrap()).unwrap(),
            b"read me"
        );
    }

    #[test]
    fn repair_wraps_only_for_approved_machines_and_asks_once_about_the_rest() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        let c = node(&w, "c", "editor");
        let d = node(&w, "d", "editor");
        approve(&a, &b);
        approve(&a, &d);
        a.approvals
            .deny(&d.id.id(), Name::new("d").unwrap(), 5)
            .unwrap();
        let asked = Arc::new(Declines::default());
        let mut k = Keeper::new(a.shared.clone(), asked.clone());
        let ev = k.tick().unwrap();
        assert!(ev.contains(&KeeperEvent::Repaired { count: 1 }), "{ev:?}");
        assert!(ev.contains(&KeeperEvent::NeedsApproval {
            who: c.id.id(),
            name: Name::new("c").unwrap()
        }));
        assert!(
            ev.iter()
                .any(|e| matches!(e, KeeperEvent::Refused { reason } if reason.contains("denied")))
        );
        assert_eq!(ev.last(), Some(&KeeperEvent::Ready { epoch: 1 }));
        let holders: BTreeSet<[u8; 32]> = lock(&w).wraps.keys().map(|(_, r)| *r).collect();
        assert_eq!(holders, BTreeSet::from([a.id.id().0, b.id.id().0]));
        assert_eq!(asked.0.load(Ordering::Relaxed), 1);

        let ev = k.tick().unwrap();
        assert!(ev.contains(&KeeperEvent::NeedsApproval {
            who: c.id.id(),
            name: Name::new("c").unwrap()
        }));
        assert_eq!(
            asked.0.load(Ordering::Relaxed),
            1,
            "a declined machine is not asked again"
        );

        // approved later through any other path, it is wrapped without a prompt
        approve(&a, &c);
        let ev = k.tick().unwrap();
        assert!(ev.contains(&KeeperEvent::Repaired { count: 1 }), "{ev:?}");
        assert_eq!(asked.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn an_approval_granted_through_the_front_end_hands_out_the_key() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let c = node(&w, "c", "editor");
        let grants = Arc::new(Grants {
            approvals: a.approvals.clone(),
            known: vec![c.id.public.clone()],
            asked: AtomicUsize::new(0),
        });
        let ev = Keeper::new(a.shared.clone(), grants.clone())
            .tick()
            .unwrap();
        assert!(ev.contains(&KeeperEvent::Repaired { count: 1 }), "{ev:?}");
        assert_eq!(grants.asked.load(Ordering::Relaxed), 1);
        put(&a, "hello", b"world");

        // c has not approved a yet: its wrap is refused until the user compares the code on c too
        let ev = keeper(&c).tick().unwrap();
        assert!(
            ev.iter().any(|e| matches!(e, KeeperEvent::Refused { .. })),
            "{ev:?}"
        );
        assert!(ev.contains(&KeeperEvent::NeedsApproval {
            who: a.id.id(),
            name: Name::new(&a.id.id().fpr_hex()).unwrap()
        }));
        assert_eq!(ev.last(), Some(&KeeperEvent::Waiting));
        let back = Arc::new(Grants {
            approvals: c.approvals.clone(),
            known: vec![a.id.public.clone()],
            asked: AtomicUsize::new(0),
        });
        let ev = Keeper::new(c.shared.clone(), back).tick().unwrap();
        assert_eq!(ev.last(), Some(&KeeperEvent::Ready { epoch: 1 }), "{ev:?}");
        let out = out_dir(&c);
        assert_eq!(
            fs::read(c.shared.get("hello", &Dest::Into(out), false).unwrap()).unwrap(),
            b"world"
        );
    }

    #[test]
    fn rotation_moves_every_file_key_to_a_new_epoch_and_drops_the_removed_machine() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        let c = node(&w, "c", "editor");
        for (x, y) in [(&a, &b), (&a, &c), (&b, &a), (&c, &a)] {
            approve(x, y);
        }
        keeper(&a).tick().unwrap();
        assert_eq!(
            keeper(&b).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 1 }]
        );
        assert_eq!(
            keeper(&c).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 1 }]
        );
        put(&a, "one", b"1");
        put(&a, "two", b"22");

        lock(&w).remove(&c.id.id());
        let e = a
            .shared
            .put_reader(
                &b"x"[..],
                Name::new("x").unwrap(),
                0,
                Scope::Temp,
                Keep::Retention,
            )
            .unwrap_err();
        assert!(matches!(e, Error::Api(SharedError::RotateRequired)), "{e}");

        let mut k = keeper(&a);
        let ev = k
            .on_peer_text(&format!(r#"{{"t":"shared_rotate","project":"{PROJECT}"}}"#))
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            vec![
                KeeperEvent::Rotated {
                    epoch: 2,
                    rewrapped: 2
                },
                KeeperEvent::Repaired { count: 1 },
                KeeperEvent::Ready { epoch: 2 }
            ]
        );
        {
            let g = lock(&w);
            assert_eq!(
                g.epochs,
                BTreeSet::from([2]),
                "the unused old epoch is gone"
            );
            for o in g.objects.values() {
                let raw = STANDARD.decode(&o.fk_wrap).unwrap();
                assert_eq!((o.epoch, fk_wrap_epoch(&raw)), (2, Some(2)));
            }
            let holders: BTreeSet<[u8; 32]> = g.wraps.keys().map(|(_, r)| *r).collect();
            assert_eq!(holders, BTreeSet::from([a.id.id().0, b.id.id().0]));
        }
        assert_eq!(
            keeper(&b).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 2 }]
        );
        let out = out_dir(&b);
        assert_eq!(
            fs::read(b.shared.get("two", &Dest::Into(out), false).unwrap()).unwrap(),
            b"22"
        );
        assert!(c.shared.list().unwrap().iter().all(|e| e.name().is_none()));
        put(&b, "after", b"new epoch");
    }

    #[test]
    fn a_put_after_another_machine_rotated_is_sealed_under_the_new_epoch() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        let c = node(&w, "c", "editor");
        for (x, y) in [(&a, &b), (&b, &a), (&b, &c)] {
            approve(x, y);
        }
        keeper(&b).tick().unwrap();
        keeper(&a).tick().unwrap();
        put(&a, "before", b"epoch one");
        lock(&w).remove(&c.id.id());
        keeper(&b).tick().unwrap();
        let offer = put(&a, "after", b"epoch two");
        assert_eq!(lock(&w).objects[&offer.id.to_hex()].epoch, 2);
    }

    #[test]
    fn a_wrap_from_an_unapproved_machine_is_never_trusted() {
        let w = world(1 << 20);
        let m = node(&w, "m", "editor");
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        approve(&m, &b);
        approve(&b, &a);
        let ev = keeper(&m).tick().unwrap();
        assert!(ev.contains(&KeeperEvent::Repaired { count: 1 }), "{ev:?}");

        let ev = keeper(&b).tick().unwrap();
        assert!(ev.iter().any(
            |e| matches!(e, KeeperEvent::Refused { reason } if reason.contains("not approved"))
        ));
        assert!(ev.contains(&KeeperEvent::NeedsApproval {
            who: m.id.id(),
            name: Name::new(&m.id.id().fpr_hex()).unwrap()
        }));
        assert_eq!(ev.last(), Some(&KeeperEvent::Waiting));
        assert!(lock(&b.shared.ring).keys.is_empty());

        // the same wrap relabelled as coming from a machine b approved does not open
        {
            let mut g = lock(&w);
            let (_, wrap) = g.wraps[&(1, b.id.id().0)].clone();
            let mut raw = STANDARD.decode(&wrap).unwrap();
            raw[5..37].copy_from_slice(&a.id.id().0);
            g.wraps
                .insert((1, b.id.id().0), (a.id.id().0, STANDARD.encode(&raw)));
        }
        let ev = keeper(&b).tick().unwrap();
        assert!(
            ev.iter().any(
                |e| matches!(e, KeeperEvent::Refused { reason } if reason.contains("does not open"))
            ),
            "{ev:?}"
        );
        assert_eq!(ev.last(), Some(&KeeperEvent::Waiting));

        // and one whose listing names another wrapper than the wrap itself is ignored outright
        {
            let mut g = lock(&w);
            let wrap = g.wraps[&(1, b.id.id().0)].1.clone();
            let mut raw = STANDARD.decode(&wrap).unwrap();
            raw[5..37].copy_from_slice(&m.id.id().0);
            g.wraps
                .insert((1, b.id.id().0), (a.id.id().0, STANDARD.encode(&raw)));
        }
        let st = b.shared.refresh_keys().unwrap();
        assert!(!st.held);
        assert_eq!(st.refused[0].standing, WrapperStanding::Malformed);
    }

    #[test]
    fn a_machine_approved_for_another_project_is_asked_about_and_never_handed_the_key() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let m = node(&w, "m", "editor");
        // approved here for another project and as lan trust, but never for this one
        a.approvals
            .in_project(SERVER, "prj_other")
            .approve(approval_of(&m))
            .unwrap();
        Approvals::load(&a.dir.0.join("trust"))
            .unwrap()
            .approve(approval_of(&m))
            .unwrap();
        // and for a project of the same id on another server
        a.approvals
            .in_project("evil.example", PROJECT)
            .approve(approval_of(&m))
            .unwrap();
        let asked = Arc::new(Declines::default());
        let ev = Keeper::new(a.shared.clone(), asked.clone()).tick().unwrap();
        assert!(ev.contains(&KeeperEvent::NeedsApproval {
            who: m.id.id(),
            name: Name::new("m").unwrap()
        }));
        assert_eq!(
            asked.0.load(Ordering::Relaxed),
            1,
            "asked, not wrapped silently"
        );
        assert!(!lock(&w).wraps.contains_key(&(1, m.id.id().0)));
    }

    #[test]
    fn a_wrap_planted_by_a_machine_approved_for_another_project_does_not_open() {
        let (w, a, b) = pair(1 << 20);
        let m = node(&w, "m", "editor");
        b.approvals
            .in_project(SERVER, "prj_other")
            .approve(approval_of(&m))
            .unwrap();
        let planted = crate::crypto::shared::ProjectKey::generate().unwrap();
        let wrap = wrap_key(&m.id, &b.id.public, PROJECT, 2, &planted).unwrap();
        {
            let mut g = lock(&w);
            g.epochs.insert(2);
            g.wraps
                .insert((2, b.id.id().0), (m.id.id().0, STANDARD.encode(&wrap)));
        }
        let st = b.shared.refresh_keys().unwrap();
        assert!(!st.held);
        assert_eq!(st.refused.len(), 1);
        assert_eq!(st.refused[0].standing, WrapperStanding::Unknown);
        assert!(b.shared.key(2).is_none());
        let e = b
            .shared
            .put_reader(
                &b"x"[..],
                Name::new("x").unwrap(),
                0,
                Scope::Temp,
                Keep::Retention,
            )
            .unwrap_err();
        assert!(matches!(e, Error::NoKey { epoch: 2 }), "{e}");
        drop(a);
    }

    #[test]
    fn a_server_that_names_an_older_epoch_gets_nothing_sealed_or_rotated() {
        let (w, a, b) = pair(1 << 20);
        lock(&w).rotate = true;
        let ev = keeper(&a).tick().unwrap();
        assert!(ev.contains(&KeeperEvent::Ready { epoch: 2 }), "{ev:?}");
        assert_eq!(
            keeper(&b).tick().unwrap(),
            vec![KeeperEvent::Ready { epoch: 2 }]
        );

        // the server forgets epoch 2 and names epoch 1, whose key a removed machine may still hold
        {
            let mut g = lock(&w);
            g.epochs = BTreeSet::from([1]);
            g.wraps.retain(|(e, _), _| *e == 1);
        }
        let e = b
            .shared
            .put_reader(
                &b"x"[..],
                Name::new("x").unwrap(),
                0,
                Scope::Temp,
                Keep::Retention,
            )
            .unwrap_err();
        assert!(
            matches!(&e, Error::Integrity(m) if m.contains("already held epoch 2")),
            "{e}"
        );
        assert!(lock(&w).objects.is_empty());

        // a fresh process remembers the epoch it held
        let (_, again) = open_shared(&w, &b.dir, &b.id, "editor");
        let e = again
            .put_reader(
                &b"x"[..],
                Name::new("x").unwrap(),
                0,
                Scope::Temp,
                Keep::Retention,
            )
            .unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{e}");
        assert!(lock(&w).objects.is_empty());

        // and its keeper neither rotates into an epoch that exists nor starts over at epoch one
        lock(&w).rotate = true;
        let ev = Keeper::new(again.clone(), Arc::new(Declines::default()))
            .tick()
            .unwrap();
        assert!(
            matches!(ev.as_slice(), [KeeperEvent::Refused { reason }] if reason.contains("epoch 2")),
            "{ev:?}"
        );
        assert_eq!(lock(&w).epochs, BTreeSet::from([1]));
        {
            let mut g = lock(&w);
            g.epochs.clear();
            g.wraps.clear();
            g.rotate = false;
        }
        let ev = Keeper::new(again, Arc::new(Declines::default()))
            .tick()
            .unwrap();
        assert!(
            matches!(ev.as_slice(), [KeeperEvent::Refused { .. }]),
            "{ev:?}"
        );
        assert!(lock(&w).epochs.is_empty());
    }

    #[test]
    fn a_key_handed_over_outlives_the_machine_that_handed_it_over() {
        let (w, a, b) = pair(1 << 20);
        assert_eq!(
            lock(&w).wraps[&(1, b.id.id().0)].0,
            b.id.id().0,
            "b stored its own copy of the key a gave it"
        );
        put(&a, "kept", b"still here");
        lock(&w).remove(&a.id.id());
        let (_, fresh) = open_shared(&w, &b.dir, &b.id, "editor");
        let out = out_dir(&b);
        assert_eq!(
            fs::read(fresh.get("kept", &Dest::Into(out), false).unwrap()).unwrap(),
            b"still here"
        );
    }

    #[test]
    fn a_refused_own_copy_is_asked_for_again_only_after_a_while() {
        let w = world(1 << 20);
        lock(&w).keep_foreign = true;
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        approve(&a, &b);
        approve(&b, &a);
        keeper(&a).tick().unwrap();
        let mut k = keeper(&b);
        assert_eq!(k.tick().unwrap(), vec![KeeperEvent::Ready { epoch: 1 }]);
        assert_eq!(k.tick().unwrap(), vec![KeeperEvent::Ready { epoch: 1 }]);
        assert_eq!(lock(&w).self_wrap_posts, 1);
        assert_eq!(lock(&w).wraps[&(1, b.id.id().0)].0, a.id.id().0);
        match Instant::now().checked_sub(SELF_WRAP_EVERY) {
            Some(then) => k.self_wrapped.insert(1, then),
            None => k.self_wrapped.remove(&1),
        };
        k.tick().unwrap();
        assert_eq!(lock(&w).self_wrap_posts, 2);
    }

    #[test]
    fn denying_a_machine_that_holds_the_key_starts_a_new_epoch_here() {
        let (w, a, b) = pair(1 << 20);
        put(&a, "old", b"under epoch one");
        a.approvals
            .deny(&b.id.id(), Name::new("b").unwrap(), now_unix())
            .unwrap();
        // a server that only rotates on its own flag refuses, and says so once
        let mut k = keeper(&a);
        let ev = k.tick().unwrap();
        assert!(
            ev.contains(&KeeperEvent::Refused {
                reason: DENY_ROTATE_REFUSED.into()
            }),
            "{ev:?}"
        );
        assert_eq!(lock(&w).epochs, BTreeSet::from([1]));
        assert_eq!(k.tick().unwrap(), vec![KeeperEvent::Ready { epoch: 1 }]);

        lock(&w).rotate_on_request = true;
        let ev = keeper(&a).tick().unwrap();
        assert!(
            ev.contains(&KeeperEvent::Rotated {
                epoch: 2,
                rewrapped: 1
            }),
            "{ev:?}"
        );
        assert!(
            !lock(&w).wraps.contains_key(&(2, b.id.id().0)),
            "b gets no new key"
        );
        let ev = keeper(&a).tick().unwrap();
        assert_eq!(ev.last(), Some(&KeeperEvent::Ready { epoch: 2 }), "{ev:?}");
        assert!(
            !ev.iter().any(|e| matches!(e, KeeperEvent::Rotated { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn a_rotation_notice_for_another_project_or_garbage_is_ignored() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let mut k = keeper(&a);
        assert!(k.on_peer_text("not json").is_none());
        assert!(
            k.on_peer_text(r#"{"t":"shared_rotate","project":"other"}"#)
                .is_none()
        );
        assert!(
            k.on_peer_text(r#"{"t":"presence","project":"prj_shared_test"}"#)
                .is_none()
        );
        assert!(lock(&w).epochs.is_empty());
    }

    #[test]
    fn keep_sets_the_lifetime_once_the_upload_is_complete() {
        let (w, a, _b) = pair(1 << 20);
        let forever = a
            .shared
            .put_reader(
                &b"k"[..],
                Name::new("kept").unwrap(),
                0,
                Scope::Temp,
                Keep::Forever,
            )
            .unwrap();
        assert_eq!(forever.expires, None);
        let at = 1_900_000_000;
        let until = a
            .shared
            .put_reader(
                &b"u"[..],
                Name::new("until").unwrap(),
                0,
                Scope::Temp,
                Keep::Until(at),
            )
            .unwrap();
        assert_eq!(until.expires, Some(at));
        assert_eq!(
            lock(&w).objects[&until.id.to_hex()].expires.as_deref(),
            Some(rfc3339(at).as_str())
        );
        let e = a
            .shared
            .set_lifetime("kept", Some(Scope::Project), Keep::Retention)
            .unwrap();
        assert_eq!(e.scope, Scope::Project);
    }

    #[test]
    fn usage_settings_retention_and_delete() {
        let (w, a, b) = pair(1 << 20);
        put(&a, "gone", b"bye");
        let u = a.shared.usage().unwrap();
        assert_eq!((u.objects, u.ready_objects), (1, 1));
        assert_eq!(u.account, Some(SharedAccount { used: 1, quota: 2 }));
        assert_eq!(b.shared.usage().unwrap().account, None);
        assert_eq!(a.shared.set_retention(" age:7d ").unwrap(), "age:7d");
        assert_eq!(a.shared.settings().unwrap().retention, "age:7d");
        assert!(matches!(
            b.shared.set_retention("keep"),
            Err(Error::Api(SharedError::Forbidden(_)))
        ));
        assert_eq!(b.shared.delete("gone").unwrap().name(), Some("gone"));
        assert!(lock(&w).objects.is_empty());
        assert!(matches!(b.shared.delete("gone"), Err(Error::NoMatch(_))));
    }

    #[test]
    fn a_create_whose_answer_was_lost_carries_on_with_the_object_it_made() {
        let (w, a, b) = pair(PART_SIZE);
        lock(&w).lose_create = true;
        put(&a, "lost", b"made once");
        assert_eq!(lock(&w).objects.len(), 1);
        let out = out_dir(&b);
        assert_eq!(
            fs::read(b.shared.get("lost", &Dest::Into(out), false).unwrap()).unwrap(),
            b"made once"
        );
    }

    #[test]
    fn parts_the_server_reports_missing_are_sent_again() {
        let (w, a, b) = pair(64 << 10);
        lock(&w).forget_part = Some(2);
        let data = bytes(200 << 10, 5);
        put(&a, "again", &data);
        assert_eq!(lock(&w).forget_part, None);
        let out = out_dir(&b);
        assert_eq!(
            fs::read(b.shared.get("again", &Dest::Into(out), false).unwrap()).unwrap(),
            data
        );
    }

    #[test]
    fn an_upload_that_cannot_go_on_is_removed_from_the_server() {
        let (w, a, _b) = pair(64 << 10);
        lock(&w).fail_part.insert(1, 1_000_000);
        let e = a
            .shared
            .put_reader(
                &bytes(100 << 10, 2)[..],
                Name::new("f").unwrap(),
                0,
                Scope::Temp,
                Keep::Retention,
            )
            .unwrap_err();
        assert!(
            matches!(&e, Error::Api(SharedError::GaveUp { cause, .. }) if matches!(**cause, SharedError::Transport(_))),
            "{e}"
        );
        assert!(lock(&w).objects.is_empty());
        assert!(names_in(&a.dir.0.join("spool")).is_empty());
    }

    // a node's shared storage that records what it waits for and what it tells the person at the terminal
    struct Watched {
        shared: Shared,
        pauses: Arc<Mutex<Vec<Duration>>>,
        notices: Arc<Mutex<Vec<String>>>,
    }

    fn watched(w: &Arc<Mutex<World>>, n: &Node, role: &'static str) -> Watched {
        let (pauses, notices) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        );
        let (p, t) = (pauses.clone(), notices.clone());
        let (_, shared) = shared_over(w, &n.dir, &n.id, role);
        Watched {
            shared: shared
                .with_pause(Arc::new(move |d| lock(&p).push(d)))
                .with_notice(Arc::new(move |m| lock(&t).push(m.to_owned()))),
            pauses,
            notices,
        }
    }

    fn put_with(s: &Shared, data: &[u8]) -> Result<Offer, Error> {
        s.put_reader(
            data,
            Name::new("up").unwrap(),
            0o644,
            Scope::Temp,
            Keep::Retention,
        )
    }

    #[test]
    fn an_upload_cut_off_for_a_while_resumes_where_it_stopped_and_completes() {
        let (w, a, b) = pair(64 << 10);
        let data = bytes(300 << 10, 3);
        // two whole uploads of retries fail, the third gets through
        lock(&w).fail_part.insert(3, 14);
        let a2 = watched(&w, &a, "owner");
        let offer = put_with(&a2.shared, &data).unwrap();
        let notices = lock(&a2.notices).clone();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices.iter().all(|n| n.contains("resuming in")),
            "{notices:?}"
        );
        {
            let g = lock(&w);
            assert_eq!(g.objects.len(), 1, "the same object was kept and finished");
            assert_eq!(g.objects.keys().next().unwrap(), &offer.id.to_hex());
            for n in 1..=data.len().div_ceil(64 << 10) as u32 + 1 {
                assert!(
                    g.part_puts.iter().filter(|x| **x == n).count() <= 1,
                    "part {n} sent twice"
                );
            }
        }
        let out = out_dir(&b);
        let got = b
            .shared
            .get(&offer.id.to_hex(), &Dest::Into(out), false)
            .unwrap();
        assert_eq!(fs::read(got).unwrap(), data);
    }

    #[test]
    fn an_upload_that_makes_no_progress_is_given_up_after_its_budget_and_says_so() {
        let (w, a, _b) = pair(64 << 10);
        lock(&w).fail_part.insert(1, 1_000_000);
        let a2 = watched(&w, &a, "owner");
        let e = put_with(&a2.shared, &bytes(30 << 10, 4)).unwrap_err();
        let Error::Api(SharedError::GaveUp { waited_secs, cause }) = &e else {
            panic!("{e}");
        };
        assert!(
            (RESUME_BUDGET.as_secs()..RESUME_BUDGET.as_secs() + 60).contains(waited_secs),
            "{waited_secs}"
        );
        assert!(matches!(**cause, SharedError::Transport(_)));
        assert!(
            e.to_string().contains("of retrying without progress"),
            "{e}"
        );
        assert!(
            lock(&w).objects.is_empty(),
            "the given up upload holds no quota"
        );
        let notices = lock(&a2.notices).clone();
        assert_eq!(notices.len() as u32, RESUME_ANNOUNCED, "{notices:?}");
        let longest = lock(&a2.pauses).iter().max().copied().unwrap();
        assert!(longest <= RESUME_LONGEST, "{longest:?}");
    }

    #[test]
    fn progress_gives_an_upload_its_whole_budget_again() {
        let (w, a, _b) = pair(64 << 10);
        // parts 1 to 5, each failing for a while: every part that gets through is progress
        for n in 1..=5 {
            lock(&w).fail_part.insert(n, 200);
        }
        let a2 = watched(&w, &a, "owner");
        let offer = put_with(&a2.shared, &bytes(300 << 10, 6)).unwrap();
        assert_eq!(lock(&w).objects[&offer.id.to_hex()].state, "ready");
    }

    #[test]
    fn an_upload_the_server_refuses_for_good_is_removed_without_waiting() {
        let (w, a, _b) = pair(64 << 10);
        let data = bytes(2 * CHUNK + 10, 17);
        let f = file_with(&a, "size.bin", &data);
        let a2 = watched(&w, &a, "owner");
        let p = a2
            .shared
            .prepare_file(
                f.try_clone().unwrap(),
                Name::new("size").unwrap(),
                0o644,
                Scope::Temp,
            )
            .unwrap();
        f.set_len(data.len() as u64 + 1).unwrap();
        let e = a2.shared.put_prepared(p, Keep::Retention).unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{e}");
        assert!(lock(&w).objects.is_empty());
        assert!(lock(&a2.notices).is_empty() && lock(&a2.pauses).is_empty());
    }

    #[test]
    fn a_create_lost_while_the_network_is_down_is_recognised_when_the_upload_resumes() {
        let (w, a, _b) = pair(64 << 10);
        {
            let mut g = lock(&w);
            g.lose_create = true;
            g.create_down = TRIES - 1;
        }
        let a2 = watched(&w, &a, "owner");
        let offer = put_with(&a2.shared, &bytes(20 << 10, 8)).unwrap();
        let g = lock(&w);
        assert_eq!(g.objects.len(), 1);
        assert_eq!(g.objects[&offer.id.to_hex()].state, "ready");
        assert_eq!(lock(&a2.notices).len(), 1);
    }

    #[test]
    fn what_passes_is_resumed_and_what_does_not_is_not() {
        let api = |e: SharedError| Error::Api(e);
        assert_eq!(
            resume_hint(&api(SharedError::PartBusy)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            resume_hint(&api(SharedError::RateLimited {
                retry_after: Some(9)
            })),
            Some(Duration::from_secs(9))
        );
        let status = |n: u16| SharedError::Status {
            status: n,
            code: "x".into(),
            message: "m".into(),
        };
        assert!(resume_hint(&api(status(500))).is_some());
        assert!(resume_hint(&api(status(418))).is_none());
        for e in [
            api(SharedError::Forbidden("x".into())),
            api(SharedError::QuotaExceeded("x".into())),
            api(SharedError::TooLarge("x".into())),
            api(SharedError::NotFound("x".into())),
            api(SharedError::PlanRequired {
                pricing: "p".into(),
                message: "m".into(),
            }),
            Error::Integrity("x".into()),
        ] {
            assert!(resume_hint(&e).is_none(), "{e}");
        }
        assert_eq!(jittered(Duration::from_secs(4), 0), Duration::from_secs(4));
        assert_eq!(
            jittered(Duration::from_secs(4), 255),
            Duration::from_secs(3)
        );
    }

    // an owner whose machine remembers `mark` while the restored server holds only epoch 1
    fn restored(mark: u32) -> (Arc<Mutex<World>>, Node, Arc<Shared>) {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        assert_eq!(
            keeper(&a).tick().unwrap().last(),
            Some(&KeeperEvent::Ready { epoch: 1 })
        );
        a.shared.marks.raise(&a.shared.scope, mark, 5).unwrap();
        let fresh = open_shared(&w, &a.dir, &a.id, "owner").1;
        (w, a, fresh)
    }

    fn mark_of(s: &Shared) -> Option<Mark> {
        s.marks.get(&s.scope).unwrap()
    }

    fn audit_lines(dir: &Path) -> Vec<serde_json::Value> {
        match fs::read_to_string(dir.join(RESET_AUDIT_FILE)) {
            Ok(t) => t
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn an_owner_lowers_a_mark_the_restored_server_fell_behind_and_sealing_works_again() {
        let (w, a, s) = restored(3);
        assert!(
            matches!(
                s.put_reader(
                    &b"x"[..],
                    Name::new("f").unwrap(),
                    0o644,
                    Scope::Project,
                    Keep::Retention
                ),
                Err(Error::Integrity(_))
            ),
            "a mark above the server's epoch stops sealing"
        );
        assert_eq!(s.refresh_keys().unwrap().behind, Some(3));

        let plan = s.epoch_reset_plan("owner").unwrap();
        assert_eq!(
            plan,
            EpochReset {
                mark: 3,
                server: Some(1)
            }
        );
        let audit = a.dir.0.join("audit");
        s.reset_epoch(&plan, "web", &audit).unwrap();
        assert_eq!(mark_of(&s).map(|m| m.epoch), Some(1));

        let again = open_shared(&w, &a.dir, &a.id, "owner").1;
        assert_eq!(again.refresh_keys().unwrap().behind, None);
        again
            .put_reader(
                &b"x"[..],
                Name::new("f").unwrap(),
                0o644,
                Scope::Project,
                Keep::Retention,
            )
            .unwrap();
    }

    #[test]
    fn the_reset_refuses_a_server_epoch_that_is_equal_or_higher_and_changes_nothing() {
        let (w, a, s) = restored(3);
        let audit = a.dir.0.join("audit");
        for top in [3, 4] {
            lock(&w).epochs.extend(2..=top);
            let e = s.epoch_reset_plan("owner").unwrap_err();
            assert!(
                matches!(e, ResetError::NotBelow { mark: 3, server: Some(t) } if t == top),
                "{top}: {e}"
            );
        }
        assert_eq!(mark_of(&s).map(|m| m.epoch), Some(3));
        assert!(audit_lines(&audit).is_empty());
    }

    #[test]
    fn only_the_owner_may_reset_and_the_server_is_not_asked_first() {
        let (w, a, s) = restored(3);
        lock(&w).keys_down = true;
        for role in ["editor", "viewer", "", "Owner"] {
            let e = s.epoch_reset_plan(role).unwrap_err();
            assert!(matches!(e, ResetError::NotOwner), "{role}: {e}");
        }
        assert_eq!(mark_of(&s).map(|m| m.epoch), Some(3));
        assert!(audit_lines(&a.dir.0.join("audit")).is_empty());
    }

    #[test]
    fn the_reset_refuses_without_a_mark_and_when_the_server_cannot_be_reached() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let e = a.shared.epoch_reset_plan("owner").unwrap_err();
        assert!(matches!(e, ResetError::NoMark), "{e}");

        let (w, _a, s) = restored(3);
        lock(&w).keys_down = true;
        let e = s.epoch_reset_plan("owner").unwrap_err();
        assert!(
            matches!(e, ResetError::Failed(Error::Api(SharedError::Transport(_)))),
            "{e}"
        );
        assert_eq!(mark_of(&s).map(|m| m.epoch), Some(3));
    }

    #[test]
    fn a_server_with_no_epoch_at_all_drops_the_mark() {
        let (w, a, s) = restored(2);
        lock(&w).epochs.clear();
        let plan = s.epoch_reset_plan("owner").unwrap();
        assert_eq!(
            plan,
            EpochReset {
                mark: 2,
                server: None
            }
        );
        s.reset_epoch(&plan, "web", &a.dir.0.join("audit")).unwrap();
        assert_eq!(mark_of(&s), None);
        let lines = audit_lines(&a.dir.0.join("audit"));
        assert_eq!(lines[0]["from"], 2);
        assert!(lines[0]["to"].is_null());
    }

    #[test]
    fn the_reset_lowers_only_this_projects_mark() {
        let (_w, a, s) = restored(4);
        let other = project_token(SERVER, "prj_other");
        s.marks.raise(&other, 9, 7).unwrap();
        let plan = s.epoch_reset_plan("owner").unwrap();
        s.reset_epoch(&plan, "web", &a.dir.0.join("audit")).unwrap();
        assert_eq!(mark_of(&s).map(|m| m.epoch), Some(1));
        assert_eq!(
            s.marks.get(&other).unwrap(),
            Some(Mark { epoch: 9, since: 7 })
        );
    }

    #[test]
    fn a_mark_that_moved_since_the_plan_is_not_lowered_and_nothing_is_logged() {
        let (_w, a, s) = restored(3);
        let plan = s.epoch_reset_plan("owner").unwrap();
        s.marks.raise(&s.scope, 7, 9).unwrap();
        let e = s
            .reset_epoch(&plan, "web", &a.dir.0.join("audit"))
            .unwrap_err();
        assert!(matches!(e, ResetError::Failed(Error::Io(_))), "{e}");
        assert_eq!(mark_of(&s).map(|m| m.epoch), Some(7));
        assert!(audit_lines(&a.dir.0.join("audit")).is_empty());
    }

    #[test]
    fn each_reset_appends_one_private_audit_line() {
        let (w, a, s) = restored(4);
        let audit = a.dir.0.join("audit");
        let plan = s.epoch_reset_plan("owner").unwrap();
        s.reset_epoch(&plan, "web", &audit).unwrap();
        let first = audit_lines(&audit);
        assert_eq!(first.len(), 1);
        let l = &first[0];
        assert_eq!(l["kind"], "epoch-reset");
        assert_eq!(l["server"], SERVER);
        assert_eq!(l["project"], PROJECT);
        assert_eq!(l["name"], "web");
        assert_eq!((l["from"].as_u64(), l["to"].as_u64()), (Some(4), Some(1)));
        assert!(l["ts_ms"].as_u64().is_some_and(|t| t > 1_700_000_000_000));
        #[cfg(unix)]
        {
            assert!(crate::sys::private::is_private(&audit));
            assert!(crate::sys::private::is_private(
                &audit.join(RESET_AUDIT_FILE)
            ));
        }

        s.marks.raise(&s.scope, 6, 1).unwrap();
        lock(&w).epochs.clear();
        let plan = s.epoch_reset_plan("owner").unwrap();
        s.reset_epoch(&plan, "web", &audit).unwrap();
        let both = audit_lines(&audit);
        assert_eq!(both.len(), 2);
        assert_eq!(both[0], first[0], "an earlier line is never rewritten");
        assert_eq!(both[1]["from"], 6);
    }

    #[test]
    fn a_failed_rotation_is_retried_at_the_servers_time_or_a_backoff_capped_at_the_rotation_limit()
    {
        let busy = Error::Api(SharedError::Unavailable("x".into()));
        let secs = |f| rotate_retry(f, &busy).as_secs();
        assert_eq!([secs(1), secs(2), secs(3), secs(4)], [5, 10, 20, 40]);
        assert_eq!(secs(8), 600);
        assert_eq!(secs(200), 600);
        let due = |s| {
            Error::Api(SharedError::EpochNotDue {
                retry_after: Some(s),
            })
        };
        assert_eq!(rotate_retry(1, &due(42)).as_secs(), 43);
        assert_eq!(rotate_retry(1, &due(100_000)).as_secs(), 600);
        let limited = Error::Api(SharedError::RateLimited {
            retry_after: Some(60),
        });
        assert_eq!(rotate_retry(1, &limited).as_secs(), 60);
        assert_eq!(
            rotate_retry(
                1,
                &Error::Api(SharedError::EpochNotDue { retry_after: None })
            )
            .as_secs(),
            5
        );
    }

    // a deny after the project key was handed to a machine, then another soon after
    #[test]
    fn two_denials_inside_the_rotation_window_each_end_in_a_rotation() {
        let w = world(1 << 20);
        let a = node(&w, "a", "owner");
        let b = node(&w, "b", "editor");
        let c = node(&w, "c", "editor");
        approve(&a, &b);
        approve(&a, &c);
        let mut k = keeper(&a);
        let ev = k.tick().unwrap();
        assert_eq!(ev.last(), Some(&KeeperEvent::Ready { epoch: 1 }), "{ev:?}");

        lock(&w).rotate_on_request = true;
        a.approvals
            .deny(&b.id.id(), Name::new("b").unwrap(), now_unix())
            .unwrap();
        let ev = k.tick().unwrap();
        assert!(
            ev.iter()
                .any(|e| matches!(e, KeeperEvent::Rotated { epoch: 2, .. })),
            "{ev:?}"
        );
        assert!(lock(&w).wraps.contains_key(&(2, c.id.id().0)));

        // the server will not start another epoch yet
        lock(&w).rotate_on_request = false;
        a.approvals
            .deny(&c.id.id(), Name::new("c").unwrap(), now_unix())
            .unwrap();
        let ev = k.tick().unwrap();
        assert!(
            !ev.iter().any(|e| matches!(e, KeeperEvent::Rotated { .. })),
            "{ev:?}"
        );
        assert!(ev.contains(&KeeperEvent::Refused {
            reason: DENY_ROTATE_REFUSED.into()
        }));
        assert_eq!(lock(&w).epochs.last(), Some(&2));
        assert!(
            k.retry_in()
                .is_some_and(|d| d > Duration::ZERO && d <= ROTATE_RETRY_LONGEST)
        );
        let ev = k.tick().unwrap();
        assert!(
            !ev.contains(&KeeperEvent::Refused {
                reason: DENY_ROTATE_REFUSED.into()
            }),
            "told once"
        );

        lock(&w).rotate_on_request = true;
        let ev = k.tick().unwrap();
        assert!(
            ev.iter()
                .any(|e| matches!(e, KeeperEvent::Rotated { epoch: 3, .. })),
            "{ev:?}"
        );
        assert!(
            !lock(&w).wraps.contains_key(&(3, c.id.id().0)),
            "c gets no new key"
        );
        assert_eq!(k.retry_in(), None);
        let ev = k.tick().unwrap();
        assert!(
            !ev.iter().any(|e| matches!(e, KeeperEvent::Rotated { .. })),
            "each deny rotates once: {ev:?}"
        );
        assert_eq!(lock(&w).epochs.last(), Some(&3));
    }

    #[test]
    fn a_rotation_after_a_deny_survives_a_busy_or_failing_server() {
        for status in [429, 500, 503] {
            let (w, a, b) = pair(1 << 20);
            let mut k = keeper(&a);
            k.tick().unwrap();
            a.approvals
                .deny(&b.id.id(), Name::new("b").unwrap(), now_unix())
                .unwrap();
            {
                let mut g = lock(&w);
                g.rotate_on_request = true;
                g.keys_fail = vec![status];
            }
            let e = k.tick().unwrap_err();
            assert!(matches!(e, Error::Api(_)), "{status}: {e}");
            assert_eq!(lock(&w).epochs.last(), Some(&1));
            assert!(
                k.retry_in().is_some_and(|d| d <= ROTATE_RETRY_LONGEST),
                "{status}"
            );
            let ev = k.tick().unwrap();
            assert!(
                ev.iter()
                    .any(|e| matches!(e, KeeperEvent::Rotated { epoch: 2, .. })),
                "{status}: {ev:?}"
            );
            assert_eq!(k.retry_in(), None);
        }
    }

    #[test]
    fn a_deny_stamped_before_the_epoch_was_taken_still_rotates_when_it_happens_while_the_keeper_runs()
     {
        let (w, a, b) = pair(1 << 20);
        let mut k = keeper(&a);
        k.tick().unwrap();
        // the clock was set back after the epoch mark was written
        let earlier = now_unix().saturating_sub(7_200);
        a.approvals
            .deny(&b.id.id(), Name::new("b").unwrap(), earlier)
            .unwrap();
        lock(&w).rotate_on_request = true;
        let ev = k.tick().unwrap();
        assert!(
            ev.iter()
                .any(|e| matches!(e, KeeperEvent::Rotated { epoch: 2, .. })),
            "{ev:?}"
        );

        // a deny already on record when a keeper starts is judged by its time against the epoch
        let (w, a, b) = pair(1 << 20);
        a.approvals
            .deny(&b.id.id(), Name::new("b").unwrap(), 5)
            .unwrap();
        lock(&w).rotate_on_request = true;
        let ev = keeper(&a).tick().unwrap();
        assert!(
            !ev.iter().any(|e| matches!(e, KeeperEvent::Rotated { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn rfc3339_round_trips_through_the_parser() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        for t in [
            1u64,
            59,
            86_399,
            1_700_000_000,
            1_900_000_123,
            4_102_444_800,
        ] {
            assert_eq!(expiry(Some(&rfc3339(t))), Some(t), "{t}");
        }
    }

    #[test]
    fn local_names_refuse_separators_controls_and_reserved_prefixes() {
        for ok in ["a.txt", "report 2026.pdf", "é"] {
            assert!(local_name_ok(ok), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "x\ny", ".proj~pull", "nul\0"] {
            assert!(!local_name_ok(bad), "{bad:?}");
        }
        // on windows the download check is the one peer offers use, device names included
        for bad in [
            "CONIN$",
            "conout$.txt",
            "COM\u{b9}",
            "lpt\u{b2}.log",
            "con .txt",
            "a:b",
            "x.",
        ] {
            assert!(file_name_on(bad, true).is_err(), "{bad:?}");
            assert_eq!(local_name_ok(bad), !cfg!(windows), "{bad:?}");
        }
        assert!(file_name_on("a:b", false).is_ok());
    }
}
