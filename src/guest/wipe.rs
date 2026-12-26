// nothing is followed, locked directories are opened on the way down, other devices are left alone
use super::cache::{BlobCache, CacheConfig, RemoteSlot};
#[cfg(unix)]
use super::fsops;
use crate::config::{Dirs, write_private};
use crate::crypto::trust::{PeerKey, now_unix};
use crate::sys::{
    self, DirLock,
    fd::AsFd,
    fs::{Errno, Mode, OFlags},
};
use std::{
    ffi::OsStr,
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[cfg(unix)]
use unix_walk::clear_locked_dir;
#[cfg(unix)]
pub use unix_walk::{device_of, is_mounted_over, wipe_host_dir};
#[cfg(windows)]
use win_walk::clear_locked_dir;
#[cfg(windows)]
pub use win_walk::{device_of, is_mounted_over, wipe_host_dir};

pub const MARKER: &str = "session.live";
// sessions with one host that this device can have at a time
pub const SLOTS_MAX: usize = 16;
const FPR_HEX: usize = 16;
// a slot whose folder is removed under each new try is being left by its last session
const CLAIM_TRIES: usize = 64;

// the folder of a host's n-th session here; the first has the plain name every proj knows
pub fn slot_name(fpr: &str, n: usize) -> String {
    if n <= 1 {
        fpr.to_owned()
    } else {
        format!("{fpr}-{n}")
    }
}

// the host fingerprint of a slot's folder, None for any name `slot_name` does not make
pub fn slot_host(name: &str) -> Option<&str> {
    let fpr = name.get(..FPR_HEX)?;
    let ours = fpr.bytes().all(|b| b.is_ascii_hexdigit())
        && (1..=SLOTS_MAX).any(|n| slot_name(fpr, n) == name);
    ours.then_some(fpr)
}

#[derive(Debug)]
pub struct Failure {
    pub path: PathBuf,
    pub error: io::Error,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub removed: u64,
    // sizes of the regular files removed
    pub bytes: u64,
    pub failures: Vec<Failure>,
    // directories that are mount points or sit on another device, never entered
    pub other_devices: Vec<PathBuf>,
}

impl Summary {
    pub fn is_clean(&self) -> bool {
        self.failures.is_empty() && self.other_devices.is_empty()
    }

    pub fn problem(&self) -> Option<String> {
        if let Some(f) = self.failures.first() {
            return Some(format!("{}: {}", f.path.display(), f.error));
        }
        self.other_devices
            .first()
            .map(|p| format!("{} is on another device and was left alone", p.display()))
    }

    fn merge(&mut self, other: Summary) {
        self.removed += other.removed;
        self.bytes += other.bytes;
        self.failures.extend(other.failures);
        self.other_devices.extend(other.other_devices);
    }
}

// the two directories of one session of a host on this machine, with the roots they must sit directly under
pub struct HostPaths {
    name: String,
    state_root: PathBuf,
    state: PathBuf,
    cache_root: PathBuf,
    cache: PathBuf,
    // the lock on the cache directory, held from the claim until both directories are gone
    lock: Option<Arc<DirLock>>,
    crashed: bool,
}

impl HostPaths {
    pub fn new(dirs: &Dirs, host: &PeerKey) -> Self {
        Self::named(dirs, &host.fpr_hex())
    }

    pub fn named(dirs: &Dirs, name: &str) -> Self {
        let (state_root, cache_root) = (dirs.host_state_root(), dirs.cache.clone());
        Self {
            name: name.to_owned(),
            state: state_root.join(name),
            state_root,
            cache: cache_root.join(name),
            cache_root,
            lock: None,
            crashed: false,
        }
    }

    // the first slot of this host whose lock can be taken; slots no session holds are cleared on the way out
    pub fn claim(dirs: &Dirs, host: &PeerKey) -> io::Result<Self> {
        let fpr = host.fpr_hex();
        for n in 1..=SLOTS_MAX {
            let mut own = Self::named(dirs, &slot_name(&fpr, n));
            match own.take_lock() {
                Ok(l) => own.lock = Some(Arc::new(l)),
                Err(e) if sys::is_locked(&e) => continue,
                Err(e) => return Err(e),
            }
            for m in (1..=SLOTS_MAX).filter(|m| *m != n) {
                let dead = Self::named(dirs, &slot_name(&fpr, m));
                let crashed = marker_present(&dead.state);
                if dead.wipe().is_ok_and(|sum| sum.removed > 0) {
                    own.crashed |= crashed;
                }
            }
            return Ok(own);
        }
        Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "this device already has {SLOTS_MAX} sessions with this host, the most it can have; quit one of them first (`proj status` lists them)"
            ),
        ))
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn cache(&self) -> &Path {
        &self.cache
    }

    // whether an earlier session with this host ended without cleaning up
    pub fn crashed(&self) -> bool {
        self.crashed || marker_present(&self.state)
    }

    // the blob cache of a claimed slot shares its lock, so the slot stays taken while either is in use
    pub fn open_cache(&self, cfg: &CacheConfig, remote: Arc<RemoteSlot>) -> io::Result<BlobCache> {
        match &self.lock {
            Some(l) => BlobCache::open_locked(cfg, remote, l.clone()),
            None => BlobCache::open(cfg, remote),
        }
    }

    fn take_lock(&self) -> io::Result<DirLock> {
        check_target(&self.cache_root, &self.name, &self.cache)?;
        for _ in 0..CLAIM_TRIES {
            // a link or file standing there is removed, never followed
            if std::fs::symlink_metadata(&self.cache).is_ok_and(|m| !m.is_dir()) {
                wipe_host_dir(&self.cache_root, &self.name, &self.cache)?;
            }
            sys::private::create_dir(&self.cache)?;
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = match sys::fs::open(self.cache.as_path(), flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(e.into()),
            };
            let lock = match sys::lock_dir(fd.as_fd()) {
                Ok(l) => l,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if lock.is_at(&self.cache) {
                return Ok(lock);
            }
        }
        Err(in_use(&self.cache))
    }

    // refused while a proj process still has the cache open. a claimed slot keeps its empty, locked cache
    // directory until it is dropped, so no other session takes the slot before its state is gone too
    pub fn wipe(&self) -> io::Result<Summary> {
        let there = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        let taken = match &self.lock {
            Some(l) if Arc::strong_count(l) > 1 => return Err(in_use(&self.cache)),
            Some(_) => None,
            None if !there(&self.cache) && !there(&self.state) => return Ok(Summary::default()),
            None => Some(self.take_lock().map_err(|e| {
                if sys::is_locked(&e) {
                    in_use(&self.cache)
                } else {
                    e
                }
            })?),
        };
        let mut sum = wipe_host_dir(&self.state_root, &self.name, &self.state)?;
        sum.merge(clear_locked_dir(&self.cache_root, &self.name, &self.cache)?);
        if let Some(l) = taken {
            sum.removed += u64::from(self.let_go(l));
        }
        Ok(sum)
    }

    // the cache directory goes under its own lock, and only when it is empty
    fn let_go(&self, lock: DirLock) -> bool {
        #[cfg(windows)]
        let _ = only_lock_left(&self.cache)
            .then(|| std::fs::remove_file(self.cache.join(sys::DIR_LOCK_FILE)));
        let gone = std::fs::remove_dir(&self.cache).is_ok();
        drop(lock);
        gone
    }
}

