use crate::{
    index::tree::StatKey,
    proto::{Kind, Name, RelPath},
};
use crossbeam_channel::Sender;
use fd::{AsFd, BorrowedFd, OwnedFd};
use rustc_hash::FxHashMap;
use std::{
    io,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub mod capacity;
pub mod detach;
pub mod errno;
pub mod fd;
pub mod fs;
#[cfg(unix)]
pub mod fs_unix;
#[cfg(windows)]
pub mod fs_windows;
pub mod ipc;
pub mod opener;
pub mod pad_table;
pub mod paths;
pub mod private;
pub mod proc;
#[cfg(unix)]
pub mod signal;
pub mod tty;
#[cfg(unix)]
pub use signal::signals;
#[cfg(windows)]
pub use windows::signal::signals;

#[cfg(target_os = "macos")]
pub mod macos {
    pub mod dir;
    pub mod fsevents;
    pub mod fskit;
    pub mod fuse3;
}

#[cfg(target_os = "linux")]
pub mod linux {
    pub mod dir;
    pub mod inotify;
}

#[cfg(windows)]
pub mod windows {
    pub mod dir;
    pub mod errno;
    pub mod fs;
    pub mod fsp;
    pub mod meta;
    pub mod nt;
    pub mod registry;
    pub mod signal;
    pub mod volume;
    pub mod watch;
}

#[cfg(unix)]
use fs_unix as fs_impl;
#[cfg(unix)]
pub use fs_unix::{
    SWAP_MOVES, clone_at, exchange_checked, fdatasync, fsync, full_fsync, idle_thread_io,
    lower_thread_priority, move_over_checked, open_beneath_mode, peer_uid, probe_fold,
    rename_noreplace, stat_key_at,
};
#[cfg(windows)]
use fs_windows as fs_impl;
#[cfg(windows)]
pub use fs_windows::{
    SWAP_MOVES, clone_at, exchange_checked, fdatasync, fsync, full_fsync, lower_thread_priority,
    move_over_checked, open_beneath_mode, probe_fold, rename_noreplace, stat_key_at,
};

// the signal numbers proj handles; windows console events arrive as these too
pub mod sig {
    #[cfg(unix)]
    pub const INT: i32 = libc::SIGINT;
    #[cfg(unix)]
    pub const TERM: i32 = libc::SIGTERM;
    #[cfg(unix)]
    pub const HUP: i32 = libc::SIGHUP;
    #[cfg(windows)]
    pub const INT: i32 = 2;
    #[cfg(windows)]
    pub const TERM: i32 = 15;
    #[cfg(windows)]
    pub const HUP: i32 = 1;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Swap {
    Committed,
    Raced,
}

// ctime is excluded: the exchange itself bumps ctime on both inodes
pub fn same_version(a: &StatKey, b: &StatKey) -> bool {
    a.dev == b.dev
        && a.ino == b.ino
        && a.size == b.size
        && a.mtime_ns == b.mtime_ns
        && a.mode == b.mode
}

// the bytes are those of `b`: a chmod alone changes the version but not the content
pub fn same_bytes(a: &StatKey, b: &StatKey) -> bool {
    a.dev == b.dev && a.ino == b.ino && a.size == b.size && a.mtime_ns == b.mtime_ns
}

#[derive(Clone, Debug)]
pub struct DirEntryPlus {
    pub name: Name,
    pub kind: Option<Kind>,
    pub stat: StatKey,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ResumeToken {
    pub volume: [u8; 16],
    pub event_id: u64,
}

pub mod wflag {
    pub const CREATED: u32 = 1;
    pub const REMOVED: u32 = 2;
    pub const RENAMED: u32 = 4;
    pub const MODIFIED: u32 = 8;
    pub const ATTRIB: u32 = 16;
    pub const IS_DIR: u32 = 32;
    pub const OWN: u32 = 64;
    pub const RESCAN: u32 = 128;
    pub const OVERFLOW: u32 = 256;
}
const ECHO_TTL: Duration = Duration::from_secs(2);
const ECHO_PURGE: usize = 1_024;

struct Echo {
    tmp: String,
    left: u8,
    // the second half of a swap is still to come
    #[cfg(target_os = "linux")]
    half: bool,
    until: Instant,
}

#[cfg(windows)]
fn is_aside(tmp: &str) -> bool {
    tmp.strip_prefix(crate::proto::path::TMP_PREFIX)
        .is_some_and(|rest| rest.starts_with(fs_windows::ASIDE))
}

#[cfg(unix)]
fn is_aside(_: &str) -> bool {
    false
}

// the committer's renames from its own temp names: a watcher drops exactly these, nothing else
#[derive(Default)]
pub struct Echoes {
    on: AtomicBool,
    m: Mutex<FxHashMap<RelPath, Echo>>,
}

impl Echoes {
    pub fn enable(&self) {
        self.on.store(true, Ordering::Release);
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    // moves: how many rename events name `path` (two for an exchange)
    pub fn expect(&self, path: &RelPath, tmp: &str, moves: u8) {
        if !self.on.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let mut m = lock(&self.m);
        if m.len() >= ECHO_PURGE {
            m.retain(|_, e| e.until > now);
        }
        m.insert(
            path.clone(),
            Echo {
                tmp: tmp.to_owned(),
                left: moves,
                #[cfg(target_os = "linux")]
                half: false,
                until: now + ECHO_TTL,
            },
        );
    }

    // true when this rename of `path` paired with `tmp` is the one expected; consumes it
    pub fn take(&self, path: &RelPath, tmp: &str) -> bool {
        let mut m = lock(&self.m);
        let Some(e) = m.get_mut(path) else {
            return false;
        };
        if (e.tmp != tmp && !is_aside(tmp)) || e.until <= Instant::now() {
            return false;
        }
        e.left = e.left.saturating_sub(1);
        #[cfg(target_os = "linux")]
        {
            e.half = e.left > 0;
        }
        if e.left == 0 {
            m.remove(path);
        }
        true
    }

    // events were lost, and with them maybe one half of a swap: no other rename is to be taken for it
    #[cfg(target_os = "linux")]
    pub fn lost(&self) {
        lock(&self.m).retain(|_, e| !e.half && e.left < 2);
    }

    // the same for what a swap takes away from `path`, heard of before the temp name it goes to: nothing comes between
    // the two halves
    #[cfg(target_os = "linux")]
    pub fn take_half(&self, path: &RelPath) -> bool {
        let mut m = lock(&self.m);
        let due = |e: &Echo| e.half && e.until > Instant::now();
        m.get(path).is_some_and(due) && m.remove(path).is_some()
    }
}

#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub path: RelPath,
    pub flags: u32,
    pub cookie: u32,
}

pub type DirFilter = Arc<dyn Fn(&RelPath) -> bool + Send + Sync>;

pub trait Watcher: Send {
    fn set_excludes(&mut self, dirs: &[RelPath]) -> io::Result<()>;
    fn watch_dir(&mut self, dir: &RelPath) -> io::Result<()>;
    fn unwatch_dir(&mut self, dir: &RelPath);
    fn resume_token(&self) -> Option<ResumeToken>;
    fn watch_usage(&self) -> Option<(usize, usize)> {
        None
    }
    // true once since the watcher last had to drop a batch on a full channel
    fn take_overflow(&self) -> bool {
        false
    }
}

// for a root only the engine writes to: no events exist, and rescans are asked for explicitly
pub struct NullWatcher;

impl Watcher for NullWatcher {
    fn set_excludes(&mut self, _: &[RelPath]) -> io::Result<()> {
        Ok(())
    }
    fn watch_dir(&mut self, _: &RelPath) -> io::Result<()> {
        Ok(())
    }
    fn unwatch_dir(&mut self, _: &RelPath) {}
    fn resume_token(&self) -> Option<ResumeToken> {
        None
    }
}

pub fn start_watcher(
    root: &Path,
    resume: Option<ResumeToken>,
    tx: Sender<Vec<WatchEvent>>,
) -> io::Result<Box<dyn Watcher>> {
    start_watcher_filtered(root, resume, tx, None)
}

pub fn start_watcher_filtered(
    root: &Path,
    resume: Option<ResumeToken>,
    tx: Sender<Vec<WatchEvent>>,
    accept: Option<DirFilter>,
) -> io::Result<Box<dyn Watcher>> {
    start_watcher_echoes(root, resume, tx, accept, Arc::default())
}

pub fn start_watcher_echoes(
    root: &Path,
    resume: Option<ResumeToken>,
    tx: Sender<Vec<WatchEvent>>,
    accept: Option<DirFilter>,
    echoes: Arc<Echoes>,
) -> io::Result<Box<dyn Watcher>> {
    #[cfg(target_os = "macos")]
    {
        let _ = echoes;
        Ok(Box::new(macos::fsevents::FsEventsWatcher::start(
            root, resume, tx, accept,
        )?))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = resume;
        Ok(Box::new(linux::inotify::InotifyWatcher::start(
            root, tx, accept, echoes,
        )?))
    }
    #[cfg(windows)]
    {
        let _ = resume;
        Ok(Box::new(windows::watch::DirWatcher::start(
            root, tx, accept, echoes,
        )?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (root, resume, tx, accept, echoes);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no file watcher on this platform",
        ))
    }
}

#[cfg(windows)]
pub use windows::volume::volume_of;

// (filesystem type, on a local disk, case sensitive) of the volume holding path
#[cfg(target_os = "macos")]
pub fn volume_of(path: &Path) -> io::Result<(String, bool, bool)> {
    let st = rustix::fs::statfs(path)?;
    let ty: Vec<u8> = st
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let local = st.f_flags & libc::MNT_LOCAL as u32 != 0;
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // safety: c is a valid nul-terminated path for the duration of the call.
    let cs = unsafe { libc::pathconf(c.as_ptr(), libc::_PC_CASE_SENSITIVE) };
    Ok((String::from_utf8_lossy(&ty).into_owned(), local, cs == 1))
}

// icloud drive and file provider placeholders (dataless files) fail to read instead of downloading on scan or hash
pub fn keep_dataless() {
    #[cfg(target_os = "macos")]
    {
        const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
        const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
        const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: libc::c_int = 1;
        unsafe extern "C" {
            fn setiopolicy_np(
                iotype: libc::c_int,
                scope: libc::c_int,
                policy: libc::c_int,
            ) -> libc::c_int;
        }
        // safety: setiopolicy_np takes three plain ints and only changes this process's io policy.
        unsafe {
            setiopolicy_np(
                IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
                IOPOL_SCOPE_PROCESS,
                IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
            );
        }
    }
}

// a replacement written through a temp keeps the old file's extended attributes and acl (tags, quarantine, forks)
pub fn copy_xattrs(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // safety: both fds are open for the call and a null state is allowed by fcopyfile.
        let r = unsafe {
            libc::fcopyfile(
                from.as_raw_fd(),
                to.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_XATTR | libc::COPYFILE_ACL,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        windows::meta::copy_meta(from, to)
    }
    #[cfg(target_os = "linux")]
    {
        // linux caps a name list and a value at 64 KiB each
        const XATTR_MAX: usize = 1 << 16;
        let mut names = vec![0u8; XATTR_MAX];
        let got = rustix::fs::flistxattr(from, &mut names[..])?;
        if got == 0 {
            return Ok(());
        }
        let mut rest = &names[..got.min(XATTR_MAX)];
        let mut val = vec![0u8; XATTR_MAX];
        while let Ok(n) = std::ffi::CStr::from_bytes_until_nul(rest) {
            rest = &rest[n.to_bytes_with_nul().len()..];
            // security and trusted names may be refused to an unprivileged host; the rest still copy
            if let Ok(l) = rustix::fs::fgetxattr(from, n, &mut val[..]) {
                let v = &val[..l.min(XATTR_MAX)];
                let _ = rustix::fs::fsetxattr(to, n, v, rustix::fs::XattrFlags::empty());
            }
        }
        Ok(())
    }
}

// whether an entry that resolves under `name` is stored under exactly that spelling (folding volumes resolve others too)
pub fn spelled_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    if macos::dir::stored_name_at(dir, name)? == name.as_bytes() {
        return Ok(true);
    }
    // the slow path also settles hard links, whose stored name may be another link's
    let d = fs::openat(
        dir,
        ".",
        fs::OFlags::RDONLY | fs::OFlags::DIRECTORY | fs::OFlags::CLOEXEC,
        fs::Mode::empty(),
    )?;
    let mut ents = Vec::new();
    read_dir_plus(d.as_fd(), &mut ents)?;
    Ok(ents.iter().any(|e| e.name.as_str() == name))
}

pub fn read_dir_plus(dir: BorrowedFd<'_>, out: &mut Vec<DirEntryPlus>) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::dir::read_dir_plus(dir, out)
    }
    #[cfg(target_os = "linux")]
    {
        linux::dir::read_dir_plus(dir, out)
    }
    #[cfg(windows)]
    {
        windows::dir::read_dir_plus(dir, out)
    }
}

pub(crate) fn read_dir_plus_current(
    dir: BorrowedFd<'_>,
    out: &mut Vec<DirEntryPlus>,
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::dir::read_dir_plus_current(dir, out)
    }
    #[cfg(target_os = "linux")]
    {
        linux::dir::read_dir_plus_current(dir, out)
    }
    #[cfg(windows)]
    {
        windows::dir::read_dir_plus_current(dir, out)
    }
}

// every entry name in dir, the internal temp names included
pub fn read_names(dir: BorrowedFd<'_>, out: &mut Vec<String>) -> io::Result<()> {
    #[cfg(unix)]
    {
        for ent in rustix::fs::Dir::read_from(dir)?.flatten() {
            if let Ok(n) = ent.file_name().to_str()
                && n != "."
                && n != ".."
            {
                out.push(n.to_owned());
            }
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        windows::dir::names(dir, out)
    }
}

pub fn open_beneath(root: BorrowedFd<'_>, p: &RelPath, flags: fs::OFlags) -> io::Result<OwnedFd> {
    fs_impl::open_beneath(root, p, flags)
}

#[cfg(unix)]
pub fn exchange(dir: BorrowedFd<'_>, a: &str, b: &str) -> io::Result<()> {
    fs_unix::exchange(dir, a, b)
}

pub fn clone_or_copy(src: BorrowedFd<'_>, dst: BorrowedFd<'_>) -> io::Result<()> {
    fs_impl::clone_or_copy(src, dst)
}

pub fn stat_key(fd: BorrowedFd<'_>) -> io::Result<StatKey> {
    fs_impl::stat_key(fd)
}

// the key of what `path` names now; `follow` resolves a final link as stat does, otherwise as lstat
pub fn stat_key_path(path: &Path, follow: bool) -> io::Result<StatKey> {
    if follow {
        let fd = fs::open(path, fs::OFlags::RDONLY, fs::Mode::empty())?;
        return stat_key(fd.as_fd());
    }
    match (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        (Some(d), Some(n)) if !d.as_os_str().is_empty() => {
            let d = fs::open(
                d,
                fs::OFlags::RDONLY | fs::OFlags::DIRECTORY,
                fs::Mode::empty(),
            )?;
            stat_key_at(d.as_fd(), n)
        }
        _ => {
            let fd = fs::open(
                path,
                fs::OFlags::RDONLY | fs::OFlags::NOFOLLOW,
                fs::Mode::empty(),
            )?;
            stat_key(fd.as_fd())
        }
    }
}

pub(crate) const S_IFMT: u32 = 0o170_000;
pub(crate) const S_IFREG: u32 = 0o100_000;
pub(crate) const S_IFDIR: u32 = 0o040_000;
pub(crate) const S_IFLNK: u32 = 0o120_000;

pub fn kind_of_mode(mode: u32) -> Option<Kind> {
    match mode & S_IFMT {
        S_IFREG => Some(Kind::File),
        S_IFDIR => Some(Kind::Dir),
        S_IFLNK => Some(Kind::Symlink),
        _ => None,
    }
}

#[cfg(unix)]
pub(crate) fn ts_ns(sec: i64, nsec: i64) -> i64 {
    sec.saturating_mul(1_000_000_000).saturating_add(nsec)
}

// directory sizes are filesystem bookkeeping, so every stat key reports them as 0
pub(crate) fn key_size(mode: u32, size: u64) -> u64 {
    if mode & S_IFMT == S_IFDIR { 0 } else { size }
}

pub(crate) fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// true when path lies strictly inside one of dirs
pub(crate) fn strictly_under(path: &RelPath, dirs: &[RelPath]) -> bool {
    dirs.iter().any(|d| path != d && path.starts_with(d))
}

// a std open that never follows a final link; nonblock keeps a fifo from stalling the open on unix
pub fn open_nofollow(
    o: &mut std::fs::OpenOptions,
    p: &Path,
    nonblock: bool,
) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let extra = if nonblock { libc::O_NONBLOCK } else { 0 };
        o.custom_flags(libc::O_NOFOLLOW | extra).open(p)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _ = nonblock;
        let f = o
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)?;
        let (attrs, tag) = windows::fs::attr_tag(f.as_fd())?;
        if windows::fs::is_link(attrs, tag) {
            return Err(fs::Errno::LOOP.into());
        }
        Ok(f)
    }
}

