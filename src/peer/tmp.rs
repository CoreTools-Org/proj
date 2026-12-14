// temp paths for pulls under <state>/shared-tmp/<node>/<rand>/<name>: private, owner-checked, gone when the node quits
use super::offers::file_name;
use crate::{
    config::write_private,
    crypto::trust::{hex, now_unix},
    guest::wipe::{self, Summary},
    sys::{
        self, DirLock,
        fd::{AsFd, OwnedFd},
        fs::{FlockOperation, Mode, OFlags},
        lock, private,
    },
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

pub const TMP_DIR: &str = "shared-tmp";
pub const OWNER_FILE: &str = "owner";
const NODE_ID_BYTES: usize = 8;
// a node directory without an owner file may still be being set up
const SETUP_GRACE: Duration = Duration::from_secs(60);

pub(crate) fn random_hex(n: usize) -> io::Result<String> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|_| io::Error::other("system random source failed"))?;
    Ok(hex(&b))
}

fn is_node_id(s: &str) -> bool {
    s.len() == NODE_ID_BYTES * 2 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// mkdir never follows a final link and the lstat check refuses one, so each private parent pins the next
pub(crate) fn private_dirs(base: &Path, comps: &[&str]) -> io::Result<PathBuf> {
    private::check_dir(base)?;
    let mut p = base.to_path_buf();
    for c in comps {
        if c.is_empty() || *c == "." || *c == ".." || c.contains(['/', '\\']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{c:?} is not a single path component"),
            ));
        }
        p.push(c);
        match private::create_new_dir(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        private::check_dir(&p)?;
    }
    Ok(p)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub pid: u32,
    pub started: u64,
    // when the owning process started, as the system reports it; tells a live owner from a reused pid
    pub pstart: Option<u64>,
}

fn owner_body(o: Owner) -> String {
    let mut b = format!("pid {}\nstarted {}\n", o.pid, o.started);
    if let Some(p) = o.pstart {
        b.push_str(&format!("pstart {p}\n"));
    }
    b
}

pub fn read_owner(dir: &Path) -> Option<Owner> {
    let raw = crate::config::read_private(&dir.join(OWNER_FILE), 256).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix(' '))
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    Some(Owner {
        pid: u32::try_from(field("pid")?).ok()?,
        started: field("started")?,
        pstart: field("pstart"),
    })
}

fn pid_alive(pid: u32) -> bool {
    sys::proc::Group::from_pid(pid, false).is_none_or(|g| g.alive())
}

// a directory this node owns for as long as it runs; its lock tells a sweeping node it is alive
pub(crate) struct NodeDir {
    root: PathBuf,
    id: String,
    path: PathBuf,
    held: Mutex<Option<(OwnedFd, Option<DirLock>)>>,
}