impl Drop for HostPaths {
    fn drop(&mut self) {
        if let Some(l) = self.lock.take().and_then(Arc::into_inner) {
            self.let_go(l);
        }
    }
}

#[cfg(windows)]
fn only_lock_left(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten()
            .all(|e| e.file_name() == OsStr::new(sys::DIR_LOCK_FILE))
    })
}

fn in_use(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        format!("{} is in use by another proj process", dir.display()),
    )
}

fn marker_body(pid: u32, started_unix: u64) -> String {
    format!("pid {pid}\nstarted {started_unix}\n")
}

// present for as long as a session owns the state directory; only a wipe removes it
pub fn mark_live(state: &Path) -> io::Result<()> {
    write_private(
        state,
        MARKER,
        marker_body(std::process::id(), now_unix()).as_bytes(),
    )
}

pub fn marker_present(state: &Path) -> bool {
    std::fs::symlink_metadata(state.join(MARKER)).is_ok()
}

fn refuse(target: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("refusing to wipe {}: {why}", target.display()),
    )
}

// only `<root>/<fpr>` is ever removed: a direct child of the root, named exactly the host fingerprint or one of its slots
fn check_target(root: &Path, fpr: &str, target: &Path) -> io::Result<()> {
    let hex = !fpr.is_empty() && fpr.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex && slot_host(fpr).is_none() {
        return Err(refuse(target, "the host fingerprint is not hex"));
    }
    if !root.is_absolute() || !target.is_absolute() {
        return Err(refuse(target, "the paths are not absolute"));
    }
    if root
        .components()
        .chain(target.components())
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(refuse(target, "a path contains .."));
    }
    if target.parent() != Some(root) {
        return Err(refuse(
            target,
            &format!("it is not directly inside {}", root.display()),
        ));
    }
    if target.file_name() != Some(OsStr::new(fpr)) {
        return Err(refuse(target, "its name is not the host fingerprint"));
    }
    Ok(())
}

