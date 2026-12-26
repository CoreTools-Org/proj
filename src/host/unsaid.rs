use super::Core;
use crate::ignore::rules::Class;
use crate::index::tree::Entry;
use crate::proto::{Kind, RelPath};
use crate::sys::fd::AsFd;
use crate::sys::fs::{Mode, OFlags};
use crate::sys::{self, WatchEvent, wflag};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use rustc_hash::FxHashMap;
use std::{
    io,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

const SOON: Duration = Duration::from_secs(1);
const LATE: Duration = Duration::from_secs(10);
// a directory changed this recently can change again under the same mtime
const SETTLE: Duration = Duration::from_secs(2);
// the time between two sweeps, as a multiple of what the last one took
const REST: u32 = 20;
const REST_MAX: Duration = Duration::from_secs(60);

// macos raises no event when a file that was ever hard-linked is deleted, and git links every object and pack it writes.
// on a busy machine it raises the others minutes late. the mtime of the directory moves at once in either case, so one
// whose mtime did is compared with the index
pub(crate) struct Unsaid {
    stop: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl Unsaid {
    pub(crate) fn start(core: Arc<Core>) -> io::Result<Self> {
        let (stop, stopped) = bounded(0);
        let handle = super::spawn("proj-unsaid", move || run(&core, &stopped))?;
        Ok(Self {
            stop: Some(stop),
            handle: Some(handle),
        })
    }
}

impl Drop for Unsaid {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run(core: &Core, stopped: &Receiver<()>) {
    sys::lower_thread_priority();
    let mut sweep = Sweep::default();
    let (mut wait, mut seq) = (SOON, core.tree().seq());
    while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(wait) {
        let from = Instant::now();
        let found = sweep.run(core);
        let now = core.tree().seq();
        wait = if found.is_empty() && now == seq {
            (wait * 2).min(LATE)
        } else {
            SOON
        };
        wait = wait.max((from.elapsed() * REST).min(REST_MAX));
        seq = now;
        // as a rename, or a name that changed only in case would still be found where the disk folds it
        let event = |path| WatchEvent {
            path,
            flags: wflag::RENAMED,
            cookie: 0,
        };
        let events: Vec<_> = found.into_iter().map(event).collect();
        if !events.is_empty() && core.events.send(events).is_err() {
            return;
        }
    }
}

#[derive(Default)]
struct Sweep {
    // the mtime each directory had when it was last compared
    seen: FxHashMap<RelPath, SystemTime>,
}

impl Sweep {
    // told together, so a renamed file is never gone under one name before it is there under the other
    fn run(&mut self, core: &Core) -> Vec<RelPath> {
        let mut dirs = vec![RelPath::root()];
        let dir = |_: &_, e: &Entry| e.meta.kind == Kind::Dir;
        core.tree().walk_matching_paths(dir, |p, _| dirs.push(p));
        let mut seen = FxHashMap::default();
        let mut found = Vec::new();
        for d in dirs {
            let at = std::fs::symlink_metadata(core.root_path.join(d.as_str()));
            let Ok(at) = at.and_then(|m| m.modified()) else {
                continue;
            };
            if self.seen.get(&d) != Some(&at) {
                let fresh = at.elapsed().is_ok_and(|age| age < SETTLE);
                if compare(core, &d, &mut found).is_err() || fresh {
                    continue;
                }
            }
            seen.insert(d, at);
        }
        self.seen = seen;
        found
    }
}

// adds what is on disk in `dir` and not in the index as it is, or the other way round
fn compare(core: &Core, dir: &RelPath, out: &mut Vec<RelPath>) -> io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let fd = if dir.is_root() {
        crate::sys::fs::open(&core.root_path, flags, Mode::empty())?
    } else {
        sys::open_beneath(core.root.as_fd(), dir, flags)?
    };
    let mut ents = Vec::new();
    sys::read_dir_plus_current(fd.as_fd(), &mut ents)?;
    let mut disk: FxHashMap<_, _> = ents.iter().map(|e| (&e.name, e)).collect();
    let rules = core.rules_r();
    let from = out.len();
    core.tree().for_children(dir, &mut |name, e| {
        let same = match disk.remove(name) {
            Some(d) if d.kind == Some(Kind::Dir) => e.meta.kind == Kind::Dir,
            Some(d) => sys::same_version(&d.stat, &e.stat),
            None => false,
        };
        if !same && !e.is_unmaterialised() {
            out.extend(dir.join(name));
        }
    });
    for (name, d) in disk {
        if let (Some(kind), Ok(p)) = (d.kind, dir.join(name))
            && matches!(
                rules.classify(&p, kind == Kind::Dir),
                Class::Synced | Class::GitRo
            )
        {
            out.push(p);
        }
    }
    out[from..].sort_unstable();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::engine::tests::tmp;
    use crate::ignore::rules::Rules;
    use crate::index::scan;
    use crate::proto::Name;
    use std::fs;

    #[test]
    fn a_changed_directory_is_compared_with_the_index() {
        let t = tmp();
        let root = fs::canonicalize(t.0.join("root")).unwrap();
        fs::create_dir_all(root.join("d/kept")).unwrap();
        for f in ["top", "d/gone", "d/old", "d/same", "d/saved", "d/kept/c"] {
            fs::write(root.join(f), f).unwrap();
        }
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(60);
        if cfg!(unix) {
            for d in ["d/kept", "d", ""] {
                let d = fs::File::open(root.join(d)).unwrap();
                d.set_modified(long_ago).unwrap();
            }
        }
        let rules = Arc::new(std::sync::RwLock::new(Rules::new(&[])));
        let tree = scan::scan(&root, &mut rules.write().unwrap()).unwrap();
        let (tx, _rx) = bounded(1);
        let core = Core::new(root.clone(), Name::new("t").unwrap(), tree, rules, tx).unwrap();
        let mut sweep = Sweep::default();
        assert!(sweep.run(&core).is_empty());
        assert!(sweep.run(&core).is_empty());

        fs::remove_file(root.join("d/gone")).unwrap();
        fs::rename(root.join("d/old"), root.join("d/new")).unwrap();
        fs::write(root.join("d/saved.tmp"), "saved again").unwrap();
        fs::rename(root.join("d/saved.tmp"), root.join("d/saved")).unwrap();
        fs::write(root.join("d/x.log"), "ignored").unwrap();
        let want = ["d/gone", "d/new", "d/old", "d/saved"].map(|p| RelPath::new(p).unwrap());
        // the directory has just changed, so it is looked at again until it has settled
        for _ in 0..2 {
            assert_eq!(sweep.run(&core), want);
        }
    }
}
