// macos notes the date and length of a file as it is closed for good, and compares them with what it has of it once the
// next open is answered. when they differ it takes back the pages it kept, under a lock that a program writing one of
// them needs to get done, and both hang until the mac is restarted. so a file is changed only once the opens of it that
// began before are through
use super::cache::lock;
use super::tree::NodeId;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// from the answer until the program it was for has gone on. it is not told whose an open is, so a program that has the
// file open to read waits for itself as well
const THROUGH: Duration = Duration::from_millis(25);
// two that begin at once can arrive the other way round
const BESIDE: Duration = Duration::from_millis(5);
// how long a file counts as one that others open
const SHARED: Duration = Duration::from_secs(2);
// an open fetches what it reads, and gives up sooner than this
const PATIENCE: Duration = Duration::from_secs(8);

struct Open {
    no: u64,
    came: Instant,
    writes: bool,
    // it is still to be let through
    waits: bool,
    answered: Option<Instant>,
}

#[derive(Default)]
struct File {
    open: Vec<Open>,
    read: Option<Instant>,
}

#[derive(Default)]
struct State {
    no: u64,
    files: FxHashMap<NodeId, File>,
    // when to see whether a file can be forgotten
    due: VecDeque<(Instant, NodeId)>,
}

impl State {
    fn forget_due(&mut self, now: Instant) {
        while let Some(&(at, id)) = self.due.front()
            && at <= now
        {
            self.due.pop_front();
            let Some(f) = self.files.get_mut(&id) else {
                continue;
            };
            f.forget_old(now);
            if f.open.is_empty() && f.read.is_none_or(|at| now >= at + SHARED) {
                self.files.remove(&id);
            }
        }
    }
}

#[derive(Default)]
pub struct Opens {
    st: Mutex<State>,
    cv: Condvar,
}

// one open, from the moment it is asked for until it is answered
pub struct Opening {
    all: Arc<Opens>,
    id: NodeId,
    no: u64,
}

impl File {
    fn forget_old(&mut self, now: Instant) {
        let through = |o: &Open| o.answered.is_some_and(|at| now >= at + THROUGH);
        self.open.retain(|o| !through(o));
    }

    // when the opens that began by `by` are through: None once they are, and no time while one is unanswered
    fn until(&self, me: Option<u64>, by: Instant) -> Option<Option<Instant>> {
        let before = |o: &&Open| Some(o.no) != me && !o.waits && o.came <= by;
        let ends = self.open.iter().filter(before);
        let ends = ends.map(|o| o.answered.map(|at| at + THROUGH));
        ends.reduce(|a, b| Some(a?.max(b?)))
    }
}

impl Opens {
    pub fn begin(self: &Arc<Self>, id: NodeId, writes: bool) -> Opening {
        let mut st = lock(&self.st);
        let came = Instant::now();
        st.forget_due(came);
        st.no += 1;
        let no = st.no;
        let f = st.files.entry(id).or_default();
        f.forget_old(came);
        if !writes {
            f.read = Some(came);
        }
        f.open.push(Open {
            no,
            came,
            writes,
            waits: writes,
            answered: None,
        });
        Opening {
            all: self.clone(),
            id,
            no,
        }
    }

    // one that has closed the file is through. which of them it was is not told, and the first is the safe one to take
    pub fn closed(&self, id: NodeId, writes: bool) {
        let mut st = lock(&self.st);
        let Some(f) = st.files.get_mut(&id) else {
            return;
        };
        let done = |o: &Open| o.writes == writes && o.answered.is_some();
        if let Some(i) = f.open.iter().position(done) {
            f.open.remove(i);
            self.cv.notify_all();
        }
    }

    // whether the date or length of a file can be changed now. `writer`: a program has it open to write
    pub fn may_change(&self, id: NodeId, writer: bool) -> bool {
        self.change(&lock(&self.st), id, writer).is_none()
    }

    pub fn await_change(&self, id: NodeId, writer: bool) {
        self.wait(|st| self.change(st, id, writer));
    }

    fn change(&self, st: &State, id: NodeId, writer: bool) -> Option<Option<Instant>> {
        let f = st.files.get(&id)?;
        let now = Instant::now();
        // its own open waited for those before it, unless one of them is yet to arrive
        let mine = f.open.iter().rev().find(|o| o.writes && !o.waits);
        let Some(mine) = mine else {
            return f.until(None, now).filter(|_| !writer).and_then(ahead(now));
        };
        let by = mine.came + BESIDE;
        let shared = f.read.is_some_and(|at| now < at + SHARED);
        if shared && now < by {
            return Some(Some(by));
        }
        f.until(Some(mine.no), by).and_then(ahead(now))
    }