#[cfg(unix)]
mod unix_walk {
    use super::{Failure, Summary, check_target, fsops, in_use, refuse};
    use rustix::{
        fs::{
            AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, Stat, fchmod, flock, fstat,
            openat, statat, unlinkat,
        },
        io::Errno,
    };
    use std::{
        ffi::{CStr, CString, OsStr},
        io,
        os::{
            fd::{AsFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
        path::{Path, PathBuf},
    };

    // stat field widths differ by platform
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn dev_of(st: &Stat) -> u64 {
        st.st_dev as u64
    }

    // the directory's own permission bits with the owner's rwx added
    #[allow(clippy::unnecessary_cast)]
    fn perm_of(st: &Stat) -> u32 {
        (st.st_mode as u32 & 0o7777) | 0o700
    }

    fn same_node(a: &Stat, b: &Stat) -> bool {
        a.st_dev == b.st_dev && a.st_ino == b.st_ino
    }

    pub fn device_of(at: &Path) -> Option<u64> {
        rustix::fs::stat(at).ok().map(|s| dev_of(&s))
    }

    // an uninspectable path counts as mounted, since a dead mount answers with an error
    pub fn is_mounted_over(at: &Path, before: Option<u64>) -> bool {
        let own = match rustix::fs::stat(at) {
            Ok(s) => s,
            Err(Errno::NOENT | Errno::NOTDIR) => return false,
            Err(_) => return true,
        };
        match before {
            Some(dev) => dev_of(&own) != dev,
            None => match rustix::fs::stat(at.join("..")) {
                Ok(up) => dev_of(&up) != dev_of(&own),
                Err(_) => true,
            },
        }
    }

    fn names_in(dir: &OwnedFd) -> io::Result<Vec<CString>> {
        let mut out = Vec::new();
        for e in Dir::read_from(dir)? {
            let e = e?;
            let n = e.file_name();
            if n != c"." && n != c".." {
                out.push(n.to_owned());
            }
        }
        Ok(out)
    }

    fn file_bytes(st: &Stat) -> u64 {
        if FileType::from_raw_mode(st.st_mode).is_file() {
            u64::try_from(st.st_size).unwrap_or(0)
        } else {
            0
        }
    }

    pub(super) struct Walker {
        // the device of the root; a directory on any other one is not entered
        pub(super) dev: u64,
        pub(super) rel: PathBuf,
        pub(super) sum: Summary,
    }

    impl Walker {
        fn fail(&mut self, error: impl Into<io::Error>) -> bool {
            self.sum.failures.push(Failure {
                path: self.rel.clone(),
                error: error.into(),
            });
            false
        }

        fn unlink(&mut self, parent: &OwnedFd, name: &CStr, flags: AtFlags, bytes: u64) -> bool {
            match unlinkat(parent, name, flags) {
                Ok(()) => {
                    self.sum.removed += 1;
                    self.sum.bytes += bytes;
                    true
                }
                Err(Errno::NOENT) => true,
                Err(e) => self.fail(e),
            }
        }

        // opens a directory without following links, first making it listable and writable for its owner
        fn open_dir(&mut self, parent: &OwnedFd, name: &CStr, st: &Stat) -> Option<OwnedFd> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let opened = match openat(parent, name, flags, Mode::empty()) {
                Err(Errno::ACCESS) => name
                    .to_str()
                    .map_err(|_| Errno::INVAL)
                    .and_then(|n| {
                        fsops::chmod_at(parent.as_fd(), n, perm_of(st))
                            .map_err(Errno::from_raw_os_error)
                    })
                    .and_then(|()| openat(parent, name, flags, Mode::empty())),
                r => r,
            };
            let fd = match opened {
                Ok(fd) => fd,
                Err(e) => {
                    self.fail(e);
                    return None;
                }
            };
            let cur = match fstat(&fd) {
                Ok(c) => c,
                Err(e) => {
                    self.fail(e);
                    return None;
                }
            };
            if !same_node(&cur, st) {
                self.fail(io::Error::other("replaced while it was being wiped"));
                return None;
            }
            let mode = Mode::from_raw_mode(cur.st_mode);
            if mode & Mode::RWXU != Mode::RWXU
                && let Err(e) = fchmod(&fd, mode | Mode::RWXU)
            {
                self.fail(e);
                return None;
            }
            Some(fd)
        }

        // true when the directory is empty afterwards; everything that could not go is recorded and skipped
        pub(super) fn clear(&mut self, dir: &OwnedFd) -> bool {
            let names = match names_in(dir) {
                Ok(n) => n,
                Err(e) => return self.fail(e),
            };
            let mut empty = true;
            for n in &names {
                empty &= self.entry(dir, n);
            }
            empty
        }

        pub(super) fn entry(&mut self, parent: &OwnedFd, name: &CStr) -> bool {
            self.rel.push(OsStr::from_bytes(name.to_bytes()));
            let gone = self.entry_inner(parent, name);
            self.rel.pop();
            gone
        }

        fn entry_inner(&mut self, parent: &OwnedFd, name: &CStr) -> bool {
            let st = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                Err(Errno::NOENT) => return true,
                Err(e) => return self.fail(e),
            };
            if !FileType::from_raw_mode(st.st_mode).is_dir() {
                return self.unlink(parent, name, AtFlags::empty(), file_bytes(&st));
            }
            if dev_of(&st) != self.dev {
                self.sum.other_devices.push(self.rel.clone());
                return false;
            }
            let Some(fd) = self.open_dir(parent, name, &st) else {
                return false;
            };
            let empty = self.clear(&fd);
            drop(fd);
            empty && self.unlink(parent, name, AtFlags::REMOVEDIR, 0)
        }
    }

    // `target` must be `<root>/<fpr>`; the exclusive lock refuses a cache another proj process holds
    pub fn wipe_host_dir(root: &Path, fpr: &str, target: &Path) -> io::Result<Summary> {
        walk(root, fpr, target, false)
    }

    // empties a `<root>/<fpr>` whose lock the caller holds, and leaves the directory itself
    pub(super) fn clear_locked_dir(root: &Path, fpr: &str, target: &Path) -> io::Result<Summary> {
        walk(root, fpr, target, true)
    }

    fn walk(root: &Path, fpr: &str, target: &Path, held: bool) -> io::Result<Summary> {
        check_target(root, fpr, target)?;
        let root_fd = match crate::sys::fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(Summary::default()),
            Err(e) => return Err(e.into()),
        };
        let name =
            CString::new(fpr).map_err(|_| refuse(target, "the host fingerprint is not hex"))?;
        let st = match statat(&root_fd, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(Summary::default()),
            Err(e) => return Err(e.into()),
        };
        let mut w = Walker {
            dev: dev_of(&fstat(&root_fd)?),
            rel: target.to_path_buf(),
            sum: Summary::default(),
        };
        if !FileType::from_raw_mode(st.st_mode).is_dir() {
            w.entry_inner(&root_fd, name.as_c_str());
            return Ok(w.sum);
        }
        if dev_of(&st) != w.dev {
            w.sum.other_devices.push(target.to_path_buf());
            return Ok(w.sum);
        }
        let Some(fd) = w.open_dir(&root_fd, name.as_c_str(), &st) else {
            return Ok(w.sum);
        };
        if held {
            w.clear(&fd);
            return Ok(w.sum);
        }
        if let Err(e) = flock(&fd, FlockOperation::NonBlockingLockExclusive) {
            return Err(if e == Errno::WOULDBLOCK {
                in_use(target)
            } else {
                e.into()
            });
        }
        if w.clear(&fd) {
            w.unlink(&root_fd, name.as_c_str(), AtFlags::REMOVEDIR, 0);
        }
        Ok(w.sum)
    }
}

