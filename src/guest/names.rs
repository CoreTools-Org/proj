// the kernel of macos 27.0 keeps a name it has once seen whatever it is told, and now and then through a replay as well:
// after each change what it shows is compared with the tree, and put right by one more change
use super::{
    coherence,
    inject::{Act, Shared, id_of, ino_of, open_dir},
    tree::{Effect, GTree, NEW_PREFIX, NodeId, ROOT, Showing, Synth},
};
use crate::proto::Name;
use crate::sys::{
    fd::OwnedFd,
    fs::{AtFlags, Errno},
};
use crossbeam_channel::{SendTimeoutError, Sender};
use rustc_hash::FxHashMap;
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard, RwLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const SOON: Duration = Duration::from_millis(25);
const AFTER: Duration = Duration::from_millis(100);
const TRIES: u32 = 6;
const LAG: Duration = Duration::from_millis(5);

type At = (NodeId, Name);

// the answers just given to lookups. the kernel can take one in after the change that came next, and would keep it: so
// the answer to a change lets those before it land
pub struct Looked(Mutex<VecDeque<(Instant, At)>>);

pub static LOOKED: Looked = Looked(Mutex::new(VecDeque::new()));

impl Looked {
    fn lock(&self) -> MutexGuard<'_, VecDeque<(Instant, At)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn note(&self, parent: NodeId, name: &str) {
        if coherence::deaf()
            && let Ok(name) = Name::new(name)
        {
            self.put(Instant::now(), (parent, name));
        }
    }

    fn put(&self, now: Instant, at: At) {
        let mut q = self.lock();
        while q.front().is_some_and(|(t, _)| *t + LAG < now) {
            q.pop_front();
        }
        q.push_back((now, at));
    }

    fn landed(&self, parent: NodeId, name: &str) -> Option<Instant> {
        let q = self.lock();
        let of = |(_, (p, n)): &&(Instant, At)| *p == parent && n.as_str() == name;
        q.iter().rev().find(of).map(|(t, _)| *t + LAG)
    }

    pub fn settle(&self, parent: NodeId, name: &str) {
        if let Some(by) = self.landed(parent, name) {
            thread::sleep(by.saturating_duration_since(Instant::now()));
        }
    }
}

#[derive(Default)]
struct State {
    // when, and whether it is looked at once more after that
    due: FxHashMap<At, (Instant, bool)>,
    // names put right that have not been seen right since: what they are to show, and how often
    tried: FxHashMap<At, (Option<NodeId>, u32)>,
    over: bool,
}

#[derive(Default)]
pub struct Queue {
    state: Mutex<State>,
    more: Condvar,
}

