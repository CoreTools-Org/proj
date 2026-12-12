// one recursive ReadDirectoryChangesExW on the root; excludes, the dir filter and unwatched dirs are applied per event
use crate::{
    proto::{RelPath, path::TMP_PREFIX},
    sys::{DirFilter, Echoes, ResumeToken, WatchEvent, Watcher, lock, strictly_under, wflag},
};
use crossbeam_channel::{SendTimeoutError, Sender};
use std::{
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, HANDLE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
        FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
        FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE,
        FILE_NOTIFY_EXTENDED_INFORMATION, ReadDirectoryChangesExW,
        ReadDirectoryNotifyExtendedInformation, SYNCHRONIZE,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
    },
};

const READ_BUF: usize = 64 << 10;
// how long a removal at the end of one read waits for the addition or rename that may complete it in the next
const PAIR_WAIT_MS: u32 = 20;
const SEND_POLL: Duration = Duration::from_millis(100);
const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION
    | FILE_NOTIFY_CHANGE_SECURITY;

struct Event(HANDLE);

impl Event {
    fn new() -> io::Result<Self> {
        // safety: an unnamed manual-reset event with default security.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // safety: the event handle is owned here and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

// safety: an event handle may be signalled and waited on from any thread.
unsafe impl Send for Event {}
// safety: as above; the handle value is never mutated.
unsafe impl Sync for Event {}

struct Rules {
    excludes: Vec<RelPath>,
    unwatched: Vec<RelPath>,
    accept: Option<DirFilter>,
}

impl Rules {
    // what inotify would watch: the event's directory and each above it allowed, none unwatched
    fn delivers(&self, path: &RelPath) -> bool {
        if strictly_under(path, &self.unwatched) {
            return false;
        }
        let Some((parent, _)) = path.split_last() else {
            return true;
        };
        let mut at = 0;
        while at < parent.len() {
            let end = parent[at..].find('/').map_or(parent.len(), |i| at + i);
            let Ok(d) = RelPath::new(&parent[..end]) else {
                return false;
            };
            if self.excludes.iter().any(|e| d.starts_with(e))
                || self.accept.as_ref().is_some_and(|f| !f(&d))
            {
                return false;
            }
            at = end + 1;
        }
        true
    }

    fn allowed_dir(&self, dir: &RelPath) -> bool {
        self.delivers(dir)
            && !self.excludes.iter().any(|e| dir.starts_with(e))
            && self.accept.as_ref().is_none_or(|f| f(dir))
    }
}

struct Shared {
    rules: Mutex<Rules>,
    stop: AtomicBool,
    wake: Event,
    echoes: Arc<Echoes>,
}

pub struct DirWatcher {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl DirWatcher {
    pub fn start(
        root: &Path,
        tx: Sender<Vec<WatchEvent>>,
        accept: Option<DirFilter>,
        echoes: Arc<Echoes>,
    ) -> io::Result<Self> {
        let dir = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | SYNCHRONIZE)
            .share_mode(super::nt::SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(root)?;
        echoes.enable();
        let shared = Arc::new(Shared {
            rules: Mutex::new(Rules {
                excludes: Vec::new(),
                unwatched: Vec::new(),
                accept,
            }),
            stop: AtomicBool::new(false),
            wake: Event::new()?,
            echoes,
        });
        let done = Event::new()?;
        let mut ov: Box<OVERLAPPED> = Box::new(
            // safety: an all-zero overlapped is its documented initial state.
            unsafe { std::mem::zeroed() },
        );
        ov.hEvent = done.0;
        let mut buf = vec![0u64; READ_BUF / 8];
        // the first request is queued before start returns, so no change made after it is missed
        arm(&dir, &mut buf, &mut ov)?;
        let sh = shared.clone();
        let req = Request { dir, buf, ov, done };
        let thread = std::thread::Builder::new()
            .name("proj-dirwatch".into())
            .spawn(move || reader(req, &sh, &tx))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }
}

impl Watcher for DirWatcher {
    fn set_excludes(&mut self, dirs: &[RelPath]) -> io::Result<()> {
        lock(&self.shared.rules).excludes = dirs.to_vec();
        Ok(())
    }

    fn watch_dir(&mut self, dir: &RelPath) -> io::Result<()> {
        lock(&self.shared.rules)
            .unwatched
            .retain(|u| !u.starts_with(dir));
        Ok(())
    }

    fn unwatch_dir(&mut self, dir: &RelPath) {
        let mut r = lock(&self.shared.rules);
        r.unwatched.retain(|u| !u.starts_with(dir));
        r.unwatched.push(dir.clone());
    }

    fn resume_token(&self) -> Option<ResumeToken> {
        None
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        // safety: the wake event lives as long as the shared state.
        unsafe { SetEvent(self.shared.wake.0) };
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn arm(dir: &std::fs::File, buf: &mut [u64], ov: &mut OVERLAPPED) -> io::Result<()> {
    // safety: buf and ov stay alive and unmoved until the request completes or is cancelled and reaped.
    let ok = unsafe {
        ReadDirectoryChangesExW(
            dir.as_raw_handle() as HANDLE,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            1,
            FILTER,
            null_mut(),
            ov,
            None,
            ReadDirectoryNotifyExtendedInformation,
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(e);
        }
    }
    Ok(())
}

fn deliver(tx: &Sender<Vec<WatchEvent>>, stop: &AtomicBool, mut batch: Vec<WatchEvent>) -> bool {
    loop {
        match tx.send_timeout(batch, SEND_POLL) {
            Ok(()) => return true,
            Err(SendTimeoutError::Disconnected(_)) => return false,
            Err(SendTimeoutError::Timeout(b)) => {
                if stop.load(Ordering::Acquire) {
                    return false;
                }
                batch = b;
            }
        }
    }
}

fn rescan_root() -> WatchEvent {
    WatchEvent {
        path: RelPath::root(),
        flags: wflag::RESCAN | wflag::OVERFLOW,
        cookie: 0,
    }
}

#[derive(Clone)]
struct Note {
    action: u32,
    dir: bool,
    id: i64,
    name: String,
}

fn notes(buf: &[u64], len: usize) -> Vec<Note> {
    let bytes = buf.as_ptr().cast::<u8>();
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + std::mem::size_of::<FILE_NOTIFY_EXTENDED_INFORMATION>() <= len {
        // safety: at is a record offset inside the filled region; records are only dword-aligned, so the header is copied out.
        let r = unsafe {
            bytes
                .add(at)
                .cast::<FILE_NOTIFY_EXTENDED_INFORMATION>()
                .read_unaligned()
        };
        let name_at = at + std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName);
        let n = r.FileNameLength as usize / 2;
        // safety: the kernel wrote FileNameLength bytes of name after the record header.
        let w = unsafe { std::slice::from_raw_parts(bytes.add(name_at).cast::<u16>(), n) };
        if let Ok(s) = String::from_utf16(w) {
            out.push(Note {
                action: r.Action,
                dir: r.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                id: r.FileId,
                name: s.replace('\\', "/"),
            });
        }
        if r.NextEntryOffset == 0 {
            break;
        }
        at += r.NextEntryOffset as usize;
    }
    out
}

// the outstanding request: the kernel writes into buf and signals done through ov until it is reaped
struct Request {
    dir: std::fs::File,
    buf: Vec<u64>,
    ov: Box<OVERLAPPED>,
    done: Event,
}

// safety: the request is moved to the reader thread once and touched only there.
unsafe impl Send for Request {}

fn reader(req: Request, sh: &Shared, tx: &Sender<Vec<WatchEvent>>) {
    let Request {
        dir,
        mut buf,
        mut ov,
        done,
    } = req;
    let h = dir.as_raw_handle() as HANDLE;
    let mut cookie: u32 = 0;
    let mut held: Vec<Note> = Vec::new();
    loop {
        let waits = [done.0, sh.wake.0];
        let limit = if held.is_empty() {
            INFINITE
        } else {
            PAIR_WAIT_MS
        };
        // safety: both handles stay open for the wait.
        let w = unsafe { WaitForMultipleObjects(2, waits.as_ptr(), 0, limit) };
        if w == WAIT_TIMEOUT {
            let mut out = Vec::new();
            translate(&std::mem::take(&mut held), sh, &mut cookie, &mut out);
            if !out.is_empty() && !deliver(tx, &sh.stop, out) {
                // safety: ov names the outstanding request; reaping it keeps buf alive until the kernel is done.
                unsafe {
                    CancelIoEx(h, &*ov);
                    let mut n = 0;
                    GetOverlappedResult(h, &*ov, &mut n, 1);
                }
                return;
            }
            continue;
        }
        if w != WAIT_OBJECT_0 || sh.stop.load(Ordering::Acquire) {
            // safety: ov names the outstanding request; reaping it keeps buf alive until the kernel is done.
            unsafe {
                CancelIoEx(h, &*ov);
                let mut n = 0;
                GetOverlappedResult(h, &*ov, &mut n, 1);
            }
            return;
        }
        let mut n = 0u32;
        // safety: the request completed, so its result is final.
        let ok = unsafe { GetOverlappedResult(h, &*ov, &mut n, 0) };
        let mut out = Vec::new();
        if ok == 0 {
            match io::Error::last_os_error().raw_os_error().map(|c| c as u32) {
                Some(ERROR_NOTIFY_ENUM_DIR) => out.push(rescan_root()),
                Some(ERROR_OPERATION_ABORTED) => return,
                _ => {
                    if !sh.stop.load(Ordering::Acquire) {
                        let _ = deliver(tx, &sh.stop, vec![rescan_root()]);
                    }
                    return;
                }
            }
        } else if n == 0 {
            held.clear();
            out.push(rescan_root());
        } else {
            let mut got = std::mem::take(&mut held);
            got.extend(notes(&buf, n as usize));
            let keep = unfinished_tail(&got);
            held = got.split_off(keep);
            translate(&got, sh, &mut cookie, &mut out);
        }
        // safety: the event is reset before the next request is queued on it.
        unsafe { windows_sys::Win32::System::Threading::ResetEvent(done.0) };
        if arm(&dir, &mut buf, &mut ov).is_err() {
            let _ = deliver(tx, &sh.stop, vec![rescan_root()]);
            return;
        }
        if !out.is_empty() && !deliver(tx, &sh.stop, out) {
            // safety: as on stop above.
            unsafe {
                CancelIoEx(h, &*ov);
                let mut n = 0;
                GetOverlappedResult(h, &*ov, &mut n, 1);
            }
            return;
        }
    }
}

// a removal or a rename's old name at the very end may be completed by the next read
fn unfinished_tail(got: &[Note]) -> usize {
    let mut k = got.len();
    if k > 0 && got[k - 1].action == FILE_ACTION_RENAMED_OLD_NAME {
        k -= 1;
    }
    if k > 0 && got[k - 1].action == FILE_ACTION_REMOVED {
        k -= 1;
    }
    k
}

fn translate(got: &[Note], sh: &Shared, cookie: &mut u32, out: &mut Vec<WatchEvent>) {
    let rules = lock(&sh.rules);
    let mut fresh: Vec<RelPath> = Vec::new();
    let mut i = 0;
    while i < got.len() {
        let n = &got[i];
        // a rename over an existing name first reports the displaced file removed; inotify reports only the rename
        if n.action == FILE_ACTION_REMOVED {
            let mut j = i + 1;
            while got
                .get(j)
                .is_some_and(|r| r.action == FILE_ACTION_REMOVED && r.name == n.name)
            {
                j += 1;
            }
            if let (Some(a), Some(b)) = (got.get(j), got.get(j + 1))
                && a.action == FILE_ACTION_RENAMED_OLD_NAME
                && b.action == FILE_ACTION_RENAMED_NEW_NAME
                && b.name == n.name
            {
                i = j;
                continue;
            }
        }
        // a rename pair, or a cross-directory move that windows reports as a removal then an addition of one file id
        let pair = match (n.action, got.get(i + 1)) {
            (FILE_ACTION_RENAMED_OLD_NAME, Some(m)) if m.action == FILE_ACTION_RENAMED_NEW_NAME => {
                Some(m)
            }
            (FILE_ACTION_REMOVED, Some(m))
                if m.action == FILE_ACTION_ADDED && m.id == n.id && n.id != 0 =>
            {
                Some(m)
            }
            _ => None,
        };
        if let Some(m) = pair {
            i += 2;
            *cookie = cookie.wrapping_add(1).max(1);
            let echo = !m.dir
                && match (RelPath::new(&n.name), RelPath::new(&m.name)) {
                    (Err(_), Ok(to)) => tmp_leaf(&n.name).is_some_and(|t| sh.echoes.take(&to, t)),
                    (Ok(from), Err(_)) => {
                        tmp_leaf(&m.name).is_some_and(|t| sh.echoes.take(&from, t))
                    }
                    _ => false,
                };
            if echo {
                continue;
            }
            let is_dir = if m.dir { wflag::IS_DIR } else { 0 };
            for (name, _) in [(&n.name, 0), (&m.name, 1)] {
                if let Ok(p) = RelPath::new(name)
                    && rules.delivers(&p)
                {
                    out.push(WatchEvent {
                        path: p,
                        flags: wflag::RENAMED | is_dir,
                        cookie: *cookie,
                    });
                }
            }
            if m.dir
                && let Ok(to) = RelPath::new(&m.name)
                && rules.allowed_dir(&to)
            {
                fresh.push(to);
            }
            continue;
        }
        i += 1;
        let Ok(p) = RelPath::new(&n.name) else {
            continue;
        };
        if !rules.delivers(&p) {
            continue;
        }
        let is_dir = if n.dir { wflag::IS_DIR } else { 0 };
        let flags = match n.action {
            FILE_ACTION_ADDED => {
                if n.dir && rules.allowed_dir(&p) {
                    fresh.push(p.clone());
                }
                wflag::CREATED | is_dir
            }
            FILE_ACTION_REMOVED => wflag::REMOVED | is_dir,
            // a directory's own timestamps move with every child change, which inotify never reports
            FILE_ACTION_MODIFIED if n.dir => continue,
            FILE_ACTION_MODIFIED => wflag::MODIFIED,
            FILE_ACTION_RENAMED_OLD_NAME | FILE_ACTION_RENAMED_NEW_NAME => wflag::RENAMED | is_dir,
            _ => continue,
        };
        out.push(WatchEvent {
            path: p,
            flags,
            cookie: 0,
        });
    }
    // a directory that arrived whole is rescanned, as its contents raised no events of their own
    for dir in fresh {
        out.push(WatchEvent {
            path: dir,
            flags: wflag::RESCAN | wflag::IS_DIR,
            cookie: 0,
        });
    }
    out.retain(|e| e.path.is_root() || !strictly_under(&e.path, &rules.excludes));
}

fn tmp_leaf(path: &str) -> Option<&str> {
    let leaf = path.rsplit('/').next()?;
    leaf.starts_with(TMP_PREFIX).then_some(leaf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{
        fd::AsFd, fs as sfs, start_watcher, start_watcher_echoes, start_watcher_filtered,
    };
    use crossbeam_channel::Receiver;
    use std::{fs, path::PathBuf, time::Instant};

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("proj-sys-rdcw-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(crate::sys::paths::canonicalize(&p).unwrap())
    }

    fn wait(
        rx: &Receiver<Vec<WatchEvent>>,
        seen: &mut Vec<WatchEvent>,
        pred: impl Fn(&WatchEvent) -> bool,
    ) -> WatchEvent {
        if let Some(e) = seen.iter().find(|e| pred(e)) {
            return e.clone();
        }
        let end = Instant::now() + Duration::from_secs(10);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if let Ok(batch) = rx.recv_timeout(left) {
                seen.extend(batch);
                if let Some(e) = seen.iter().find(|e| pred(e)) {
                    return e.clone();
                }
            }
        }
        panic!("event not delivered; saw {seen:?}");
    }

    fn is(e: &WatchEvent, path: &str, flag: u32) -> bool {
        e.path.as_str() == path && e.flags & flag == flag
    }

    #[test]
    fn delivers_create_modify_rename_delete_and_new_dirs() {
        let t = tmp("basic");
        fs::create_dir(t.0.join("pre")).unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let w = start_watcher(&t.0, None, tx).unwrap();
        let mut seen = Vec::new();

        fs::write(t.0.join("a.txt"), b"1").unwrap();
        wait(&rx, &mut seen, |e| is(e, "a.txt", wflag::CREATED));
        fs::write(t.0.join("pre/in.txt"), b"1").unwrap();
        wait(&rx, &mut seen, |e| is(e, "pre/in.txt", wflag::CREATED));

        seen.clear();
        fs::OpenOptions::new()
            .append(true)
            .open(t.0.join("a.txt"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"2"))
            .unwrap();
        wait(&rx, &mut seen, |e| is(e, "a.txt", wflag::MODIFIED));

        seen.clear();
        fs::rename(t.0.join("a.txt"), t.0.join("b.txt")).unwrap();
        let from = wait(&rx, &mut seen, |e| is(e, "a.txt", wflag::RENAMED));
        let to = wait(&rx, &mut seen, |e| is(e, "b.txt", wflag::RENAMED));
        assert_ne!(from.cookie, 0);
        assert_eq!(from.cookie, to.cookie);

        seen.clear();
        fs::rename(t.0.join("b.txt"), t.0.join("pre/c.txt")).unwrap();
        let from = wait(&rx, &mut seen, |e| is(e, "b.txt", wflag::RENAMED));
        let to = wait(&rx, &mut seen, |e| is(e, "pre/c.txt", wflag::RENAMED));
        assert_eq!(from.cookie, to.cookie);

        seen.clear();
        fs::remove_file(t.0.join("pre/c.txt")).unwrap();
        wait(&rx, &mut seen, |e| is(e, "pre/c.txt", wflag::REMOVED));

        seen.clear();
        fs::create_dir(t.0.join("new")).unwrap();
        wait(&rx, &mut seen, |e| {
            is(e, "new", wflag::CREATED | wflag::IS_DIR)
        });
        wait(&rx, &mut seen, |e| {
            is(e, "new", wflag::RESCAN | wflag::IS_DIR)
        });
        fs::create_dir(t.0.join("new/deep")).unwrap();
        fs::write(t.0.join("new/deep/x"), b"1").unwrap();
        wait(&rx, &mut seen, |e| is(e, "new/deep/x", wflag::CREATED));

        seen.clear();
        fs::rename(t.0.join("new"), t.0.join("moved")).unwrap();
        wait(&rx, &mut seen, |e| {
            is(e, "moved", wflag::RENAMED | wflag::IS_DIR)
        });
        fs::write(t.0.join("moved/deep/y"), b"1").unwrap();
        wait(&rx, &mut seen, |e| is(e, "moved/deep/y", wflag::CREATED));
        drop(w);
    }

    #[test]
    fn filter_excludes_and_unwatched_dirs_skip_their_events() {
        let t = tmp("filter");
        fs::create_dir_all(t.0.join("keep")).unwrap();
        fs::create_dir_all(t.0.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(t.0.join("target")).unwrap();
        fs::create_dir_all(t.0.join("quiet")).unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let accept: DirFilter =
            Arc::new(|p: &RelPath| !p.components().any(|c| c == "node_modules"));
        let mut w = start_watcher_filtered(&t.0, None, tx, Some(accept)).unwrap();
        w.set_excludes(&[RelPath::new("target").unwrap()]).unwrap();
        w.unwatch_dir(&RelPath::new("quiet").unwrap());
        let mut seen = Vec::new();

        fs::write(t.0.join("node_modules/pkg/a"), b"1").unwrap();
        fs::write(t.0.join("target/b"), b"1").unwrap();
        fs::write(t.0.join("quiet/c"), b"1").unwrap();
        fs::write(t.0.join("keep/d"), b"1").unwrap();
        wait(&rx, &mut seen, |e| is(e, "keep/d", wflag::CREATED));
        assert!(
            !seen.iter().any(|e| {
                let p = e.path.as_str();
                p.starts_with("node_modules/")
                    || p.starts_with("target/")
                    || p.starts_with("quiet/")
            }),
            "{seen:?}"
        );
        w.watch_dir(&RelPath::new("quiet").unwrap()).unwrap();
        fs::write(t.0.join("quiet/e"), b"1").unwrap();
        wait(&rx, &mut seen, |e| is(e, "quiet/e", wflag::CREATED));
        drop(w);
    }

    #[test]
    fn committer_swaps_and_removals_are_dropped_and_every_other_edit_is_not() {
        let t = tmp("echo");
        fs::write(t.0.join("f.rs"), b"0").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let echoes = Arc::new(Echoes::default());
        let w = start_watcher_echoes(&t.0, None, tx, None, echoes.clone()).unwrap();
        let mut seen = Vec::new();
        let f = RelPath::new("f.rs").unwrap();
        let dir = sfs::open(
            &t.0,
            sfs::OFlags::RDONLY | sfs::OFlags::DIRECTORY,
            sfs::Mode::empty(),
        )
        .unwrap();
        let mark = |name: &str| {
            fs::write(t.0.join(name), b"m").unwrap();
            name.to_owned()
        };

        // the committer's guarded replace of f.rs with its temp
        let ours = format!("{TMP_PREFIX}00ab1");
        fs::write(t.0.join(&ours), b"1").unwrap();
        echoes.expect(&f, &ours, crate::sys::SWAP_MOVES);
        let old =
            sfs::openat(dir.as_fd(), "f.rs", sfs::OFlags::RDONLY, sfs::Mode::empty()).unwrap();
        let k = crate::sys::stat_key(old.as_fd()).unwrap();
        assert_eq!(
            crate::sys::exchange_checked(dir.as_fd(), &ours, "f.rs", old.as_fd(), &k).unwrap(),
            crate::sys::Swap::Committed
        );
        drop(old);
        let m = mark("m1");
        wait(&rx, &mut seen, |e| e.path.as_str() == m);
        // ntfs refreshes the renamed entry, which arrives as a modification the applier finds already indexed
        assert!(
            !seen
                .iter()
                .any(|e| e.path == f && e.flags & !wflag::MODIFIED != 0),
            "own swap leaked: {seen:?}"
        );

        // the committer moving f.rs aside to remove it
        seen.clear();
        let aside = format!("{TMP_PREFIX}00ab2");
        echoes.expect(&f, &aside, 1);
        crate::sys::rename_noreplace(dir.as_fd(), "f.rs", &aside).unwrap();
        let m = mark("m2");
        wait(&rx, &mut seen, |e| e.path.as_str() == m);
        assert!(
            !seen.iter().any(|e| e.path == f),
            "own removal leaked: {seen:?}"
        );

        // an unexpected temp rename, a save from another name and a plain write all arrive
        seen.clear();
        fs::rename(t.0.join(&aside), t.0.join("f.rs")).unwrap();
        wait(&rx, &mut seen, |e| is(e, "f.rs", wflag::RENAMED));
        seen.clear();
        echoes.expect(&f, &format!("{TMP_PREFIX}00ab3"), 1);
        fs::write(t.0.join("f.rs.tmp"), b"3").unwrap();
        fs::rename(t.0.join("f.rs.tmp"), t.0.join("f.rs")).unwrap();
        wait(&rx, &mut seen, |e| is(e, "f.rs", wflag::RENAMED));
        seen.clear();
        fs::write(t.0.join("f.rs"), b"4").unwrap();
        wait(&rx, &mut seen, |e| is(e, "f.rs", wflag::MODIFIED));
        drop(w);
    }

    #[test]
    fn a_full_channel_ends_in_a_rescan_of_the_root() {
        let t = tmp("overflow");
        let (tx, rx) = crossbeam_channel::bounded(1);
        let w = start_watcher(&t.0, None, tx).unwrap();
        fs::write(t.0.join("first"), b"1").unwrap();
        let start = Instant::now();
        while rx.is_empty() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        // the reader is parked in send, so the kernel's buffer for the next request overflows
        for i in 0..20_000 {
            fs::write(t.0.join(format!("f{i}")), b"").unwrap();
        }
        let mut seen = Vec::new();
        wait(&rx, &mut seen, |e| {
            e.path.is_root()
                && e.flags & (wflag::RESCAN | wflag::OVERFLOW) == wflag::RESCAN | wflag::OVERFLOW
        });
        drop(w);
    }
}