impl NodeDir {
    // `root` must already be a private directory of ours
    pub(crate) fn create(root: &Path) -> io::Result<Self> {
        let (id, path) = loop {
            let id = random_hex(NODE_ID_BYTES)?;
            let path = root.join(&id);
            match private::create_new_dir(&path) {
                Ok(()) => break (id, path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        };
        private::check_dir(&path)?;
        // cloexec, or a job would inherit the lock and hold it past the node
        let fd = sys::fs::open(
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        // without locks the owner pid still tells a sweep who is alive
        let held = sys::lock_dir(fd.as_fd()).ok();
        let pid = std::process::id();
        let me = Owner {
            pid,
            started: now_unix(),
            pstart: sys::proc::start_time(pid),
        };
        write_private(&path, OWNER_FILE, owner_body(me).as_bytes())?;
        Ok(Self {
            root: root.to_path_buf(),
            id,
            path,
            held: Mutex::new(Some((fd, held))),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    // the lock goes first: the wipe takes it itself and would refuse a tree that is still held;
    // a child forked mid-spawn shares the open description, so closing alone may leave it locked
    pub(crate) fn wipe(&self) -> io::Result<Summary> {
        if let Some((fd, _held)) = lock(&self.held).take() {
            let _ = sys::fs::flock(&fd, FlockOperation::Unlock);
        }
        wipe::wipe_host_dir(&self.root, &self.id, &self.path)
    }
}

// whether the tree's owner is gone: its pid is dead, or alive but started at another time than the
// owner recorded. a live owner keeps its tree whether or not the filesystem honours locks; only an
// owner file from before start times were recorded falls back to the lock
fn owner_gone(dir: &Path, o: Owner) -> bool {
    if !pid_alive(o.pid) {
        return true;
    }
    match (o.pstart, sys::proc::start_time(o.pid)) {
        (Some(was), Some(now)) => was != now,
        _ => o.pid != std::process::id() && !locked(dir),
    }
}

// removes node directories under root whose owner is gone; a live node's lock makes the wipe refuse
pub(crate) fn sweep(root: &Path) -> usize {
    let Ok(rd) = fs::read_dir(root) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_node_id(&name) {
            continue;
        }
        let path = root.join(&name);
        let stale = match read_owner(&path) {
            Some(o) => owner_gone(&path, o),
            None => e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= SETUP_GRACE),
        };
        if stale && wipe::wipe_host_dir(root, &name, &path).is_ok() {
            n += 1;
        }
    }
    n
}

// whether another open handle holds the directory's lock
fn locked(dir: &Path) -> bool {
    let Ok(fd) = sys::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    match sys::lock_dir(fd.as_fd()) {
        Ok(_) => false,
        Err(e) => {
            e.kind() == io::ErrorKind::WouldBlock
                || sys::fs::Errno::from_io_error(&e) == Some(sys::fs::Errno::AGAIN)
        }
    }
}

// the node's temp tree; explicit `--to` and downloads destinations never come through here
pub struct Tmp {
    root: PathBuf,
    node: NodeDir,
}

impl Tmp {
    // sweeps trees of dead nodes first, then creates this node's own
    pub fn open(state: &Path) -> io::Result<Self> {
        let root = private_dirs(state, &[TMP_DIR])?;
        sweep(&root);
        let node = NodeDir::create(&root)?;
        Ok(Self { root, node })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn node_dir(&self) -> &Path {
        self.node.path()
    }

    pub fn node_id(&self) -> &str {
        self.node.id()
    }

    // a fresh private directory inside the node's tree
    pub fn fresh_dir(&self) -> io::Result<PathBuf> {
        loop {
            let p = self.node.path().join(random_hex(NODE_ID_BYTES)?);
            match private::create_new_dir(&p) {
                Ok(()) => {
                    private::check_dir(&p)?;
                    return Ok(p);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    // `<node>/<rand>/<name>`; nothing is created at the final name
    pub fn path(&self, hint: Option<&str>) -> io::Result<PathBuf> {
        let name = file_name(hint.unwrap_or("file"))?;
        Ok(self.fresh_dir()?.join(name.as_str()))
    }

    pub fn shutdown(&self) -> io::Result<Summary> {
        self.node.wipe()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sys::private::create_new_dir;

    pub(crate) fn state(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "proj-peer-{tag}-{}-{}",
            std::process::id(),
            random_hex(6).unwrap()
        ));
        create_new_dir(&d).unwrap();
        sys::paths::canonicalize(&d).unwrap()
    }

    fn dead_pid() -> u32 {
        let mut c = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" });
        if cfg!(windows) {
            c.args(["/C", "exit"]);
        }
        let mut child = c.spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn paths_are_private_owned_and_inside_the_node_tree() {
        let st = state("tmp-modes");
        let t = Tmp::open(&st).unwrap();
        assert!(t.node_dir().starts_with(st.join(TMP_DIR)));
        let o = read_owner(t.node_dir()).unwrap();
        assert_eq!(o.pid, std::process::id());
        assert!(o.started > 0);
        let p = t.path(Some("report.txt")).unwrap();
        assert_eq!(p.file_name().unwrap(), "report.txt");
        assert!(!p.exists());
        let dir = p.parent().unwrap();
        assert_eq!(dir.parent().unwrap(), t.node_dir());
        for d in [st.join(TMP_DIR).as_path(), t.node_dir(), dir] {
            assert!(private::is_private(d), "{} is not private", d.display());
            assert!(private::is_mine(d));
        }
        #[cfg(unix)]
        {
            assert_eq!(sys::mode_of(dir), 0o700);
            assert_eq!(sys::mode_of(t.node_dir().join(OWNER_FILE)), 0o600);
        }
        assert!(t.path(Some("../x")).is_err());
        assert!(t.path(Some("a/b")).is_err());
        assert!(t.path(Some("CON")).is_err());
        assert_eq!(t.path(None).unwrap().file_name().unwrap(), "file");
        t.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_wipes_the_tree_without_following_a_planted_link() {
        let st = state("tmp-wipe");
        let outside = st.join("outside");
        create_new_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let t = Tmp::open(&st).unwrap();
        let p = t.path(Some("data.bin")).unwrap();
        fs::write(&p, b"pulled").unwrap();
        std::os::unix::fs::symlink(&outside, p.parent().unwrap().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("keep.txt"), t.node_dir().join("file-link"))
            .unwrap();
        let sum = t.shutdown().unwrap();
        assert!(sum.is_clean(), "{:?}", sum.problem());
        assert!(!t.node_dir().exists());
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
        assert!(st.join(TMP_DIR).exists());
        fs::remove_dir_all(&st).unwrap();
    }

    #[test]
    fn a_dead_owners_tree_is_swept_and_a_live_one_is_kept() {
        let st = state("tmp-sweep");
        let live = Tmp::open(&st).unwrap();
        let root = st.join(TMP_DIR);
        let dead_id = "00112233aabbccdd";
        let dead = root.join(dead_id);
        create_new_dir(&dead).unwrap();
        let o = Owner {
            pid: dead_pid(),
            started: 1,
            pstart: None,
        };
        write_private(&dead, OWNER_FILE, owner_body(o).as_bytes()).unwrap();
        let sub = dead.join("1234");
        create_new_dir(&sub).unwrap();
        fs::write(sub.join("left.bin"), b"left behind").unwrap();
        let young = root.join("ffeeddccbbaa9988");
        create_new_dir(&young).unwrap();
        let other = Tmp::open(&st).unwrap();
        assert!(!dead.exists(), "the dead owner's tree survived");
        assert!(young.exists(), "a tree still being set up was removed");
        assert!(live.node_dir().exists(), "a live node's tree was removed");
        assert_ne!(live.node_id(), other.node_id());
        live.shutdown().unwrap();
        other.shutdown().unwrap();
        fs::remove_dir_all(&st).unwrap();
    }

    // a filesystem without working locks (an nfs home): a live owner's tree is still never swept
    #[cfg(unix)]
    #[test]
    fn a_live_owner_keeps_its_tree_without_a_lock_and_a_reused_pid_does_not() {
        let st = state("tmp-nolock");
        let root = private_dirs(&st, &[TMP_DIR]).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let pstart = sys::proc::start_time(pid);
        assert!(pstart.is_some(), "this platform reports no start times");
        let live = root.join("0123456789abcdef");
        create_new_dir(&live).unwrap();
        write_private(
            &live,
            OWNER_FILE,
            owner_body(Owner {
                pid,
                started: 1,
                pstart,
            })
            .as_bytes(),
        )
        .unwrap();
        let reused = root.join("fedcba9876543210");
        create_new_dir(&reused).unwrap();
        let other = Owner {
            pid,
            started: 1,
            pstart: pstart.map(|p| p + 1),
        };
        write_private(&reused, OWNER_FILE, owner_body(other).as_bytes()).unwrap();
        assert_eq!(sweep(&root), 1);
        assert!(live.exists(), "a live owner's unlocked tree was swept");
        assert!(!reused.exists(), "a reused pid kept a dead owner's tree");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(sweep(&root), 1);
        assert!(!live.exists(), "a dead owner's tree survived");
        fs::remove_dir_all(&st).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_link_at_the_temp_root_is_refused() {
        let st = state("tmp-link");
        let elsewhere = st.join("elsewhere");
        create_new_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, st.join(TMP_DIR)).unwrap();
        assert!(Tmp::open(&st).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_dir_all(&st).unwrap();
    }
}
