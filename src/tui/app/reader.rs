// parking raises SIGWINCH so the blocked `event::read` returns, then the thread waits on a condvar
use crossbeam_channel::{Receiver, bounded};
use ratatui::crossterm::event::{self, Event};
use rustix::process::{Signal, getpid, kill_process};
use std::{
    io,
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

const QUEUE: usize = 64;
const PARK_WAIT: Duration = Duration::from_secs(2);
const POKE_EVERY: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Running,
    // asked to park: the next event that comes out of the read parks the thread
    Wanted,
    Parked,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

pub struct Reader {
    shared: Arc<Shared>,
    pub rx: Receiver<Event>,
}

impl Reader {
    pub fn spawn() -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Running),
            cv: Condvar::new(),
        });
        let (tx, rx) = bounded::<Event>(QUEUE);
        let sh = shared.clone();
        thread::Builder::new()
            .name("proj-input".into())
            .spawn(move || {
                while let Ok(ev) = event::read() {
                    let mut parked = false;
                    {
                        let mut st = sh.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if *st == State::Wanted {
                            *st = State::Parked;
                            parked = true;
                            sh.cv.notify_all();
                            while *st == State::Parked {
                                st = sh.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
                            }
                        }
                    }
                    // the poke that woke a park is not input; anything else typed meanwhile is kept
                    if parked && matches!(ev, Event::Resize(..)) {
                        continue;
                    }
                    if tx.send(ev).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self { shared, rx })
    }

    // true once the thread is parked and the tty is free; false if it never reached the park point
    pub fn pause(&self) -> bool {
        {
            let mut st = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if *st == State::Parked {
                return true;
            }
            *st = State::Wanted;
        }
        let end = Instant::now() + PARK_WAIT;
        loop {
            let _ = kill_process(getpid(), Signal::WINCH);
            let st = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (st, _) = self
                .shared
                .cv
                .wait_timeout_while(st, POKE_EVERY, |s| *s == State::Wanted)
                .unwrap_or_else(PoisonError::into_inner);
            if *st == State::Parked {
                return true;
            }
            if Instant::now() >= end {
                drop(st);
                *self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = State::Running;
                return false;
            }
        }
    }

    pub fn resume(&self) {
        let mut st = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *st != State::Running {
            *st = State::Running;
            self.shared.cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // without a terminal `event::read` fails at once and the thread ends, so only the state machine is checked
    #[test]
    fn resume_without_a_park_is_harmless_and_pause_gives_up_when_nothing_reads() {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Running),
            cv: Condvar::new(),
        });
        let (_tx, rx) = bounded::<Event>(1);
        let r = Reader { shared, rx };
        r.resume();
        assert_eq!(*r.shared.state.lock().unwrap(), State::Running);
        let t = Instant::now();
        assert!(!r.pause());
        assert!(t.elapsed() >= PARK_WAIT);
        assert_eq!(
            *r.shared.state.lock().unwrap(),
            State::Running,
            "a failed pause leaves the reader running"
        );
    }

    #[test]
    fn a_parked_thread_wakes_on_resume() {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Parked),
            cv: Condvar::new(),
        });
        let (_tx, rx) = bounded::<Event>(1);
        let r = Reader {
            shared: shared.clone(),
            rx,
        };
        assert!(r.pause(), "already parked");
        let sh = shared.clone();
        let h = thread::spawn(move || {
            let mut st = sh.state.lock().unwrap();
            while *st == State::Parked {
                st = sh.cv.wait(st).unwrap();
            }
        });
        thread::sleep(Duration::from_millis(30));
        r.resume();
        h.join().unwrap();
    }
}
