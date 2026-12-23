// bounded retention for stale on-disk state; runs at most daily and never touches a live session
use super::wipe;
use crate::sys::fd::OwnedFd;
use crate::sys::fs::{FlockOperation, Mode, OFlags};
use crate::{
    config::{self, Dirs},
    crypto::trust::now_unix,
    links,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime},
};

const STAMP_FILE: &str = "retain-stamp";
const EVERY_S: u64 = 86_400;
const HOST_AGE: Duration = Duration::from_secs(14 * 86_400);
const PROJECT_AGE: Duration = Duration::from_secs(90 * 86_400);
const LINK_AGE_S: u64 = 30 * 86_400;
const SCRATCH_AGE: Duration = Duration::from_secs(86_400);
const SOCKET_AGE: Duration = Duration::from_secs(3_600);
const PROBE_PREFIX: &str = ".doctor-";
const UPDATE_PREFIX: &str = "proj-update-";
const TRASH_PREFIX: &str = ".trash-";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub hosts: usize,
    pub projects: usize,
    pub sockets: usize,
    pub scratch: usize,
    pub links: usize,
}

fn due(dirs: &Dirs, now: u64) -> bool {
    let last = fs::read_to_string(dirs.state.join(STAMP_FILE))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0);
    now.saturating_sub(last) >= EVERY_S
}

// starts the sweep in the background when a day has passed since the last finished one
pub fn schedule(dirs: &Dirs) {
    let now = now_unix();
    if !due(dirs, now) {
        return;
    }
    let dirs = dirs.clone();
    let _ = thread::Builder::new()
        .name("proj-retain".into())
        .spawn(move || {
            sweep(&dirs, now);
            let _ = config::write_private(&dirs.state, STAMP_FILE, now.to_string().as_bytes());
        });
}

pub fn sweep(dirs: &Dirs, now: u64) -> Swept {
    let live = live_roots(dirs);
    Swept {
        hosts: stale_hosts(dirs, HOST_AGE),
        projects: stale_projects(dirs, PROJECT_AGE, &live),
        links: links::prune_missing(dirs, now, LINK_AGE_S).unwrap_or(0),
        ..tidy(dirs)
    }
}

// the quick part of the sweep, safe at any moment: sockets whose process is gone and scratch left by one that died
pub fn tidy(dirs: &Dirs) -> Swept {
    Swept {
        sockets: dead_sockets(dirs.ctl_sockets(), SOCKET_AGE),
        scratch: leftovers(&dirs.cache, PROBE_PREFIX, SCRATCH_AGE)
            + leftovers(&std::env::temp_dir(), UPDATE_PREFIX, SCRATCH_AGE),
        ..Swept::default()
    }
}

// the state ids of every folder a running host serves
fn live_roots(dirs: &Dirs) -> Vec<String> {
    crate::tui::app::attach::scan(dirs)
        .iter()
        .filter_map(|s| s.root.as_deref())
        .map(config::path_id)
        .collect()
}

// the newest change in a directory or among its direct entries
fn newest(dir: &Path) -> Option<SystemTime> {
    let mut at = fs::symlink_metadata(dir).ok()?.modified().ok()?;
    for e in fs::read_dir(dir).ok()?.flatten() {
        if let Ok(t) = e.metadata().and_then(|m| m.modified()) {
            at = at.max(t);
        }
    }
    Some(at)
}

fn older_than(t: Option<SystemTime>, age: Duration) -> bool {
    t.is_some_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d >= age))
}

fn real_dirs(root: &Path, name_ok: impl Fn(&str) -> bool) -> Vec<(String, PathBuf)> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let is_dir = e.file_type().ok()?.is_dir();
            (is_dir && name_ok(&name)).then(|| (name, e.path()))
        })
        .collect()
}

fn is_slot(name: &str) -> bool {
    wipe::slot_host(name).is_some()
}