// the same walk on windows: nothing followed, other volumes left alone, the read-only attribute cleared before a delete
#[cfg(windows)]
mod win_walk {
    use super::{Failure, Summary, check_target, in_use};
    use crate::sys::{
        self, DIR_LOCK_FILE, DirLock,
        fd::{AsFd, BorrowedFd, OwnedFd},
        fs::{AtFlags, Errno, Mode, OFlags, openat, unlinkat},
        kind_of_mode,
    };
    use crate::{index::tree::StatKey, proto::Kind};
    use std::{
        io,
        path::{Path, PathBuf},
    };

    pub fn device_of(at: &Path) -> Option<u64> {
        sys::stat_key_path(at, true).ok().map(|k| k.dev)
    }

    // an uninspectable path counts as mounted, since a dead mount answers with an error
    pub fn is_mounted_over(at: &Path, before: Option<u64>) -> bool {
        let own = match sys::stat_key_path(at, true) {
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        match before {
            Some(dev) => own.dev != dev,
            None => match at.parent().map(|p| sys::stat_key_path(p, true)) {
                Some(Ok(up)) => up.dev != own.dev,
                _ => true,
            },
        }
    }

    struct Walker {
        dev: u64,
        rel: PathBuf,
        sum: Summary,
    }

    impl Walker {
        fn fail(&mut self, error: impl Into<io::Error>) -> bool {
            self.sum.failures.push(Failure {
                path: self.rel.clone(),
                error: error.into(),
            });
            false
        }

        fn unlink(
            &mut self,
            parent: BorrowedFd<'_>,
            name: &str,
            flags: AtFlags,
            bytes: u64,
        ) -> bool {
            match unlinkat(parent, name, flags) {
                Ok(()) => {
                    self.sum.removed += 1;
                    self.sum.bytes += bytes;
                    true
                }
                Err(Errno::NOENT) => true,
                Err(e) => self.fail(e),
            }
        }

        fn open_dir(
            &mut self,
            parent: BorrowedFd<'_>,
            name: &str,
            st: &StatKey,
        ) -> Option<OwnedFd> {
            let fd = match openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) => {
                    self.fail(e);
                    return None;
                }
            };
            match sys::stat_key(fd.as_fd()) {
                Ok(cur) if cur.dev == st.dev && cur.ino == st.ino => Some(fd),
                Ok(_) => {
                    self.fail(io::Error::other("replaced while it was being wiped"));
                    None
                }
                Err(e) => {
                    self.fail(e);
                    None
                }
            }
        }

        fn clear(&mut self, dir: BorrowedFd<'_>, but: Option<&str>) -> bool {
            let mut names = Vec::new();
            if let Err(e) = sys::read_names(dir, &mut names) {
                return self.fail(e);
            }
            let mut empty = true;
            for n in names.iter().filter(|n| but != Some(n.as_str())) {
                self.rel.push(n);
                empty &= self.entry(dir, n);
                self.rel.pop();
            }
            empty
        }

