// macos notes the date and length a file has when it is closed. others at the next open have it drop the file's pages
// while it holds the file's lock, and that never ends with a second program already reading it (27.0 to 27.3). so what
// the kernel has at a close is asked of it, and is what it is told from then on. where the file has to have others, it
// is held open meanwhile, and the kernel notes those when it is let go
use super::{
    inject::{HeldOpen, ino_of},
    tree::NodeId,
};
use crate::proto::RelPath;
use crate::sys::{fd::OwnedFd, fs::AtFlags};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    io,
    sync::Arc,
    sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

const THREADS: usize = 2;
const WAITING: usize = 1024;
// a question to the kernel takes microseconds: after this long it is not going to be answered
pub const STUCK: Duration = Duration::from_secs(2);
const HOLD_WAIT: Duration = Duration::from_millis(100);
const LATE_MAX: u32 = 3;

// what goes on once the volume can be asked, given its root, or nothing when it cannot be
pub type Job = Box<dyn FnOnce(Option<&OwnedFd>) + Send>;

// the threads end when it is dropped. they are apart from those that serve the volume, which the answer may need, and
// a file that takes long to open is never in the way of a close
pub struct Dates {
    closes: Lane,
    holds: Lane,
    // how often in a row a file was not open in time
    late: AtomicU32,
}

struct Lane {
    jobs: Sender<Job>,
    began: Instant,
    // when the last job was done, or the first waited for, in milliseconds since then
    moved: Arc<AtomicU64>,
}

impl Dates {
    pub fn start(root: OwnedFd) -> io::Result<Self> {
        let root = Arc::new(root);
        Ok(Self {
            closes: Lane::start(&root)?,
            holds: Lane::start(&root)?,
            late: AtomicU32::new(0),
        })
    }

    pub fn ask(&self, job: Job) {
        self.closes.ask(job);
    }

    pub fn hold(&self, job: Job) {
        self.holds.ask(job);
    }

    // what a program waits for its file to be held open before its date is set. one that watches every open can need
    // an answer first that the kernel gives only afterwards, and is not waited for each time
    pub fn wait(&self, held: &Receiver<Option<HeldOpen>>) -> Option<Option<HeldOpen>> {
        let limit = if self.late.load(Relaxed) < LATE_MAX {
            HOLD_WAIT
        } else {
            Duration::ZERO
        };
        let got = held.recv_timeout(limit).ok();
        match got {
            Some(_) => self.late.store(0, Relaxed),
            None => _ = self.late.fetch_add(1, Relaxed),
        }
        got
    }
}

impl Lane {
    fn start(root: &Arc<OwnedFd>) -> io::Result<Self> {
        let (jobs, rx) = bounded::<Job>(WAITING);
        let (moved, began) = (Arc::new(AtomicU64::new(0)), Instant::now());
        for _ in 0..THREADS {
            let (root, rx, moved) = (root.clone(), rx.clone(), moved.clone());
            thread::Builder::new()
                .name("proj-dates".into())
                .spawn(move || work(&root, &rx, || moved.store(ms(began), Relaxed)))?;
        }
        Ok(Self { jobs, began, moved })
    }

    fn ask(&self, job: Job) {
        let now = ms(self.began);
        if self.jobs.is_empty() {
            self.moved.store(now, Relaxed);
        }
        let still = Duration::from_millis(now.saturating_sub(self.moved.load(Relaxed)));
        if still > STUCK {
            return job(None);
        }
        if let Err(e) = self.jobs.try_send(job) {
            e.into_inner()(None);
        }
    }
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn work(root: &OwnedFd, jobs: &Receiver<Job>, done: impl Fn()) {
    for job in jobs {
        job(Some(root));
        done();
    }
}

// the date and length the kernel has; None when the path is another file's by now
pub fn of(root: &OwnedFd, id: NodeId, path: &RelPath) -> Option<(i64, u64)> {
    let st = rustix::fs::statat(root, path.as_str(), AtFlags::SYMLINK_NOFOLLOW).ok()?;
    let date = st.st_mtime * 1_000_000_000 + st.st_mtime_nsec;
    (st.st_ino == ino_of(id)).then_some((date, st.st_size as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::{Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    use std::sync::mpsc;

    #[test]
    fn the_date_of_a_file_is_told_only_for_that_file() {
        let dir = std::env::temp_dir().join(format!("proj-dates-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/f"), "x").unwrap();
        let m = std::fs::metadata(dir.join("d/f")).unwrap();
        let root = crate::sys::fs::open(&dir, OFlags::RDONLY, Mode::empty()).unwrap();
        let at = |p: &str| RelPath::new(p).unwrap();
        let date = m.mtime() * 1_000_000_000 + m.mtime_nsec();
        assert_eq!(of(&root, m.ino(), &at("d/f")), Some((date, m.size())));
        assert_eq!(of(&root, m.ino() + 1, &at("d/f")), None);
        assert_eq!(of(&root, m.ino(), &at("d/g")), None);

        // every close goes on, also once the volume answers nobody
        let dates = Dates::start(root).unwrap();
        let (tx, rx) = mpsc::channel();
        let ask = |wait: Option<mpsc::Receiver<()>>| {
            let tx = tx.clone();
            dates.ask(Box::new(move |root| {
                let _ = wait.map(|w| w.recv());
                let _ = tx.send(root.is_some());
            }));
        };
        ask(None);
        assert!(rx.recv().unwrap());
        let gates: Vec<_> = (0..THREADS)
            .map(|_| {
                let (open, gate) = mpsc::channel();
                ask(Some(gate));
                open
            })
            .collect();
        ask(None);
        thread::sleep(STUCK + Duration::from_millis(100));
        ask(None);
        assert!(!rx.recv().unwrap(), "told that nobody can say");
        drop(gates);
        assert!((0..=THREADS).all(|_| rx.recv().unwrap()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