// the lock on the blob cache refuses the removal while any proj process has it open
fn stale_hosts(dirs: &Dirs, age: Duration) -> usize {
    let (cache_root, state_root) = (dirs.cache.clone(), dirs.host_state_root());
    let mut names: Vec<String> = real_dirs(&cache_root, is_slot)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for (n, _) in real_dirs(&state_root, is_slot) {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let mut removed = 0;
    for name in names {
        let (cache, state) = (cache_root.join(&name), state_root.join(&name));
        let fresh = |p: &Path| p.exists() && !older_than(newest(p), age);
        if fresh(&cache) || fresh(&state) {
            continue;
        }
        if wipe::HostPaths::named(dirs, &name)
            .wipe()
            .is_ok_and(|sum| sum.removed > 0)
        {
            removed += 1;
        }
    }
    removed
}

// the engine lock of a project state dir when no engine holds it; the sweep keeps it while it removes the dir
fn lock_idle(dir: &Path) -> Option<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dfd = crate::sys::fs::open(dir, flags, Mode::empty()).ok()?;
    let fd = crate::sys::fs::openat(
        &dfd,
        crate::host::LOCK_FILE,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .ok()?;
    crate::sys::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive).ok()?;
    Some(fd)
}

// whether anything in the dir but its lock changed within `age`
fn touched_within(dir: &Path, age: Duration) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return true;
    };
    rd.flatten()
        .filter(|e| e.file_name() != crate::host::LOCK_FILE)
        .any(|e| !older_than(e.metadata().and_then(|m| m.modified()).ok(), age))
}

// a locked dir is in use; renaming aside under the lock means an engine never opens a half-removed one
fn stale_projects(dirs: &Dirs, age: Duration, live: &[String]) -> usize {
    let root = dirs.state.join("projects");
    let mut removed = 0;
    for (name, path) in real_dirs(&root, |_| true) {
        // left by a sweep cut off mid-removal; no engine opens it by this name
        if name.starts_with(TRASH_PREFIX) {
            let _ = fs::remove_dir_all(&path);
            continue;
        }
        if live.contains(&name) || !older_than(newest(&path), age) {
            continue;
        }
        let Some(lock) = lock_idle(&path) else {
            continue;
        };
        if touched_within(&path, age) {
            continue;
        }
        let Some(aside) = move_aside(&root, &name) else {
            continue;
        };
        drop(lock);
        removed += 1;
        let _ = fs::remove_dir_all(&aside);
    }
    removed
}

// renames `root/name` to a fresh trash name in the same dir, never over an existing entry
fn move_aside(root: &Path, name: &str) -> Option<PathBuf> {
    let mut r = [0u8; 8];
    getrandom::fill(&mut r).ok()?;
    let aside = root.join(format!(
        "{TRASH_PREFIX}{name}-{}",
        crate::crypto::trust::hex(&r)
    ));
    let dir = crate::sys::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).ok()?;
    let to = aside.file_name()?.to_str()?;
    crate::sys::fs::renameat_with(&dir, name, &dir, to, crate::sys::fs::RenameFlags::NOREPLACE)
        .ok()?;
    Some(aside)
}