impl Queue {
    // the kernel was told of a change there, or to forget the name
    pub fn changed(&self, parent: NodeId, name: Name) {
        if !name.as_str().starts_with(NEW_PREFIX) {
            self.put((parent, name), SOON, true);
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(&self, at: At, wait: Duration, twice: bool) {
        let mut s = self.lock();
        let idle = s.due.is_empty();
        let when = Instant::now() + wait;
        // a name that changes all the time has its turn as well
        let due = s.due.entry(at).or_insert((when, twice));
        *due = (due.0.min(when), due.1 || twice);
        if idle {
            self.more.notify_one();
        }
    }

    // blocks until some are due; None once it is over
    fn take(&self) -> Option<Vec<(At, bool)>> {
        let mut s = self.lock();
        loop {
            if s.over {
                return None;
            }
            let now = Instant::now();
            let ready = s.due.extract_if(|_, (when, _)| *when <= now);
            let ready: Vec<_> = ready.map(|(at, (_, twice))| (at, twice)).collect();
            if !ready.is_empty() {
                return Some(ready);
            }
            s = if s.due.is_empty() {
                self.more.wait(s).unwrap_or_else(|e| e.into_inner())
            } else {
                let woken = self.more.wait_timeout(s, SOON / 2);
                woken.unwrap_or_else(|e| e.into_inner()).0
            };
        }
    }

    // whether a name that shows something else is still worth another change
    fn try_again(&self, at: &At, want: Option<NodeId>) -> bool {
        let mut s = self.lock();
        let t = s.tried.entry(at.clone()).or_insert((want, 0));
        if t.0 != want {
            *t = (want, 0);
        }
        t.1 += 1;
        t.1 <= TRIES
    }

    // what a name is to show got a new number to put it right, and is the same version still
    fn renumbered(&self, at: &At, new: NodeId) {
        if let Some(t) = self.lock().tried.get_mut(at) {
            t.0 = Some(new);
        }
    }

    fn right(&self, at: &At) {
        self.lock().tried.remove(at);
    }

    fn over(&self) -> bool {
        self.lock().over
    }
}

// what the kernel says is at a name
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shown {
    ino: u64,
    dir: bool,
    size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fix {
    Move,
    // what it shows cannot be moved over, or nothing is to take its place
    Drop { dir: bool },
    Resize,
}

fn judge(want: Option<Showing>, shown: Option<Shown>) -> Option<Fix> {
    match (want, shown) {
        (None, None) => None,
        (None, Some(s)) => Some(Fix::Drop { dir: s.dir }),
        (Some(_), None) => Some(Fix::Move),
        (Some(w), Some(s)) if ino_of(w.id) == s.ino => {
            let sized = w.size.is_none_or(|n| n == s.size);
            (!sized).then_some(Fix::Resize)
        }
        (Some(w), Some(s)) if w.dir || s.dir => Some(Fix::Drop { dir: s.dir }),
        (Some(_), Some(_)) => Some(Fix::Move),
    }
}

struct Checker {
    q: Arc<Queue>,
    root: OwnedFd,
    tree: Arc<RwLock<GTree>>,
    sh: Arc<Shared>,
    back: Sender<Vec<Effect>>,
}

impl Checker {
    fn run(self) {
        while let Some(ready) = self.q.take() {
            for (at, twice) in ready {
                if self.q.over() {
                    return;
                }
                self.check(at, twice);
            }
        }
    }

    fn wanted(&self, at: &At, dir: &mut String) -> Option<Option<Showing>> {
        let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
        t.visible_path_of(at.0, dir)
            .then(|| t.showing(at.0, &at.1))?
    }

    // a change still on its way to the kernel is checked after it
    fn check(&self, at: At, twice: bool) {
        let mut path = String::new();
        let Some(want) = self.wanted(&at, &mut path) else {
            return;
        };
        let id = want.map(|w| w.id);
        let seen = self.dir(at.0, &path).and_then(|d| {
            let shown = shown(&d, at.1.as_str())?;
            Ok((d, shown))
        });
        let Ok((dir, shown)) = seen else {
            // it has something else where the directory is, so that comes first
            let t = self.tree.read().unwrap_or_else(|e| e.into_inner());
            if let Some(up) = t.visible_at(at.0).filter(|_| at.0 != ROOT) {
                self.q.put(up, Duration::ZERO, false);
            }
            drop(t);
            if self.q.try_again(&at, id) {
                self.q.put(at, AFTER, false);
            }
            return;
        };
        let Some(fix) = judge(want, shown) else {
            self.q.right(&at);
            if twice {
                self.q.put(at, AFTER, false);
            }
            return;
        };
        // the kernel was asked with the tree let go
        if self.wanted(&at, &mut String::new()) != Some(want) {
            return self.q.put(at, AFTER, false);
        }
        if !self.q.try_again(&at, id) {
            return;
        }
        if let Fix::Drop { dir: is_dir } = fix {
            self.drop_name(&dir, &at, is_dir);
        }
        let mut fx = Vec::new();
        if let Some(w) = want {
            let mut t = super::fs::tree_write(&self.tree);
            if t.showing(at.0, &at.1) == Some(want) {
                match fix {
                    Fix::Resize => {
                        if let Some(new) = t.show_anew(w.id, &mut fx) {
                            self.q.renumbered(&at, new);
                        }
                    }
                    _ => t.show_again(w.id, shown.and_then(|s| id_of(s.ino)), &mut fx),
                }
            }
        }
        self.q.put(at, AFTER, false);
        while !fx.is_empty() && !self.q.over() {
            fx = match self.back.send_timeout(fx, AFTER) {
                Err(SendTimeoutError::Timeout(fx)) => fx,
                _ => return,
            };
        }
    }

    // only ever the directory meant: a delete in another would be a user's
    fn dir(&self, id: NodeId, path: &str) -> io::Result<OwnedFd> {
        if id == ROOT {
            return self.root.try_clone();
        }
        open_dir(&self.root, id, path)
    }

    // the kernel lets a name go when it is told to delete it, which goes no further than the handler
    fn drop_name(&self, dir: &OwnedFd, at: &At, is_dir: bool) {
        let flags = if is_dir {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        let name = at.1.as_str();
        let _w = self.sh.window.arm(&[Act::Drop(at.0, name.as_bytes())]);
        let _ = crate::sys::fs::unlinkat(dir, name, flags);
    }
}

fn shown(dir: &OwnedFd, name: &str) -> io::Result<Option<Shown>> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(Shown {
            ino: st.st_ino,
            dir: st.st_mode & libc::S_IFMT == libc::S_IFDIR,
            size: u64::try_from(st.st_size).unwrap_or(0),
        })),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// checks names until it is dropped, which waits for the last look at the mount
pub struct Names {
    q: Arc<Queue>,
    join: Option<JoinHandle<()>>,
}

impl Names {
    pub fn start(
        root: OwnedFd,
        tree: Arc<RwLock<GTree>>,
        sh: Arc<Shared>,
        back: Sender<Vec<Effect>>,
    ) -> io::Result<Names> {
        let q = sh.names.get_or_init(Arc::default).clone();
        // what changed while the kernel had yet to be found out was told to it in vain
        let known = tree.read().unwrap_or_else(|e| e.into_inner()).known_names();
        for at in known {
            q.put(at, Duration::ZERO, false);
        }
        let c = Checker {
            q: q.clone(),
            root,
            tree,
            sh,
            back,
        };
        let join = thread::Builder::new()
            .name("proj-names".into())
            .spawn(move || c.run())?;
        Ok(Names {
            q,
            join: Some(join),
        })
    }

    // the kernel was just shown this change
    pub fn shown(&self, s: &Synth, tree: &GTree) {
        for (parent, name) in tree.names_in(s) {
            self.q.changed(parent, name);
        }
    }
}

impl Drop for Names {
    fn drop(&mut self) {
        self.q.lock().over = true;
        self.q.more.notify_one();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_put_right_by_what_can_be_done_to_what_it_shows() {
        let file = |id, size| Showing {
            id,
            dir: false,
            size: Some(size),
        };
        let dir = |id| Showing {
            id,
            dir: true,
            size: None,
        };
        let at = |ino, dir, size| Some(Shown { ino, dir, size });
        assert_eq!(judge(None, None), None);
        assert_eq!(judge(Some(file(7, 3)), at(7, false, 3)), None);
        assert_eq!(judge(Some(file(7, 3)), at(7, false, 2)), Some(Fix::Resize));
        assert_eq!(judge(Some(file(7, 3)), at(6, false, 3)), Some(Fix::Move));
        assert_eq!(judge(Some(file(7, 3)), None), Some(Fix::Move));
        assert_eq!(judge(Some(dir(7)), at(7, true, 96)), None);
        assert_eq!(judge(Some(dir(7)), None), Some(Fix::Move));
        let gone = |dir| Some(Fix::Drop { dir });
        assert_eq!(judge(Some(dir(7)), at(6, true, 96)), gone(true));
        assert_eq!(judge(Some(dir(7)), at(6, false, 1)), gone(false));
        assert_eq!(judge(Some(file(7, 3)), at(6, true, 96)), gone(true));
        assert_eq!(judge(None, at(6, false, 1)), gone(false));
        assert_eq!(judge(Some(dir(2)), at(1 << 63 | 2, true, 0)), None);
        // written here, so its size is this side's own
        let ours = Showing {
            size: None,
            ..file(7, 0)
        };
        assert_eq!(judge(Some(ours), at(7, false, 2)), None);
    }

    #[test]
    fn a_name_that_changes_all_the_time_is_looked_at_all_the_same() {
        let q = Queue::default();
        let name = || Name::new("f").unwrap();
        let end = Instant::now() + SOON * 4;
        let mut looked = Vec::new();
        while Instant::now() < end {
            q.changed(1, name());
            thread::sleep(SOON / 10);
            let now = Instant::now();
            let due = q.lock().due.get(&(1, name())).copied();
            if due.is_some_and(|(when, _)| when <= now) {
                looked.extend(q.take());
            }
        }
        assert!(!looked.is_empty());
        assert!(looked.iter().flatten().all(|(_, twice)| *twice));
    }

    #[test]
    fn a_name_that_cannot_be_put_right_is_left_until_it_changes_again() {
        let q = Queue::default();
        let at = (1, Name::new("f").unwrap());
        assert!((0..TRIES).all(|_| q.try_again(&at, Some(7))));
        assert!(!q.try_again(&at, Some(7)));
        assert!(q.try_again(&at, Some(8)), "another version of it");
        q.right(&at);
        assert!((0..TRIES).all(|_| q.try_again(&at, Some(8))));
        assert!(!q.try_again(&at, Some(8)));
        // each try at a wrong size renumbers the file, and one that shows the old number is moved
        q.right(&at);
        for id in 8..8 + u64::from(TRIES) {
            assert!(q.try_again(&at, Some(id)));
            q.renumbered(&at, id + 1);
        }
        let last = 8 + u64::from(TRIES);
        assert!(!q.try_again(&at, Some(last)), "no other version of it");
        assert!(q.try_again(&at, Some(last + 1)), "another version of it");
        assert!((1..TRIES).all(|_| q.try_again(&at, Some(last + 1))));
        assert!(!q.try_again(&at, Some(last + 1)));
        assert!(q.try_again(&at, None), "it is to be gone now");
    }

    #[test]
    fn names_are_looked_at_when_the_first_of_their_changes_is_due() {
        let q = Queue::default();
        let at = |n: &str| (1, Name::new(n).unwrap());
        let (now, ms) = (Instant::now(), Duration::from_millis);
        q.put(at("a"), ms(0), true);
        q.put(at("b"), ms(60), true);
        q.put(at("b"), ms(30), false);
        q.put(at("b"), ms(90), false);
        assert_eq!(q.take().unwrap(), [(at("a"), true)]);
        assert_eq!(q.take().unwrap(), [(at("b"), true)]);
        assert!(now.elapsed() >= ms(30) && q.lock().due.is_empty());
        thread::scope(|s| {
            let h = s.spawn(|| q.take());
            q.lock().over = true;
            q.more.notify_one();
            assert_eq!(h.join().unwrap(), None);
        });
    }

    #[test]
    fn a_change_waits_for_the_answers_given_just_before_it() {
        let l = Looked(Mutex::new(VecDeque::new()));
        let at = |n: &str| (1, Name::new(n).unwrap());
        let now = Instant::now();
        l.put(now, at("f"));
        l.put(now + LAG / 2, at("g"));
        assert_eq!(l.landed(1, "f"), Some(now + LAG));
        assert_eq!((l.landed(1, "h"), l.landed(2, "f")), (None, None));
        l.put(now + LAG + LAG / 4, at("h"));
        assert_eq!(l.landed(1, "f"), None, "long landed");
        assert!(l.landed(1, "g").is_some());
        l.settle(1, "g");
        assert!(now.elapsed() >= LAG);
    }

    #[test]
    fn a_directory_is_only_taken_for_the_one_it_is() {
        let base = std::env::temp_dir().join(format!("proj-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("d")).unwrap();
        std::os::unix::fs::symlink("d", base.join("l")).unwrap();
        let root = OwnedFd::from(std::fs::File::open(&base).unwrap());
        let ino = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(base.join("d")).unwrap());
        assert!(open_dir(&root, ino, "d").is_ok());
        let other = open_dir(&root, ino + 1, "d").unwrap_err();
        assert_eq!(other.raw_os_error(), Some(libc::ESTALE));
        assert!(open_dir(&root, ino, "l").is_err() && open_dir(&root, ino, "x").is_err());
        assert_eq!(shown(&root, "none").unwrap(), None);
        assert_eq!(
            shown(&root, "d").unwrap().map(|s| (s.ino, s.dir)),
            Some((ino, true))
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}