    fn wait(&self, until: impl Fn(&mut State) -> Option<Option<Instant>>) {
        let end = Instant::now() + PATIENCE;
        let mut st = lock(&self.st);
        while let Some(at) = until(&mut st) {
            let now = Instant::now();
            if now >= end {
                return;
            }
            let left = at.unwrap_or(end).min(end).saturating_duration_since(now);
            st = match self.cv.wait_timeout(st, left) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }
}

// what is still to come of a time to wait until
fn ahead(now: Instant) -> impl Fn(Option<Instant>) -> Option<Option<Instant>> {
    move |at| at.is_none_or(|at| at > now).then_some(at)
}

impl Opening {
    fn turn(&self, st: &mut State) -> Option<Option<Instant>> {
        let f = st.files.get_mut(&self.id)?;
        let me = f.open.iter().position(|o| o.no == self.no)?;
        if !f.open[me].waits {
            return None;
        }
        let by = f.open[me].came + BESIDE;
        let at = f.until(Some(self.no), by).and_then(ahead(Instant::now()));
        if at.is_none() {
            f.open[me].waits = false;
        }
        at
    }

    // false while a program that writes would come between another one and its open
    pub fn may_go(&self) -> bool {
        self.turn(&mut lock(&self.all.st)).is_none()
    }

    pub fn wait(&self) {
        self.all.wait(|st| self.turn(st));
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        let mut st = lock(&self.all.st);
        let f = st.files.get_mut(&self.id);
        if let Some(o) = f.and_then(|f| f.open.iter_mut().find(|o| o.no == self.no)) {
            let now = Instant::now();
            (o.waits, o.answered) = (false, Some(now));
            st.due.push_back((now + SHARED, self.id));
        }
        self.all.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn took(f: impl FnOnce()) -> Duration {
        let began = Instant::now();
        f();
        began.elapsed()
    }

    #[test]
    fn one_that_writes_waits_until_those_that_opened_before_it_are_through() {
        let all = Arc::new(Opens::default());
        drop(all.begin(7, false));
        let mine = all.begin(7, true);
        assert!(!mine.may_go());
        assert!(took(|| mine.wait()) > THROUGH / 2);
        assert!(mine.may_go());
        // nor does the next one that writes come between
        let next = all.begin(7, true);
        assert!(!next.may_go(), "not answered yet");
        drop(mine);
        assert!(took(|| next.wait()) > THROUGH / 2);
        // another file, and one nobody else opens, have nothing to wait for
        assert!(all.begin(8, true).may_go());
    }

    #[test]
    fn one_that_has_closed_the_file_is_not_waited_for() {
        let all = Arc::new(Opens::default());
        let (one, two) = (all.begin(7, false), all.begin(7, false));
        drop((one, two));
        let mine = all.begin(7, true);
        all.closed(7, false);
        assert!(!mine.may_go(), "one of them is still there");
        all.closed(7, false);
        assert!(mine.may_go());
    }

    #[test]
    fn a_reader_never_waits_and_one_that_comes_later_is_not_waited_for() {
        let all = Arc::new(Opens::default());
        let mine = all.begin(7, true);
        assert!(mine.may_go());
        drop(mine);
        std::thread::sleep(BESIDE);
        let late = all.begin(7, false);
        assert!(late.may_go());
        assert!(all.may_change(7, true));
        drop(late);
    }

    #[test]
    fn a_change_waits_for_an_open_that_arrives_just_after_the_one_that_writes() {
        let all = Arc::new(Opens::default());
        drop(all.begin(7, false));
        all.closed(7, false);
        let mine = all.begin(7, true);
        assert!(mine.may_go());
        drop(mine);
        assert!(!all.may_change(7, true), "one can be on its way yet");
        let other = all.begin(7, false);
        std::thread::sleep(BESIDE);
        assert!(!all.may_change(7, true));
        drop(other);
        assert!(took(|| all.await_change(7, true)) > THROUGH / 2);
        assert!(all.may_change(7, true));
    }

    #[test]
    fn a_file_nobody_opens_any_more_is_forgotten() {
        let all = Arc::new(Opens::default());
        for id in 1..100 {
            drop(all.begin(id, id % 2 == 0));
        }
        let held = all.begin(200, false);
        lock(&all.st).forget_due(Instant::now());
        assert_eq!(lock(&all.st).files.len(), 100);
        lock(&all.st).forget_due(Instant::now() + SHARED);
        let left: Vec<_> = lock(&all.st).files.keys().copied().collect();
        assert_eq!(left, [200]);
        drop(held);
        lock(&all.st).forget_due(Instant::now() + SHARED);
        assert!(lock(&all.st).files.is_empty());
    }

    #[test]
    fn a_change_by_name_waits_for_every_open_unless_a_program_has_it_to_write() {
        let all = Arc::new(Opens::default());
        assert!(all.may_change(7, false));
        drop(all.begin(7, false));
        assert!(all.may_change(7, true));
        assert!(!all.may_change(7, false));
        all.await_change(7, false);
        assert!(all.may_change(7, false));
    }
}