fn dead_sockets(socks: Vec<PathBuf>, age: Duration) -> usize {
    let mut removed = 0;
    for p in socks {
        let old = fs::symlink_metadata(&p)
            .ok()
            .and_then(|m| m.modified().ok());
        if !older_than(old, age) {
            continue;
        }
        let refused = matches!(crate::sys::ipc::connect(&p), Err(e) if e.kind() == io::ErrorKind::ConnectionRefused);
        if refused && fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

// entries of ours left by a process that died before it cleaned up
fn leftovers(dir: &Path, prefix: &str, age: Duration) -> usize {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if !crate::sys::private::is_mine(&e.path()) || !older_than(m.modified().ok(), age) {
            continue;
        }
        let ok = if m.is_dir() {
            fs::remove_dir_all(e.path())
        } else if m.is_file() {
            fs::remove_file(e.path())
        } else {
            continue;
        };
        if ok.is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    fn scratch(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!(
            "proj-retain-{tag}-{}",
            crate::crypto::trust::hex(&r)
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&p)
            .unwrap();
        fs::canonicalize(&p).unwrap()
    }

    fn dirs_under(base: &Path) -> Dirs {
        let dirs = Dirs::under(base);
        for d in [&dirs.config, &dirs.state, &dirs.cache] {
            config::ensure_private_dir(d).unwrap();
        }
        dirs
    }

    fn backdate_secs(p: &Path, secs: u64) {
        let t = crate::sys::fs::Timespec {
            tv_sec: (now_unix() - secs) as _,
            tv_nsec: 0,
        };
        let ts = crate::sys::fs::Timestamps {
            last_access: t,
            last_modification: t,
        };
        crate::sys::fs::utimensat(
            rustix::fs::CWD,
            p,
            &ts,
            crate::sys::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }

    fn backdate(p: &Path, days: u64) {
        backdate_secs(p, days * 86_400);
    }

    fn host_dir(root: &Path, fpr: &str, days: u64) -> PathBuf {
        let d = root.join(fpr);
        fs::create_dir_all(&d).unwrap();
        let f = d.join("blob");
        fs::write(&f, b"x").unwrap();
        backdate(&f, days);
        backdate(&d, days);
        d
    }

    #[test]
    fn only_idle_unlocked_host_dirs_go() {
        let base = scratch("hosts");
        let dirs = dirs_under(&base);
        let (old, fresh, held) = ("0011223344556677", "8899aabbccddeeff", "0123456789abcdef");
        let state = dirs.host_state_root();
        for (f, days) in [(old, 40), (fresh, 1), (held, 40)] {
            host_dir(&dirs.cache, f, days);
            host_dir(&state, f, days);
        }
        fs::create_dir_all(dirs.cache.join("not-a-host")).unwrap();
        let lock = fs::File::open(dirs.cache.join(held)).unwrap();
        crate::sys::fs::flock(
            &lock,
            crate::sys::fs::FlockOperation::NonBlockingLockExclusive,
        )
        .unwrap();
        assert_eq!(stale_hosts(&dirs, HOST_AGE), 1);
        assert!(!dirs.cache.join(old).exists() && !state.join(old).exists());
        assert!(dirs.cache.join(fresh).exists() && state.join(fresh).exists());
        assert!(dirs.cache.join(held).exists(), "a locked cache is in use");
        assert!(dirs.cache.join("not-a-host").exists());
        drop(lock);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn slots_are_swept_like_the_plain_folders_and_a_live_one_stays() {
        let base = scratch("slots");
        let dirs = dirs_under(&base);
        let fpr = "0011223344556677";
        let state = dirs.host_state_root();
        let (dead, live, odd) = (format!("{fpr}-2"), format!("{fpr}-3"), format!("{fpr}-17"));
        for n in [&dead, &live, &odd] {
            host_dir(&dirs.cache, n, 40);
            host_dir(&state, n, 40);
        }
        let lock = fs::File::open(dirs.cache.join(&live)).unwrap();
        crate::sys::fs::flock(
            &lock,
            crate::sys::fs::FlockOperation::NonBlockingLockExclusive,
        )
        .unwrap();
        assert_eq!(stale_hosts(&dirs, HOST_AGE), 1);
        assert!(!dirs.cache.join(&dead).exists() && !state.join(&dead).exists());
        for n in [&live, &odd] {
            assert!(dirs.cache.join(n).join("blob").exists(), "{n}");
            assert!(state.join(n).join("blob").exists(), "{n}");
        }
        drop(lock);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn project_state_goes_when_old_unless_a_host_serves_it() {
        let base = scratch("projects");
        let dirs = dirs_under(&base);
        let root = dirs.state.join("projects");
        for (id, days) in [
            ("aaaaaaaaaaaa", 200),
            ("bbbbbbbbbbbb", 200),
            ("cccccccccccc", 3),
        ] {
            host_dir(&root, id, days);
        }
        assert_eq!(
            stale_projects(&dirs, PROJECT_AGE, &["bbbbbbbbbbbb".to_owned()]),
            1
        );
        assert!(!root.join("aaaaaaaaaaaa").exists());
        assert!(root.join("bbbbbbbbbbbb").exists() && root.join("cccccccccccc").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_project_dir_whose_engine_lock_is_held_is_never_removed() {
        let base = scratch("held");
        let dirs = dirs_under(&base);
        let root = dirs.state.join("projects");
        let (held, free) = ("dddddddddddd", "eeeeeeeeeeee");
        for id in [held, free] {
            host_dir(&root, id, 200);
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(held).join(crate::host::LOCK_FILE))
            .unwrap();
        crate::sys::fs::flock(
            &lock,
            crate::sys::fs::FlockOperation::NonBlockingLockExclusive,
        )
        .unwrap();
        backdate(&root.join(held).join(crate::host::LOCK_FILE), 200);
        backdate(&root.join(held), 200);
        assert_eq!(stale_projects(&dirs, PROJECT_AGE, &[]), 1);
        assert!(
            root.join(held).join("blob").exists(),
            "a host holding the lock keeps its state"
        );
        assert!(!root.join(free).exists(), "an unlocked stale dir goes");
        drop(lock);
        // a process another test is spawning holds a copy of the descriptor, and so the lock, until its exec
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut swept = stale_projects(&dirs, PROJECT_AGE, &[]);
        while swept == 0 && root.join(held).exists() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            swept = stale_projects(&dirs, PROJECT_AGE, &[]);
        }
        assert_eq!(swept, 1);
        assert!(!root.join(held).exists());
        fs::remove_dir_all(&base).unwrap();
    }

    // a removal that stops partway must not leave a lockless half of the dir under the name an engine opens
    #[test]
    fn a_project_dir_is_moved_aside_before_it_is_removed() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch("aside");
        let dirs = dirs_under(&base);
        let root = dirs.state.join("projects");
        let id = "ffffffffffff";
        let d = host_dir(&root, id, 200);
        let stuck = d.join("stuck");
        fs::create_dir(&stuck).unwrap();
        fs::write(stuck.join("f"), b"x").unwrap();
        backdate(&stuck.join("f"), 200);
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o500)).unwrap();
        backdate(&stuck, 200);
        backdate(&d, 200);
        stale_projects(&dirs, PROJECT_AGE, &[]);
        assert!(
            !root.join(id).exists(),
            "nothing is left under the project's name"
        );
        let trash = real_dirs(&root, |n| n.starts_with(".trash-"));
        assert_eq!(trash.len(), 1, "what could not be removed waits aside");
        fs::set_permissions(trash[0].1.join("stuck"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(stale_projects(&dirs, PROJECT_AGE, &[]), 0);
        assert!(
            real_dirs(&root, |_| true).is_empty(),
            "the next sweep finishes it"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn crashed_scratch_goes_but_foreign_names_stay() {
        let base = scratch("scratch");
        let old = base.join(".doctor-1-a");
        let recent = base.join(".doctor-2-a");
        let other = base.join("keep");
        for p in [&old, &recent, &other] {
            fs::write(p, b"x").unwrap();
        }
        backdate(&old, 3);
        backdate(&other, 3);
        let dir = base.join(".doctor-9-b");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f"), b"x").unwrap();
        backdate(&dir, 3);
        assert_eq!(leftovers(&base, PROBE_PREFIX, SCRATCH_AGE), 2);
        assert!(!old.exists() && !dir.exists());
        assert!(recent.exists() && other.exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn dead_sockets_are_removed_and_live_ones_kept() {
        let base = scratch("s");
        let live_path = base.join("live.sock");
        let dead_path = base.join("dead.sock");
        let _live = std::os::unix::net::UnixListener::bind(&live_path).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&dead_path).unwrap());
        assert!(dead_path.exists(), "a dropped listener leaves its file");
        for p in [&live_path, &dead_path] {
            backdate_secs(p, 7_200);
        }
        // a child another test forks can briefly hold the dead listener open (macos sets cloexec after socket())
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let mut removed = dead_sockets(vec![live_path.clone(), dead_path.clone()], SOCKET_AGE);
        while removed == 0 && dead_path.exists() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            removed = dead_sockets(vec![live_path.clone(), dead_path.clone()], SOCKET_AGE);
        }
        assert_eq!(removed, 1);
        assert!(live_path.exists() && !dead_path.exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn tidy_removes_only_dead_sockets_and_old_scratch_and_nothing_else() {
        let base = scratch("tidy");
        let dirs = dirs_under(&base);
        let dead = dirs.ctl_socket("host", "tidy").unwrap();
        drop(std::os::unix::net::UnixListener::bind(&dead).unwrap());
        backdate_secs(&dead, 7_200);
        let old = dirs.cache.join(".doctor-1-a");
        fs::write(&old, b"x").unwrap();
        backdate(&old, 3);
        let host = host_dir(&dirs.cache, "0011223344556677", 40);
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let mut done = tidy(&dirs);
        while dead.exists() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            let more = tidy(&dirs);
            done.sockets += more.sockets;
        }
        assert!(done.sockets >= 1 && done.scratch >= 1, "{done:?}");
        assert!(!dead.exists() && !old.exists());
        assert!(host.exists(), "tidy never touches host caches");
        assert_eq!((done.hosts, done.projects, done.links), (0, 0, 0));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_sweep_runs_once_a_day() {
        let base = scratch("due");
        let dirs = dirs_under(&base);
        assert!(due(&dirs, 1_000_000));
        config::write_private(&dirs.state, STAMP_FILE, b"1000000").unwrap();
        assert!(!due(&dirs, 1_000_000 + EVERY_S - 1));
        assert!(due(&dirs, 1_000_000 + EVERY_S));
        fs::remove_dir_all(&base).unwrap();
    }
}
