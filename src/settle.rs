// what a joined session still has to deliver to its host, as `proj sync` asks for it
use std::{
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

// how long a first ask waits for its own pass, so that one check says something true
const FIRST_WAIT: Duration = Duration::from_secs(1);
const ASK_EVERY: Duration = Duration::from_millis(100);
// a pass token is the losses its caller had already been told of above the pass number
const AGAIN: u64 = 1 << 63;
const PASS: u64 = u32::MAX as u64;
const MARK: u64 = i32::MAX as u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    Done,
    Waiting,
    Refused,
}

pub trait Outbox: Send + Sync + 'static {
    // the open files whose content the host does not have yet; never waits for the host
    fn open(&self) -> Vec<u64>;
    // returns once the host has answered for this file, or could not
    fn deliver(&self, file: u64) -> Sent;
    // how many closes and deletes are on their way and not yet answered
    fn queued(&self) -> u64;
    // edits that failed after their program was told they were done, ever; raised before `queued` drops them
    fn lost(&self) -> u64;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Left {
    pub pass: u64,
    pub done: bool,
    pub waiting: u64,
    pub refused: u64,
}

impl Left {
    pub fn record(&self) -> String {
        format!(
            "sync pass={} done={} waiting={} refused={}\n",
            self.pass, self.done, self.waiting, self.refused
        )
    }

    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.strip_suffix('\n')?.strip_prefix("sync ")?.split(' ');
        let mut next = |key: &str| words.next()?.strip_prefix(key)?.strip_prefix('=');
        Some(Self {
            pass: next("pass")?.parse().ok()?,
            done: next("done")?.parse().ok()?,
            waiting: next("waiting")?.parse().ok()?,
            refused: next("refused")?.parse().ok()?,
        })
    }
}

#[derive(Default)]
struct State {
    wanted: u64,
    current: u64,
    finished: u64,
    running: bool,
    unchecked: u64,
    waiting: u64,
    refused: u64,
    // the losses some caller has been told of
    told: u64,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

pub struct Settler {
    outbox: Arc<dyn Outbox>,
    shared: Shared,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// one pass at a time, each over what was held when it began
fn passes(outbox: &dyn Outbox, shared: &Shared) {
    let (state, changed) = &**shared;
    loop {
        {
            let mut s = lock(state);
            if s.wanted <= s.current {
                s.running = false;
                return;
            }
            s.current = s.wanted;
            (s.waiting, s.refused, s.unchecked) = (0, 0, 1);
        }
        let files = outbox.open();
        lock(state).unchecked = files.len() as u64;
        for f in files {
            let sent = outbox.deliver(f);
            let mut s = lock(state);
            s.unchecked -= 1;
            match sent {
                Sent::Done => {}
                Sent::Waiting => s.waiting += 1,
                Sent::Refused => s.refused += 1,
            }
        }
        let mut s = lock(state);
        s.unchecked = 0;
        s.finished = s.current;
        changed.notify_all();
    }
}

impl Settler {
    pub fn new(outbox: Arc<dyn Outbox>) -> Self {
        Self {
            outbox,
            shared: Shared::default(),
        }
    }