        fn entry(&mut self, parent: BorrowedFd<'_>, name: &str) -> bool {
            let st = match sys::stat_key_at(parent, name) {
                Ok(st) => st,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
                Err(e) => return self.fail(e),
            };
            if kind_of_mode(st.mode) != Some(Kind::Dir) {
                let bytes = if kind_of_mode(st.mode) == Some(Kind::File) {
                    st.size
                } else {
                    0
                };
                return self.unlink(parent, name, AtFlags::empty(), bytes);
            }
            if st.dev != self.dev {
                self.sum.other_devices.push(self.rel.clone());
                return false;
            }
            let Some(fd) = self.open_dir(parent, name, &st) else {
                return false;
            };
            let empty = self.clear(fd.as_fd(), None);
            drop(fd);
            empty && self.unlink(parent, name, AtFlags::REMOVEDIR, 0)
        }
    }

    // `target` must be `<root>/<fpr>`; the directory lock refuses a cache another proj process holds
    pub fn wipe_host_dir(root: &Path, fpr: &str, target: &Path) -> io::Result<Summary> {
        walk(root, fpr, target, false)
    }

    // empties a `<root>/<fpr>` whose lock the caller holds, and leaves the directory and its lock file
    pub(super) fn clear_locked_dir(root: &Path, fpr: &str, target: &Path) -> io::Result<Summary> {
        walk(root, fpr, target, true)
    }

    fn walk(root: &Path, fpr: &str, target: &Path, held: bool) -> io::Result<Summary> {
        check_target(root, fpr, target)?;
        let root_fd =
            match crate::sys::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => return Ok(Summary::default()),
                Err(e) => return Err(e.into()),
            };
        let st = match sys::stat_key_at(root_fd.as_fd(), fpr) {
            Ok(st) => st,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Summary::default()),
            Err(e) => return Err(e),
        };
        let mut w = Walker {
            dev: sys::stat_key(root_fd.as_fd())?.dev,
            rel: target.to_path_buf(),
            sum: Summary::default(),
        };
        if kind_of_mode(st.mode) != Some(Kind::Dir) {
            w.entry(root_fd.as_fd(), fpr);
            return Ok(w.sum);
        }
        if st.dev != w.dev {
            w.sum.other_devices.push(target.to_path_buf());
            return Ok(w.sum);
        }
        let Some(fd) = w.open_dir(root_fd.as_fd(), fpr, &st) else {
            return Ok(w.sum);
        };
        if held {
            w.clear(fd.as_fd(), Some(DIR_LOCK_FILE));
            return Ok(w.sum);
        }
        let lock: DirLock = match sys::lock_dir(fd.as_fd()) {
            Ok(l) => l,
            Err(e) if sys::is_locked(&e) => return Err(in_use(target)),
            Err(e) => return Err(e),
        };
        let empty = w.clear(fd.as_fd(), None);
        drop(lock);
        drop(fd);
        if empty {
            w.unlink(root_fd.as_fd(), fpr, AtFlags::REMOVEDIR, 0);
        }
        Ok(w.sum)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::unix_walk::{Walker, dev_of};
    use super::*;
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, fstat};
    use std::{
        ffi::CString,
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        sync::atomic::{AtomicU32, Ordering},
    };

    const FPR: &str = "00112233aabbccdd";

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "proj-wipe-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        // the root that holds host directories, and the host directory inside it (not created)
        fn host(&self, fpr: &str) -> (PathBuf, PathBuf) {
            let root = self.path("hosts");
            fs::create_dir_all(&root).unwrap();
            let target = root.join(fpr);
            (root, target)
        }
    }

    // a failed test can leave directories nobody may enter
    fn unlock(p: &Path) {
        let Ok(m) = fs::symlink_metadata(p) else {
            return;
        };
        if !m.is_dir() {
            return;
        }
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                unlock(&e.path());
            }
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            unlock(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn put(p: &Path, body: &[u8], mode: u32) {
        fs::write(p, body).unwrap();
        chmod(p, mode);
    }

    fn chmod(p: &Path, mode: u32) {
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn gone(p: &Path) -> bool {
        fs::symlink_metadata(p).is_err()
    }

    #[test]
    fn a_nested_tree_with_locked_directories_and_read_only_files_is_removed() {
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        fs::create_dir_all(target.join("overlay/ro")).unwrap();
        fs::create_dir_all(target.join("overlay/none/deep")).unwrap();
        put(&target.join("overlay/file.txt"), b"hello", 0o444);
        put(&target.join("overlay/ro/inner.txt"), b"inner", 0o444);
        put(&target.join("overlay/none/deep/f.bin"), &[7u8; 100], 0o400);
        put(&target.join("tree.rkyv"), b"abc", 0o600);
        put(&target.join(MARKER), b"live", 0o600);
        chmod(&target.join("overlay/none/deep"), 0o500);
        chmod(&target.join("overlay/none"), 0o000);
        chmod(&target.join("overlay/ro"), 0o555);

        let sum = wipe_host_dir(&root, FPR, &target).unwrap();

        assert!(sum.is_clean(), "{sum:?}");
        // five directories and five files
        assert_eq!(sum.removed, 10);
        assert_eq!(sum.bytes, 5 + 5 + 100 + 3 + 4);
        assert!(gone(&target));
        assert!(root.is_dir());
    }

    #[test]
    fn symlinks_are_deleted_as_links_and_their_targets_survive() {
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        let outside = t.path("outside");
        fs::create_dir_all(&outside).unwrap();
        put(&outside.join("precious.txt"), b"keep", 0o644);
        fs::create_dir_all(target.join("overlay")).unwrap();
        symlink(&outside, target.join("overlay/dirlink")).unwrap();
        symlink(outside.join("precious.txt"), target.join("filelink")).unwrap();
        symlink("missing", target.join("dangling")).unwrap();

        let sum = wipe_host_dir(&root, FPR, &target).unwrap();

        assert!(sum.is_clean(), "{sum:?}");
        // the host directory, overlay and three links
        assert_eq!(sum.removed, 5);
        assert_eq!(sum.bytes, 0);
        assert!(gone(&target));
        assert_eq!(fs::read(outside.join("precious.txt")).unwrap(), b"keep");
    }

    #[test]
    fn a_symlink_standing_where_the_host_directory_belongs_is_not_followed() {
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        let outside = t.path("outside");
        fs::create_dir_all(&outside).unwrap();
        put(&outside.join("precious.txt"), b"keep", 0o644);
        symlink(&outside, &target).unwrap();

        let sum = wipe_host_dir(&root, FPR, &target).unwrap();

        assert!(sum.is_clean(), "{sum:?}");
        assert_eq!(sum.removed, 1);
        assert!(gone(&target));
        assert_eq!(fs::read(outside.join("precious.txt")).unwrap(), b"keep");
    }

    #[test]
    fn paths_outside_the_root_or_with_the_wrong_name_are_refused() {
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        for p in [
            "other/00112233aabbccdd",
            "hosts/00112233aabbccdd/sub",
            "hosts/ffffffffffffffff",
        ] {
            fs::create_dir_all(t.path(p)).unwrap();
            put(&t.path(p).join("keep"), b"x", 0o644);
        }
        let refused = |root: &Path, fpr: &str, target: &Path| {
            let e = wipe_host_dir(root, fpr, target).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{target:?}: {e}");
        };

        refused(&root, FPR, &t.path("other/00112233aabbccdd"));
        refused(&root, FPR, &target.join("sub"));
        refused(&root, FPR, &root.join("ffffffffffffffff"));
        refused(&root, FPR, &root);
        refused(&root, FPR, &root.join("x").join("..").join(FPR));
        refused(&root, "", &root.join(""));
        refused(&root, "../hosts", &root.join("../hosts"));
        refused(&root, "zz", &root.join("zz"));
        refused(Path::new("hosts"), FPR, &Path::new("hosts").join(FPR));

        for p in [
            "other/00112233aabbccdd",
            "hosts/00112233aabbccdd/sub",
            "hosts/ffffffffffffffff",
        ] {
            assert!(t.path(p).join("keep").is_file(), "{p}");
        }
    }

    #[test]
    fn a_directory_that_does_not_exist_is_nothing_to_wipe() {
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        let sum = wipe_host_dir(&root, FPR, &target).unwrap();
        assert!(sum.is_clean() && sum.removed == 0);
        let sum = wipe_host_dir(&t.path("absent"), FPR, &t.path("absent").join(FPR)).unwrap();
        assert!(sum.is_clean() && sum.removed == 0);
    }

    // a program another test is starting has a copy of every descriptor for a moment, and closing one frees no lock then
    fn let_go(held: std::os::fd::OwnedFd) {
        flock(&held, FlockOperation::Unlock).unwrap();
    }

    #[test]
    fn a_directory_another_process_holds_locked_is_refused_untouched() {
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        fs::create_dir_all(&target).unwrap();
        put(&target.join("keep"), b"x", 0o644);
        let held = crate::sys::fs::open(
            &target,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();

        let e = wipe_host_dir(&root, FPR, &target).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
        assert!(target.join("keep").is_file());

        let_go(held);
        let sum = wipe_host_dir(&root, FPR, &target).unwrap();
        assert!(sum.is_clean(), "{sum:?}");
        assert!(gone(&target));
    }

    #[test]
    fn a_directory_on_another_device_is_left_alone_and_reported() {
        let t = Tmp::new();
        let (_, target) = t.host(FPR);
        fs::create_dir_all(target.join("sub")).unwrap();
        put(&target.join("sub/f"), b"x", 0o644);
        put(&target.join("plain"), b"y", 0o644);
        let fd = crate::sys::fs::open(
            &target,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        // no mount can be made without privileges, so the walk is told every directory sits on another device
        let mut w = Walker {
            dev: dev_of(&fstat(&fd).unwrap()) ^ 1,
            rel: target.clone(),
            sum: Summary::default(),
        };

        assert!(!w.clear(&fd));

        assert!(gone(&target.join("plain")));
        assert!(target.join("sub/f").is_file());
        assert_eq!(w.sum.other_devices, [target.join("sub")]);
        assert!(!w.sum.is_clean());
        assert!(w.sum.problem().unwrap().contains("another device"));
    }

    #[test]
    fn a_failure_is_recorded_and_the_rest_is_still_removed() {
        let t = Tmp::new();
        let (_, target) = t.host(FPR);
        fs::create_dir_all(target.join("a")).unwrap();
        put(&target.join("a/f"), b"x", 0o644);
        put(&target.join("b"), b"y", 0o644);
        let fd = crate::sys::fs::open(
            &target,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let mut w = Walker {
            dev: dev_of(&fstat(&fd).unwrap()),
            rel: target.clone(),
            sum: Summary::default(),
        };
        // an entry that cannot be statted is recorded, not fatal
        let name = CString::new("a".repeat(300)).unwrap();
        assert!(!w.entry(&fd, &name));
        assert_eq!(w.sum.failures.len(), 1);
        assert!(w.sum.problem().unwrap().contains(&"a".repeat(300)));

        assert!(w.clear(&fd));
        assert!(gone(&target.join("a")) && gone(&target.join("b")));
        assert_eq!(w.sum.failures.len(), 1);
    }

    #[test]
    fn the_marker_names_this_process_and_is_found_until_a_wipe_removes_it() {
        assert_eq!(marker_body(7, 1_700_000_000), "pid 7\nstarted 1700000000\n");
        let t = Tmp::new();
        let (root, target) = t.host(FPR);
        crate::config::ensure_private_dir(&target).unwrap();
        assert!(!marker_present(&target));
        mark_live(&target).unwrap();
        assert!(marker_present(&target));
        let body = fs::read_to_string(target.join(MARKER)).unwrap();
        assert!(
            body.starts_with(&format!("pid {}\n", std::process::id())),
            "{body}"
        );

        wipe_host_dir(&root, FPR, &target).unwrap();
        assert!(!marker_present(&target));
    }

    #[test]
    fn host_paths_wipe_state_and_cache_and_nothing_else() {
        let t = Tmp::new();
        let dirs = Dirs::under(&t.0);
        let key = PeerKey([3; 32]);
        let paths = HostPaths::new(&dirs, &key);
        assert_eq!(paths.state(), dirs.host_state_dir(&key));
        assert_eq!(paths.cache(), dirs.blob_cache_dir(&key));

        crate::config::ensure_private_dir(&paths.state().join("overlay")).unwrap();
        mark_live(paths.state()).unwrap();
        put(&paths.state().join("overlay/work.txt"), b"w", 0o644);
        put(&paths.state().join("tree.rkyv"), b"t", 0o644);
        fs::create_dir_all(paths.cache().join("blobs/ab")).unwrap();
        put(&paths.cache().join("blobs/ab/blob"), b"b", 0o644);

        let other_state = dirs.host_state_root().join("ffffffffffffffff");
        let other_cache = dirs.cache.join("ffffffffffffffff");
        crate::config::ensure_private_dir(&dirs.config).unwrap();
        put(&dirs.config.join("identity"), b"secret", 0o600);
        put(&dirs.config.join("peers"), b"trusted", 0o600);
        for d in [&other_state, &other_cache] {
            fs::create_dir_all(d).unwrap();
            put(&d.join("keep"), b"k", 0o644);
        }

        let sum = paths.wipe().unwrap();

        assert!(sum.is_clean(), "{sum:?}");
        assert!(gone(paths.state()) && gone(paths.cache()));
        assert!(other_state.join("keep").is_file() && other_cache.join("keep").is_file());
        assert_eq!(fs::read(dirs.config.join("identity")).unwrap(), b"secret");
        assert_eq!(fs::read(dirs.config.join("peers")).unwrap(), b"trusted");
        assert!(paths.wipe().unwrap().is_clean());
    }

    const KEY: PeerKey = PeerKey([3; 32]);

    fn dirs_in(t: &Tmp) -> Dirs {
        let dirs = Dirs::under(&t.0);
        crate::config::ensure_private_dir(&dirs.cache).unwrap();
        crate::config::ensure_private_dir(&dirs.host_state_root()).unwrap();
        dirs
    }

    fn slot_of(p: &HostPaths) -> String {
        p.cache().file_name().unwrap().to_str().unwrap().to_owned()
    }

    fn live(p: &HostPaths) {
        crate::config::ensure_private_dir(p.state()).unwrap();
        mark_live(p.state()).unwrap();
        fs::create_dir_all(p.cache().join("blobs/ab")).unwrap();
        put(&p.cache().join("blobs/ab/blob"), b"b", 0o600);
    }

    // the directory as an older proj holds it, by its own flock alone
    fn hold(dir: &Path) -> std::os::fd::OwnedFd {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = crate::sys::fs::open(dir, flags, Mode::empty()).unwrap();
        flock(&fd, FlockOperation::NonBlockingLockExclusive).unwrap();
        fd
    }

    #[test]
    fn sessions_of_one_host_get_folders_of_their_own_and_free_them_when_they_end() {
        let t = Tmp::new();
        let dirs = dirs_in(&t);
        let fpr = KEY.fpr_hex();
        let first = HostPaths::claim(&dirs, &KEY).unwrap();
        live(&first);
        let second = HostPaths::claim(&dirs, &KEY).unwrap();
        assert!(!second.crashed(), "a live sibling did not crash");
        live(&second);
        assert_eq!(slot_of(&first), fpr, "the first keeps the plain name");
        assert_eq!(slot_of(&second), format!("{fpr}-2"));
        assert!(first.cache().join("blobs/ab/blob").is_file());

        // clearing a claimed slot keeps it claimed until the session lets go of it
        assert!(first.wipe().unwrap().is_clean());
        assert!(gone(first.state()));
        assert_eq!(names(first.cache()), 0);
        let third = HostPaths::claim(&dirs, &KEY).unwrap();
        assert_eq!(slot_of(&third), format!("{fpr}-3"));
        let (at, state) = (first.cache().to_owned(), first.state().to_owned());
        drop(first);
        assert!(gone(&at) && gone(&state));
        assert!(second.state().join(MARKER).is_file(), "the sibling stays");
        assert_eq!(slot_of(&HostPaths::claim(&dirs, &KEY).unwrap()), fpr);
    }

    fn names(p: &Path) -> usize {
        fs::read_dir(p).unwrap().count()
    }

    #[test]
    fn slots_claimed_at_once_are_all_different_and_the_last_one_is_refused_by_name() {
        let t = Tmp::new();
        let dirs = dirs_in(&t);
        let start = std::sync::Barrier::new(SLOTS_MAX + 4);
        let got: Vec<io::Result<HostPaths>> = std::thread::scope(|sc| {
            let all: Vec<_> = (0..SLOTS_MAX + 4)
                .map(|_| {
                    sc.spawn(|| {
                        start.wait();
                        HostPaths::claim(&dirs, &KEY)
                    })
                })
                .collect();
            all.into_iter().map(|j| j.join().unwrap()).collect()
        });
        let mut taken: Vec<String> = got.iter().flatten().map(slot_of).collect();
        let n = taken.len();
        taken.sort();
        taken.dedup();
        assert_eq!(taken.len(), n, "no slot twice");
        // a claim that clears a dead slot holds it for a moment, which another may pass over
        let mut held: Vec<HostPaths> = got.into_iter().flatten().collect();
        while held.len() < SLOTS_MAX {
            held.push(HostPaths::claim(&dirs, &KEY).unwrap());
        }
        let e = HostPaths::claim(&dirs, &KEY).err().unwrap();
        assert!(
            e.to_string().contains("16 sessions") && e.to_string().contains("proj status"),
            "{e}"
        );
    }

    #[test]
    fn a_slot_a_crashed_session_left_is_cleared_by_the_next_join_which_says_so() {
        let t = Tmp::new();
        let dirs = dirs_in(&t);
        let dead = HostPaths::named(&dirs, &slot_name(&KEY.fpr_hex(), 3));
        live(&dead);
        let other = HostPaths::named(&dirs, "ffffffffffffffff-2");
        live(&other);
        let next = HostPaths::claim(&dirs, &KEY).unwrap();
        assert_eq!(slot_of(&next), KEY.fpr_hex());
        assert!(next.crashed());
        assert!(gone(dead.state()) && gone(dead.cache()));
        assert!(other.state().join(MARKER).is_file(), "another host's stays");
        drop(next);

        let plain = HostPaths::new(&dirs, &KEY);
        live(&plain);
        let again = HostPaths::claim(&dirs, &KEY).unwrap();
        assert!(again.crashed());
        assert!(again.wipe().unwrap().is_clean());
        assert!(!again.crashed());
    }

    #[test]
    fn an_older_proj_and_a_new_one_leave_each_others_folders_alone() {
        let t = Tmp::new();
        let dirs = dirs_in(&t);
        let old = HostPaths::new(&dirs, &KEY);
        live(&old);
        let held = hold(old.cache());
        let new = HostPaths::claim(&dirs, &KEY).unwrap();
        assert_eq!(slot_of(&new), format!("{}-2", KEY.fpr_hex()));
        assert!(old.state().join(MARKER).is_file());
        assert!(old.cache().join("blobs/ab/blob").is_file());
        let_go(held);
        drop(new);

        // the other way round: the older one wipes the plain folder first, and is refused while it is taken
        let new = HostPaths::claim(&dirs, &KEY).unwrap();
        live(&new);
        let e = wipe_host_dir(&dirs.cache, &KEY.fpr_hex(), new.cache()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        assert!(new.state().join(MARKER).is_file());
    }

    #[test]
    fn an_open_cache_keeps_its_slot_and_refuses_the_wipe() {
        let t = Tmp::new();
        let dirs = dirs_in(&t);
        let paths = HostPaths::claim(&dirs, &KEY).unwrap();
        let cfg = CacheConfig {
            dir: paths.cache().to_owned(),
            cap: Some(1 << 20),
        };
        let cache = paths.open_cache(&cfg, RemoteSlot::new()).unwrap();
        let e = paths.wipe().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        let at = paths.cache().to_owned();
        drop(paths);
        assert!(
            at.join("blobs").is_dir(),
            "nothing goes under an open cache"
        );
        let next = HostPaths::claim(&dirs, &KEY).unwrap();
        assert_eq!(slot_of(&next), format!("{}-2", KEY.fpr_hex()));
        drop((cache, next));
        assert_eq!(
            slot_of(&HostPaths::claim(&dirs, &KEY).unwrap()),
            KEY.fpr_hex()
        );
    }

    #[test]
    fn only_the_exact_names_of_slots_are_ever_removed() {
        for n in [
            "00112233aabbccdd-0",
            "00112233aabbccdd-1",
            "00112233aabbccdd-02",
            "00112233aabbccdd-17",
            "00112233aabbccdd-2x",
            "00112233aabbccdd-",
            "00112233aabbccdd--2",
            "00112233aabbccdd-2-3",
            "00112233aabbccd-2",
            "0112233aabbccddee-2",
            "00112233aabbccdg-2",
            "",
        ] {
            assert_eq!(slot_host(n), None, "{n}");
            let e = check_target(Path::new("/c"), n, &Path::new("/c").join(n)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{n}");
        }
        for n in [FPR, "00112233aabbccdd-2", "00112233aabbccdd-16"] {
            assert_eq!(slot_host(n), Some(FPR));
            assert!(check_target(Path::new("/c"), n, &Path::new("/c").join(n)).is_ok());
        }
        assert!(check_target(Path::new("/c"), FPR, Path::new("/c/00112233aabbccdd-2")).is_err());
    }

    #[test]
    fn a_link_standing_where_a_slot_belongs_is_replaced_and_not_followed() {
        let t = Tmp::new();
        let dirs = dirs_in(&t);
        let outside = t.path("outside");
        fs::create_dir_all(&outside).unwrap();
        put(&outside.join("precious.txt"), b"keep", 0o644);
        symlink(&outside, dirs.blob_cache_dir(&KEY)).unwrap();
        let p = HostPaths::claim(&dirs, &KEY).unwrap();
        assert!(fs::symlink_metadata(p.cache()).unwrap().is_dir());
        p.wipe().unwrap();
        drop(p);
        assert_eq!(fs::read(outside.join("precious.txt")).unwrap(), b"keep");
    }

    #[test]
    fn a_mount_point_is_told_from_a_plain_directory() {
        let t = Tmp::new();
        let dir = t.path("mnt");
        fs::create_dir_all(&dir).unwrap();
        let dev = device_of(&dir).unwrap();
        assert!(!is_mounted_over(&dir, Some(dev)));
        assert!(!is_mounted_over(&dir, None));
        assert!(is_mounted_over(&dir, Some(dev ^ 1)));
        assert!(!is_mounted_over(&t.path("absent"), Some(dev)));
        assert_eq!(device_of(&t.path("absent")), None);
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;
    use std::fs;

    const FPR: &str = "00112233aabbccdd";

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("proj-wipe-win-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        crate::sys::paths::canonicalize(&p).unwrap()
    }

    #[test]
    fn a_host_dir_goes_whole_and_nothing_outside_it_is_touched() {
        let root = scratch("whole");
        let outside = scratch("outside");
        fs::write(outside.join("keep"), b"x").unwrap();
        let target = root.join(FPR);
        fs::create_dir_all(target.join("a/b")).unwrap();
        fs::write(target.join("a/b/f"), b"12345").unwrap();
        fs::write(target.join("ro"), b"r").unwrap();
        let mut p = fs::metadata(target.join("ro")).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(target.join("ro"), p).unwrap();
        crate::sys::symlink(&outside, target.join("link")).unwrap();
        let sum = wipe_host_dir(&root, FPR, &target).unwrap();
        assert!(sum.is_clean(), "{:?}", sum.problem());
        assert!(!target.exists());
        assert_eq!(sum.bytes, 6);
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"x");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_held_directory_lock_refuses_the_wipe() {
        let root = scratch("held");
        let target = root.join(FPR);
        fs::create_dir_all(&target).unwrap();
        let fd = crate::sys::fs::open(
            &target,
            crate::sys::fs::OFlags::RDONLY | crate::sys::fs::OFlags::DIRECTORY,
            crate::sys::fs::Mode::empty(),
        )
        .unwrap();
        let _held = crate::sys::lock_dir(crate::sys::fd::AsFd::as_fd(&fd)).unwrap();
        let e = wipe_host_dir(&root, FPR, &target).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn only_the_fingerprint_child_of_the_root_is_ever_wiped() {
        let root = scratch("refuse");
        assert!(wipe_host_dir(&root, FPR, &root.join("other")).is_err());
        assert!(wipe_host_dir(&root, "not-hex", &root.join("not-hex")).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