// owner-only on unix; on windows the private directory holding the file already restricts it
pub fn private_mode(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    {
        std::os::unix::fs::OpenOptionsExt::mode(o, 0o600)
    }
    #[cfg(windows)]
    {
        o
    }
}

// makes a rename inside dir durable
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        let d = fs::open(
            dir,
            fs::OFlags::RDONLY | fs::OFlags::DIRECTORY,
            fs::Mode::empty(),
        )?;
        Ok(fs::fsync(d.as_fd())?)
    }
}

// whether another filesystem starts at `at`
#[cfg(unix)]
pub fn is_mount_point(at: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let own = std::fs::metadata(at)?.dev();
    match at.parent() {
        Some(up) => Ok(std::fs::metadata(up)?.dev() != own),
        None => Ok(true),
    }
}

// sends what the kernel still holds dirty under a mount to the filesystem serving it, and returns once that
// is written. a path that is no mount has nothing to flush; winfsp has no such call
pub fn flush_mount(mount: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        if !is_mount_point(mount)? {
            return Ok(());
        }
        sync_volume(mount)
    }
    #[cfg(windows)]
    {
        let _ = mount;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn sync_volume(mount: &Path) -> io::Result<()> {
    Ok(rustix::fs::syncfs(std::fs::File::open(mount)?)?)
}

// sync(2) flushes every disk of the machine and does not wait; this covers the one volume and does
#[cfg(target_os = "macos")]
fn sync_volume(mount: &Path) -> io::Result<()> {
    const SYNC_VOLUME_WAIT: libc::c_int = 0x02;
    unsafe extern "C" {
        fn sync_volume_np(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int;
    }
    let c = std::ffi::CString::new(mount.as_os_str().as_encoded_bytes())
        .map_err(|_| invalid("a path with a nul byte"))?;
    // safety: c is a valid nul-terminated path for the duration of the call.
    if unsafe { sync_volume_np(c.as_ptr(), SYNC_VOLUME_WAIT) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn sync_volume(_: &Path) -> io::Result<()> {
    rustix::fs::sync();
    Ok(())
}

#[cfg(all(test, unix))]
mod mount_tests {
    use super::*;

    #[test]
    fn only_a_mount_is_flushed() {
        let plain = std::env::temp_dir().join(format!("proj-flush-{}", std::process::id()));
        std::fs::create_dir_all(&plain).unwrap();
        assert!(!is_mount_point(&plain).unwrap());
        assert!(is_mount_point(Path::new("/dev")).unwrap());
        flush_mount(&plain).unwrap();
        let _ = std::fs::remove_dir(&plain);
        let gone = flush_mount(&plain).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
    }
}

// a symlink for tests; windows makes a directory link when the target is a directory now
#[cfg(test)]
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let link = link.as_ref();
        let target = std::path::PathBuf::from(target.as_ref().to_string_lossy().replace('/', "\\"));
        let resolved = link
            .parent()
            .map_or_else(|| target.clone(), |p| p.join(&target));
        if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(&target, link)
        } else {
            std::os::windows::fs::symlink_file(&target, link)
        }
    }
}

#[cfg(all(test, windows))]
pub fn write_program(p: &Path, text: &str) {
    std::fs::write(p, text).unwrap();
}

// a script to be run at once. it is written by another process: a child forked meanwhile by another test holds what is
// open for writing here, and a program that is open for writing does not start
#[cfg(all(test, unix))]
pub fn write_program(p: &Path, text: &str) {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut sh = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(p)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let written = sh.stdin.take().unwrap().write_all(text.as_bytes());
    assert!(sh.wait().unwrap().success() && written.is_ok());
}

// a chmod for tests: mode bits on unix, $LXMOD and the read-only attribute on windows
#[cfg(test)]
pub fn chmod(p: impl AsRef<Path>, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let fd = fs::open(p.as_ref(), fs::OFlags::RDONLY, fs::Mode::empty())?;
        Ok(fs::fchmod(fd.as_fd(), fs::Mode::from_bits_truncate(mode))?)
    }
}

