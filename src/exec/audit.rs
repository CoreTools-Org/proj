// the exec audit trail: one json object per line in <state>/audit/exec.jsonl, private, rotated, never environment values
use crate::{config::Dirs, sys::lock, sys::private};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const FILE: &str = "exec.jsonl";
// held while a process appends or rotates, so nodes sharing the state directory never rotate over each other
const LOCK_FILE: &str = "exec.lock";
pub const ROTATE_AT: u64 = 8 << 20;
// the live file and this many older ones
pub const KEEP_OLD: usize = 9;
// the most command text a refusal keeps; past it a prefix and the blake3 of the whole are kept
pub const REFUSED_TEXT_MAX: usize = 1024;
const LINE_MAX: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    // this node ran the job for someone
    Target,
    // this node asked another to run it
    Caller,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Spawn,
    Refuse,
    Signal,
    Input,
    Exit,
    Revoke,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitLog {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: String,
    pub ended_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub ts_ms: u64,
    pub kind: Kind,
    pub side: Side,
    // the other end's key id and name
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    // blake3 of the whole command when argv or shell above was cut short
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<ExitLog>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    // names only, of variables the caller sent that were not set
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_dropped: Vec<String>,
    #[serde(default)]
    pub bytes_in: u64,
    #[serde(default)]
    pub bytes_out: u64,
}

impl Event {
    pub fn new(kind: Kind, side: Side, key: &[u8; 32], name: &str) -> Self {
        Self {
            ts_ms: super::now_ms(),
            kind,
            side,
            key: crate::crypto::trust::hex(key),
            name: name.to_owned(),
            argv: Vec::new(),
            shell: None,
            digest: None,
            cwd: None,
            decision: None,
            reason: None,
            job: None,
            started_ms: None,
            exit: None,
            signals: Vec::new(),
            env_dropped: Vec::new(),
            bytes_in: 0,
            bytes_out: 0,
        }
    }
}

fn cut(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

impl Event {
    // a refused command as it is logged: at most REFUSED_TEXT_MAX bytes of it, and its digest when cut
    pub fn refused_cmd(&mut self, argv: &[String], shell: Option<&str>) {
        let mut h = blake3::Hasher::new();
        let mut room = REFUSED_TEXT_MAX;
        let mut cut_short = false;
        if let Some(sh) = shell {
            h.update(sh.as_bytes());
            let kept = cut(sh, room);
            cut_short = kept.len() < sh.len();
            self.shell = Some(kept.to_owned());
        }
        self.argv.clear();
        for a in argv {
            h.update(&(a.len() as u64).to_le_bytes());
            h.update(a.as_bytes());
            if room == 0 {
                cut_short = true;
                continue;
            }
            let kept = cut(a, room);
            cut_short |= kept.len() < a.len();
            room -= kept.len();
            self.argv.push(kept.to_owned());
        }
        self.digest = cut_short.then(|| h.finalize().to_hex().to_string());
    }
}

pub fn job_id(job: u64) -> String {
    format!("{job:016x}")
}

pub fn dir(dirs: &Dirs) -> PathBuf {
    dirs.state.join("audit")
}

#[derive(Debug)]
struct Live {
    file: Option<File>,
    size: u64,
}

#[derive(Debug)]
pub struct Audit {
    dir: PathBuf,
    rotate_at: u64,
    live: Mutex<Live>,
    lock: File,
}

fn old_name(i: usize) -> String {
    format!("{FILE}.{i}")
}

// the append handle for a file that is already known to be private and ours
fn open_append(p: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
    // append-only access lacks the attribute read that metadata and the rotation check need
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_WRITE_DATA,
        };
        std::os::windows::fs::OpenOptionsExt::access_mode(
            &mut o,
            (FILE_GENERIC_WRITE & !FILE_WRITE_DATA) | FILE_READ_ATTRIBUTES,
        );
    }
    o.open(p)
}

fn open_live(dir: &Path) -> io::Result<File> {
    let p = dir.join(FILE);
    ensure_private(&p)?;
    open_append(&p)
}