    // `None` starts a pass over what is held now, `Some` reports on one already started, or with
    // `AGAIN` starts another for the same caller, who is still owed every loss since its first ask
    pub fn ask(&self, token: Option<u64>) -> Left {
        let (state, changed) = &*self.shared;
        let mut s = lock(state);
        let fresh = token.is_none_or(|t| t & AGAIN != 0);
        let since = token.map_or(s.told.min(MARK), |t| (t & !AGAIN) >> 32);
        let pass = match token {
            Some(t) if !fresh => t & PASS,
            _ => {
                s.wanted = s.current + 1;
                s.wanted
            }
        };
        if fresh && !s.running {
            let (outbox, shared) = (self.outbox.clone(), self.shared.clone());
            s.running = thread::Builder::new()
                .name("proj-sync".into())
                .spawn(move || passes(&*outbox, &shared))
                .is_ok();
        }
        if fresh && s.running {
            s = changed
                .wait_timeout_while(s, FIRST_WAIT, |s| s.finished < pass)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let done = s.finished >= pass;
        let begun = s.current >= pass;
        let mut left = Left {
            pass: since << 32 | pass,
            done,
            waiting: s.waiting + s.unchecked,
            refused: s.refused,
        };
        drop(s);
        // behind an earlier pass that is still held up nothing is known yet, and finding out may
        // read large files, which this thread must not wait on
        if !begun {
            left.waiting = 1;
        }
        // the queue first: a loss is raised before its edit leaves it
        left.waiting += self.outbox.queued();
        let lost = self.outbox.lost();
        if lost > since {
            left.refused += lost - since;
            let mut s = lock(state);
            s.told = s.told.max(lost);
        }
        if !done {
            left.waiting = left.waiting.max(1);
        }
        left
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Settled,
    Waiting(u64),
    Refused(u64),
}

// asks until the session has nothing left, a refusal, or the time is up; a zero timeout asks once
pub fn wait(
    timeout: Duration,
    mut ask: impl FnMut(Option<u64>) -> io::Result<Left>,
) -> io::Result<End> {
    // a timeout past what the clock can hold is no limit
    let until = Instant::now().checked_add(timeout);
    let mut pass = None;
    loop {
        let left = ask(pass)?;
        if left.refused > 0 {
            return Ok(End::Refused(left.refused));
        }
        if left.done && left.waiting == 0 {
            return Ok(End::Settled);
        }
        let now = Instant::now();
        if until.is_some_and(|u| now >= u) {
            return Ok(End::Waiting(left.waiting.max(1)));
        }
        // a finished pass with something left is taken again, a running one is followed
        pass = Some(if left.done {
            left.pass | AGAIN
        } else {
            left.pass
        });
        thread::sleep(until.map_or(ASK_EVERY, |u| ASK_EVERY.min(u - now)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    // one open file whose write the host acknowledges only when let through
    #[derive(Default)]
    struct Held {
        through: (Mutex<bool>, Condvar),
        delivered: AtomicBool,
        offline: AtomicBool,
        queued: AtomicU64,
        lost: AtomicU64,
        opened: AtomicU64,
    }

    impl Held {
        fn release(&self) {
            *self.through.0.lock().unwrap() = true;
            self.through.1.notify_all();
        }
    }

    impl Outbox for Held {
        fn open(&self) -> Vec<u64> {
            self.opened.fetch_add(1, Ordering::AcqRel);
            if self.delivered.load(Ordering::Acquire) {
                Vec::new()
            } else {
                vec![7]
            }
        }
        fn deliver(&self, _: u64) -> Sent {
            if self.offline.load(Ordering::Acquire) {
                return Sent::Waiting;
            }
            let g = self.through.0.lock().unwrap();
            let _g = self.through.1.wait_while(g, |t| !*t).unwrap();
            self.delivered.store(true, Ordering::Release);
            Sent::Done
        }
        fn queued(&self) -> u64 {
            self.queued.load(Ordering::Acquire)
        }
        fn lost(&self) -> u64 {
            self.lost.load(Ordering::Acquire)
        }
    }

    fn settler(held: &Arc<Held>) -> Settler {
        Settler::new(held.clone())
    }

    #[test]
    fn sync_returns_only_after_a_held_back_write_is_acknowledged() {
        let held = Arc::new(Held::default());
        let s = settler(&held);
        let h = held.clone();
        let let_through = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1300));
            assert!(!h.delivered.load(Ordering::Acquire));
            h.release();
        });
        let end = wait(Duration::from_secs(20), |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Settled);
        assert!(held.delivered.load(Ordering::Acquire));
        let_through.join().unwrap();
    }

    #[test]
    fn sync_times_out_with_how_many_edits_still_wait() {
        let held = Arc::new(Held::default());
        let s = settler(&held);
        let end = wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Waiting(1));
        // one open file and three deletes; a second ask is behind the first pass and counts them too
        held.queued.store(3, Ordering::Release);
        let end = wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Waiting(4));
        held.release();
    }

    #[test]
    fn a_disconnected_session_with_queued_edits_is_not_settled() {
        let held = Arc::new(Held::default());
        held.offline.store(true, Ordering::Release);
        let s = settler(&held);
        let end = wait(Duration::from_millis(300), |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Waiting(1));
        // nothing open any more, but a delete the host has not answered
        held.delivered.store(true, Ordering::Release);
        held.queued.store(1, Ordering::Release);
        let end = wait(Duration::from_millis(300), |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Waiting(1));
        held.queued.store(0, Ordering::Release);
        let end = wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Settled);
    }

    #[test]
    fn a_loss_is_reported_once_and_to_every_caller_already_asking() {
        let held = Arc::new(Held::default());
        held.delivered.store(true, Ordering::Release);
        held.queued.store(1, Ordering::Release);
        let s = settler(&held);
        let early = s.ask(None);
        assert_eq!((early.waiting, early.refused), (1, 0));

        held.lost.store(1, Ordering::Release);
        held.queued.store(0, Ordering::Release);
        let end = wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Refused(1));
        // the caller that was asking before it was reported retakes its pass and still hears
        assert_eq!(s.ask(Some(early.pass | AGAIN)).refused, 1);

        let end = wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Settled);
        held.lost.store(2, Ordering::Release);
        let end = wait(Duration::ZERO, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Refused(1));
    }

    #[test]
    fn an_endless_timeout_waits_instead_of_panicking() {
        let held = Arc::new(Held::default());
        held.delivered.store(true, Ordering::Release);
        held.queued.store(1, Ordering::Release);
        let s = settler(&held);
        let h = held.clone();
        let answered = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            h.queued.store(0, Ordering::Release);
        });
        let end = wait(Duration::MAX, |p| Ok(s.ask(p))).unwrap();
        assert_eq!(end, End::Settled);
        answered.join().unwrap();
    }

    #[test]
    fn an_ask_behind_a_held_up_pass_reads_no_file() {
        let held = Arc::new(Held::default());
        let s = settler(&held);
        assert!(!s.ask(None).done);
        let behind = s.ask(None);
        assert_eq!((behind.done, behind.waiting), (false, 1));
        assert_eq!(
            held.opened.load(Ordering::Acquire),
            1,
            "only the pass looked"
        );
        held.release();
    }

    #[test]
    fn a_reply_round_trips() {
        let left = Left {
            pass: 3,
            done: true,
            waiting: 2,
            refused: 1,
        };
        assert_eq!(Left::parse(&left.record()), Some(left));
        assert_eq!(Left::parse("error: unknown request\n"), None);
    }
}