#[cfg(test)]
pub fn mode_of(p: impl AsRef<Path>) -> u32 {
    stat_key_path(p.as_ref(), true).map_or(0, |k| k.mode & 0o7777)
}

// ntfs keeps times in 100 ns ticks; a requested time lands rounded down to what the filesystem stores
#[cfg(windows)]
pub const MTIME_RES_NS: i64 = 100;
#[cfg(unix)]
pub const MTIME_RES_NS: i64 = 1;

pub fn stored_mtime(ns: i64) -> i64 {
    ns - ns.rem_euclid(MTIME_RES_NS)
}

// the same file through a new read-only handle, whatever it is named now
#[cfg(windows)]
pub fn reopen_read(fd: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
    Ok(windows::fs::reopen(
        fd,
        FILE_GENERIC_READ,
        windows_sys::Wdk::Storage::FileSystem::FILE_OPEN_REPARSE_POINT,
    )?)
}

// an exclusive lock on a directory, held for as long as the guard lives
pub struct DirLock {
    // the directory itself on unix, the lock file in it on windows
    held: OwnedFd,
}

impl DirLock {
    // whether `dir` still names what this lock is on: a lock on a directory removed meanwhile holds nothing
    pub fn is_at(&self, dir: &Path) -> bool {
        #[cfg(unix)]
        let at = stat_key_path(dir, false);
        #[cfg(windows)]
        let at = stat_key_path(&dir.join(DIR_LOCK_FILE), false);
        match (stat_key(self.held.as_fd()), at) {
            (Ok(a), Ok(b)) => (a.dev, a.ino) == (b.dev, b.ino),
            _ => false,
        }
    }
}