// the file exists, is ours and private, created so if it was missing
pub(super) fn ensure_private(p: &Path) -> io::Result<File> {
    match private::open(p) {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match private::create(p) {
            Ok(f) => Ok(f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => private::open(p),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

// whether `f` is still the file at `p`, not one another process has since rotated away
fn same_file(f: &File, p: &Path) -> bool {
    use crate::sys::fd::AsFd;
    match (
        crate::sys::stat_key(f.as_fd()),
        crate::sys::stat_key_path(p, false),
    ) {
        (Ok(a), Ok(b)) => (a.dev, a.ino) == (b.dev, b.ino),
        _ => false,
    }
}

// an exclusive lock on the shared lock file for as long as it lives; a filesystem without locks gets none
pub(super) struct Held<'a>(&'a File, bool);

impl<'a> Held<'a> {
    pub(super) fn take(f: &'a File) -> Self {
        use crate::sys::fs::{FlockOperation, flock};
        Held(f, flock(f, FlockOperation::LockExclusive).is_ok())
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        use crate::sys::fs::{FlockOperation, flock};
        if self.1 {
            let _ = flock(self.0, FlockOperation::Unlock);
        }
    }
}

impl Audit {
    // the directory is created 0700 if missing and refused if anyone else can reach it
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::with_rotation(dir, ROTATE_AT)
    }

    pub fn with_rotation(dir: &Path, rotate_at: u64) -> io::Result<Self> {
        private::ensure_dir(dir)?;
        let lock = ensure_private(&dir.join(LOCK_FILE))?;
        let file = open_live(dir)?;
        let size = file.metadata()?.len();
        Ok(Self {
            dir: dir.to_path_buf(),
            rotate_at: rotate_at.max(1),
            live: Mutex::new(Live {
                file: Some(file),
                size,
            }),
            lock,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    fn rotate(&self, live: &mut Live) -> io::Result<()> {
        live.file = None;
        for i in (1..KEEP_OLD).rev() {
            let from = self.dir.join(old_name(i));
            if fs::symlink_metadata(&from).is_ok() {
                fs::rename(&from, self.dir.join(old_name(i + 1)))?;
            }
        }
        fs::rename(self.dir.join(FILE), self.dir.join(old_name(1)))?;
        live.file = Some(open_live(&self.dir)?);
        live.size = 0;
        Ok(())
    }

    // best effort: the event is either written whole or the error says why not
    pub fn append(&self, ev: &Event) -> io::Result<()> {
        let mut line = serde_json::to_vec(ev).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut live = lock(&self.live);
        let _held = Held::take(&self.lock);
        let path = self.path();
        if live.file.as_ref().is_none_or(|f| !same_file(f, &path)) {
            live.file = Some(open_live(&self.dir)?);
            live.size = 0;
        }
        if let Some(f) = live.file.as_mut() {
            // another process may have rotated or appended since
            live.size = f.seek(SeekFrom::End(0))?;
        }
        if live.size > 0 && live.size + line.len() as u64 > self.rotate_at {
            self.rotate(&mut live)?;
        }
        let f = live
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("audit log is not open"))?;
        f.write_all(&line)?;
        live.size += line.len() as u64;
        Ok(())
    }

    // the newest n events, oldest first, reading back through the rotated files as needed
    pub fn tail(&self, n: usize) -> io::Result<Vec<Event>> {
        let _g = lock(&self.live);
        let mut out: Vec<Event> = Vec::new();
        let names = std::iter::once(FILE.to_owned()).chain((1..=KEEP_OLD).map(old_name));
        for name in names {
            if out.len() >= n {
                break;
            }
            let p = self.dir.join(&name);
            let f = match private::open(&p) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let mut events = Vec::new();
            for line in BufReader::new(f).split(b'\n') {
                let line = line?;
                if line.len() > LINE_MAX {
                    continue;
                }
                if let Ok(ev) = serde_json::from_slice::<Event>(&line) {
                    events.push(ev);
                }
            }
            let keep = (n - out.len()).min(events.len());
            let mut older: Vec<Event> = events.split_off(events.len() - keep);
            older.append(&mut out);
            out = older;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        let d = std::env::temp_dir().join(format!(
            "proj-audit-{tag}-{}-{:x}",
            std::process::id(),
            u64::from_le_bytes(b)
        ));
        private::ensure_dir(&d).unwrap();
        d
    }

    fn ev(i: u64) -> Event {
        let mut e = Event::new(Kind::Spawn, Side::Target, &[7; 32], "laptop");
        e.argv = vec!["cargo".into(), "test".into(), format!("n{i}")];
        e.cwd = Some("crates/x".into());
        e.decision = Some("allow".into());
        e.reason = Some("pattern cargo test **".into());
        e.job = Some(job_id(i));
        e.env_dropped = vec!["GH_TOKEN".into()];
        e
    }

    #[test]
    fn events_round_trip_as_one_json_object_per_line() {
        let root = scratch("rt");
        let d = root.join("audit");
        let a = Audit::open(&d).unwrap();
        for i in 0..5 {
            a.append(&ev(i)).unwrap();
        }
        let text = fs::read_to_string(a.path()).unwrap();
        assert_eq!(text.lines().count(), 5);
        for l in text.lines() {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["kind"], "spawn");
            assert_eq!(v["side"], "target");
            assert_eq!(v["key"], "07".repeat(32));
        }
        let t = a.tail(3).unwrap();
        let jobs: Vec<Option<String>> = t.iter().map(|e| e.job.clone()).collect();
        assert_eq!(jobs, [2, 3, 4].map(|i| Some(job_id(i))));
        let mut want = ev(4);
        want.ts_ms = t[2].ts_ms;
        assert_eq!(t[2], want);
        let again = Audit::open(&d).unwrap();
        again.append(&ev(5)).unwrap();
        assert_eq!(again.tail(100).unwrap().len(), 6);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_log_rotates_and_keeps_ten_files() {
        let root = scratch("rot");
        let d = root.join("audit");
        let a = Audit::with_rotation(&d, 2048).unwrap();
        let one = serde_json::to_vec(&ev(0)).unwrap().len() as u64 + 1;
        let total = 200u64;
        for i in 0..total {
            a.append(&ev(i)).unwrap();
        }
        let mut names: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.retain(|n| n != LOCK_FILE);
        names.sort();
        let mut want: Vec<String> = std::iter::once(FILE.to_owned())
            .chain((1..=KEEP_OLD).map(old_name))
            .collect();
        want.sort();
        assert_eq!(names, want);
        assert_eq!(names.len(), 10);
        for n in &names {
            let len = fs::metadata(d.join(n)).unwrap().len();
            assert!(len <= 2048 && len >= one, "{n} is {len} bytes");
        }
        let t = a.tail(usize::MAX).unwrap();
        assert!(t.len() < total as usize);
        assert_eq!(t.last().unwrap().job, Some(job_id(total - 1)));
        let ids: Vec<u64> = t
            .iter()
            .map(|e| u64::from_str_radix(e.job.as_deref().unwrap(), 16).unwrap())
            .collect();
        assert!(ids.windows(2).all(|w| w[1] == w[0] + 1), "{ids:?}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn two_nodes_sharing_the_directory_rotate_without_losing_the_live_file() {
        let root = scratch("shared");
        let d = root.join("audit");
        let a = Audit::with_rotation(&d, 2048).unwrap();
        let b = Audit::with_rotation(&d, 2048).unwrap();
        for i in 0..60 {
            a.append(&ev(2 * i)).unwrap();
            b.append(&ev(2 * i + 1)).unwrap();
        }
        for n in std::iter::once(FILE.to_owned()).chain((1..=KEEP_OLD).map(old_name)) {
            let Ok(text) = fs::read_to_string(d.join(&n)) else {
                continue;
            };
            assert!(
                text.len() <= 2048,
                "{n} grew to {} bytes past its rotation",
                text.len()
            );
            for l in text.lines() {
                serde_json::from_str::<Event>(l).unwrap();
            }
        }
        let t = a.tail(4).unwrap();
        let ids: Vec<u64> = t
            .iter()
            .map(|e| u64::from_str_radix(e.job.as_deref().unwrap(), 16).unwrap())
            .collect();
        assert_eq!(ids, vec![116, 117, 118, 119]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_refused_command_keeps_a_prefix_and_the_digest_of_the_whole() {
        let mut e = Event::new(Kind::Refuse, Side::Target, &[7; 32], "x");
        e.refused_cmd(&["git".into(), "status".into()], None);
        assert_eq!((e.argv.len(), e.digest.as_ref()), (2, None));
        let big = vec!["a".repeat(32 << 10); 150];
        e.refused_cmd(&big, None);
        assert_eq!(
            e.argv.iter().map(String::len).sum::<usize>(),
            REFUSED_TEXT_MAX
        );
        let d = e.digest.clone().unwrap();
        let mut other = big.clone();
        other[149].push('b');
        e.refused_cmd(&other, None);
        assert_ne!(e.digest.as_ref().unwrap(), &d);
        e.refused_cmd(&[], Some(&"é".repeat(4096)));
        assert!(e.shell.as_ref().unwrap().len() <= REFUSED_TEXT_MAX);
        assert!(e.digest.is_some());
        assert!(serde_json::to_vec(&e).unwrap().len() < 4096);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private_and_an_open_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("perm");
        let d = root.join("audit");
        let a = Audit::open(&d).unwrap();
        a.append(&ev(1)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&d), 0o700);
        assert_eq!(mode(&a.path()), 0o600);
        drop(a);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            Audit::open(&d).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(d.join(FILE), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            Audit::open(&d).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::remove_file(d.join(FILE)).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), d.join(FILE)).unwrap();
        assert!(Audit::open(&d).is_err());
        assert!(!root.join("elsewhere").exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
