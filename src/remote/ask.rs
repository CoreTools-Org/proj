// the asks a listing makes of other machines: each runs on its own thread, so a machine that does not answer
// costs the listing its budget and no more, and a machine is never asked twice at once however often it is polled
use crate::crypto::trust::PeerKey;
use crate::peer::PeerError;
use crate::sys::lock;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

// what a machine gets to answer; the machines are asked together, so it is also the most a listing waits
pub const BUDGET: Duration = Duration::from_secs(8);
// asks in flight on one board, so a listing never starts more threads than this
const FLIGHTS_MAX: usize = 32;
const SLICE: Duration = Duration::from_millis(100);

pub type Work<T> = Box<dyn FnOnce() -> Result<T, PeerError> + Send>;

pub fn work<T>(f: impl FnOnce() -> Result<T, PeerError> + Send + 'static) -> Work<T> {
    Box::new(f)
}

// why a machine gave no answer, with the `code` of the skipped lists
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
    pub code: &'static str,
    pub message: String,
}

impl Skip {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<&PeerError> for Skip {
    fn from(e: &PeerError) -> Self {
        Self::new(e.code(), e.to_string())
    }
}

struct Flight<T> {
    answer: Mutex<Option<Result<T, Skip>>>,
    ready: Condvar,
}

impl<T: Clone> Flight<T> {
    fn open() -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(None),
            ready: Condvar::new(),
        })
    }

    fn finish(&self, answer: Result<T, Skip>) {
        *lock(&self.answer) = Some(answer);
        self.ready.notify_all();
    }

    // the answer, or None when `until` passes or `cancel` says stop first
    fn wait(&self, until: Instant, cancel: &dyn Fn() -> bool) -> Option<Result<T, Skip>> {
        let mut held = lock(&self.answer);
        loop {
            if let Some(a) = held.as_ref() {
                return Some(a.clone());
            }
            let now = Instant::now();
            if now >= until || cancel() {
                return None;
            }
            held = self
                .ready
                .wait_timeout(held, (until - now).min(SLICE))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

// (machine asking, machine asked, the ask)
type Flights<T> = Vec<(PeerKey, PeerKey, Arc<Flight<T>>)>;

// the asks in flight of one kind, one per machine asked and machine asking
pub struct Board<T> {
    flights: Mutex<Flights<T>>,
}

impl<T> Default for Board<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Board<T> {
    pub const fn new() -> Self {
        Self {
            flights: Mutex::new(Vec::new()),
        }
    }

    fn end(&self, this: PeerKey, who: PeerKey, flight: &Arc<Flight<T>>) {
        lock(&self.flights)
            .retain(|(t, w, f)| !(*t == this && *w == who && Arc::ptr_eq(f, flight)));
    }
}

impl<T: Clone + Send + 'static> Board<T> {
    // the ask of `who` that is still in flight, else a new one running `work` on its own thread
    fn join(&'static self, this: PeerKey, who: PeerKey, work: Work<T>) -> Arc<Flight<T>> {
        let mut flights = lock(&self.flights);
        if let Some((_, _, f)) = flights.iter().find(|(t, w, _)| *t == this && *w == who) {
            return f.clone();
        }
        let flight = Flight::open();
        if flights.len() >= FLIGHTS_MAX {
            flight.finish(Err(Skip::new(
                "error",
                "too many asks of other machines are still waiting",
            )));
            return flight;
        }
        flights.push((this, who, flight.clone()));
        drop(flights);
        let run = flight.clone();
        let spawned = thread::Builder::new()
            .name("proj-peer-ask".into())
            .spawn(move || {
                let answer = match catch_unwind(AssertUnwindSafe(work)) {
                    Ok(r) => r.map_err(|e| Skip::from(&e)),
                    Err(_) => Err(Skip::new("error", "the ask failed unexpectedly")),
                };
                self.end(this, who, &run);
                run.finish(answer);
            });
        if let Err(e) = spawned {
            self.end(this, who, &flight);
            flight.finish(Err(Skip::new(
                "error",
                format!("could not start the ask: {e}"),
            )));
        }
        flight
    }
}

// asks every machine together and waits up to `budget` for the answers, returned in the order asked. a machine still
// working at the end is answered `timeout` and its ask goes on, for the next listing to find
pub fn gather<T: Clone + Send + 'static>(
    board: &'static Board<T>,
    this: PeerKey,
    asks: Vec<(PeerKey, Work<T>)>,
    budget: Duration,
    cancel: &dyn Fn() -> bool,
) -> Vec<Result<T, Skip>> {
    let flights: Vec<_> = asks
        .into_iter()
        .map(|(who, work)| board.join(this, who, work))
        .collect();
    let until = Instant::now() + budget;
    flights
        .iter()
        .map(|f| {
            f.wait(until, cancel).unwrap_or_else(|| {
                Err(Skip::new(
                    "timeout",
                    format!("no answer within {} s", budget.as_secs()),
                ))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{Sender, bounded};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn never() -> bool {
        false
    }

    // an ask that counts itself and answers once the sender it comes with is used or dropped
    fn held(ran: &'static AtomicUsize, answer: u32) -> (Sender<()>, Work<u32>) {
        let (release, gate) = bounded::<()>(1);
        let w = work(move || {
            ran.fetch_add(1, Ordering::SeqCst);
            let _ = gate.recv();
            Ok(answer)
        });
        (release, w)
    }

    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < end, "never happened: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_machine_that_does_not_answer_is_timed_out_while_the_others_answer() {
        static BOARD: Board<u32> = Board::new();
        static RAN: AtomicUsize = AtomicUsize::new(0);
        let (release, slow) = held(&RAN, 9);
        let begun = Instant::now();
        let got = gather(
            &BOARD,
            PeerKey([1; 32]),
            vec![
                (PeerKey([2; 32]), work(|| Ok(1))),
                (PeerKey([3; 32]), slow),
                (PeerKey([4; 32]), work(|| Err(PeerError::Failed))),
            ],
            Duration::from_millis(300),
            &never,
        );
        assert!(
            begun.elapsed() < Duration::from_secs(5),
            "{:?}",
            begun.elapsed()
        );
        assert_eq!(got[0], Ok(1));
        assert_eq!(got[1].as_ref().unwrap_err().code, "timeout");
        assert!(
            got[2].is_err(),
            "a failed ask is a skip with its own reason"
        );
        release.send(()).unwrap();
    }

    #[test]
    fn a_second_poll_joins_the_ask_in_flight_instead_of_starting_another() {
        static BOARD: Board<u32> = Board::new();
        static RAN: AtomicUsize = AtomicUsize::new(0);
        let slow = PeerKey([3; 32]);
        let me = PeerKey([1; 32]);
        let (release, first) = held(&RAN, 7);
        let got = gather(
            &BOARD,
            me,
            vec![(slow, first)],
            Duration::from_millis(50),
            &never,
        );
        assert_eq!(got[0].as_ref().unwrap_err().code, "timeout");

        let (_unused, second) = held(&RAN, 8);
        let got = thread::scope(|s| {
            let poll = s.spawn(|| {
                gather(
                    &BOARD,
                    me,
                    vec![(slow, second)],
                    Duration::from_secs(20),
                    &never,
                )
            });
            // held by the board, by the thread that asks and by the poll that waits with it
            until("the second poll waiting", || {
                Arc::strong_count(&lock(&BOARD.flights)[0].2) == 3
            });
            release.send(()).unwrap();
            poll.join().unwrap()
        });
        assert_eq!(
            got[0],
            Ok(7),
            "the second poll takes the first ask's answer"
        );
        assert_eq!(RAN.load(Ordering::SeqCst), 1, "one ask for one machine");

        let again = gather(
            &BOARD,
            me,
            vec![(slow, work(|| Ok(9)))],
            Duration::from_secs(20),
            &never,
        );
        assert_eq!(again[0], Ok(9), "an ask that ended is asked afresh");
    }

    #[test]
    fn machines_of_two_askers_are_asked_separately() {
        static BOARD: Board<u32> = Board::new();
        static RAN: AtomicUsize = AtomicUsize::new(0);
        let far = PeerKey([3; 32]);
        let (release_a, a) = held(&RAN, 1);
        let (release_b, b) = held(&RAN, 2);
        let wait = Duration::from_millis(50);
        gather(&BOARD, PeerKey([1; 32]), vec![(far, a)], wait, &never);
        gather(&BOARD, PeerKey([2; 32]), vec![(far, b)], wait, &never);
        until("both asks ran", || RAN.load(Ordering::SeqCst) == 2);
        release_a.send(()).unwrap();
        release_b.send(()).unwrap();
    }

    #[test]
    fn a_stop_ends_the_wait_before_the_budget() {
        static BOARD: Board<u32> = Board::new();
        static RAN: AtomicUsize = AtomicUsize::new(0);
        let (release, slow) = held(&RAN, 1);
        let begun = Instant::now();
        let got = gather(
            &BOARD,
            PeerKey([1; 32]),
            vec![(PeerKey([3; 32]), slow)],
            Duration::from_secs(60),
            &|| begun.elapsed() > Duration::from_millis(200),
        );
        assert!(begun.elapsed() < Duration::from_secs(10));
        assert!(got[0].is_err());
        release.send(()).unwrap();
    }

    #[test]
    fn an_ask_that_panics_is_an_error_and_does_not_block_the_next_one() {
        static BOARD: Board<u32> = Board::new();
        let (me, far) = (PeerKey([1; 32]), PeerKey([3; 32]));
        let got = gather(
            &BOARD,
            me,
            vec![(far, work(|| panic!("an ask that panics")))],
            Duration::from_secs(20),
            &never,
        );
        assert_eq!(got[0].as_ref().unwrap_err().code, "error");
        let got = gather(
            &BOARD,
            me,
            vec![(far, work(|| Ok(5)))],
            Duration::from_secs(20),
            &never,
        );
        assert_eq!(got[0], Ok(5));
    }
}