// a lock that another holder has, as `lock_dir` reports it on either system
pub fn is_locked(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::WouldBlock || fs::Errno::from_io_error(e) == Some(fs::Errno::AGAIN)
}

// a child forked while the lock is held keeps its own copy of the open description until it execs, so closing
// the descriptor would not release the flock: unlock explicitly
#[cfg(unix)]
impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = fs::flock(&self.held, fs::FlockOperation::Unlock);
    }
}

// windows locks byte ranges of files, never a directory, so the lock lives on a file inside it
#[cfg(windows)]
pub const DIR_LOCK_FILE: &str = ".proj-dir.lock";

// would-block when another holder has it; on unix the lock is the directory's own flock
pub fn lock_dir(dir: BorrowedFd<'_>) -> io::Result<DirLock> {
    #[cfg(unix)]
    {
        fs::flock(dir, fs::FlockOperation::NonBlockingLockExclusive)?;
        Ok(DirLock {
            held: dir.try_clone_to_owned()?,
        })
    }
    #[cfg(windows)]
    {
        let f = fs::openat(
            dir,
            DIR_LOCK_FILE,
            fs::OFlags::RDWR | fs::OFlags::CREATE | fs::OFlags::NOFOLLOW,
            fs::Mode::from_bits_truncate(0o600),
        )?;
        fs::flock(f.as_fd(), fs::FlockOperation::NonBlockingLockExclusive)?;
        Ok(DirLock { held: f })
    }
}

// a second name for the file `from` names, as linkat does without following a final link
pub fn link_at(
    from_dir: BorrowedFd<'_>,
    from: &str,
    to_dir: BorrowedFd<'_>,
    to: &str,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        Ok(rustix::fs::linkat(
            from_dir,
            from,
            to_dir,
            to,
            rustix::fs::AtFlags::empty(),
        )?)
    }
    #[cfg(windows)]
    {
        let f = fs::openat(
            from_dir,
            from,
            fs::OFlags::RDONLY | fs::OFlags::NOFOLLOW,
            fs::Mode::empty(),
        )?;
        Ok(windows::fs::link_handle(f.as_fd(), to_dir, to)?)
    }
}
