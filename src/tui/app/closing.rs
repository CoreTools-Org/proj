// the closing phase: what the console cleans up before it leaves, as named steps with honest progress
use super::msg::Data;
use crate::{
    cloud::buildcache,
    config::Dirs,
    settings::Motion,
    tui::{
        anim::{self, FRAME, SPIN},
        view::fmt_bytes,
        views::{boot::StepState, closing::Line},
    },
};
use crossbeam_channel::Sender;
use std::{
    thread,
    time::{Duration, Instant},
};

// a step still running after this shows on screen; a faster one that finds nothing to do never does
pub const GRACE: Duration = Duration::from_millis(150);
// the whole phase never outlives this; what is unfinished is named and the console leaves anyway
pub const CAP: Duration = Duration::from_secs(10);
const FAREWELL_FULL: Duration = Duration::from_millis(300);
const FAREWELL_REDUCED: Duration = Duration::from_millis(120);
// a card that came on stays readable this long before the farewell starts
const HOLD_FULL: Duration = Duration::from_millis(900);
const HOLD_REDUCED: Duration = Duration::from_millis(700);
const UNFINISHED: &str = "not finished";
const SKIPPED: &str = "skipped";
pub const ENDED_BADLY: &str = "ended with an error";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Tasks,
    Session,
    Cache,
    Tidy,
}

// what a background step found, sent back as `Data::Closing`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub step: Step,
    pub freed: u64,
    pub count: usize,
}

pub struct Plan {
    // live runs that were asked to stop
    pub tasks: usize,
    // the session of this process, named by what stopping it does
    pub session: Option<&'static str>,
    // the console has directories to tidy
    pub maintenance: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Advance {
    Wait,
    // start the background steps
    Maintain,
    Exit,
    // leave with the forced-stop error: a session did not finish stopping
    Force,
}

struct Row {
    step: Step,
    name: &'static str,
    state: StepState,
    since: Instant,
    shown: bool,
    freed: u64,
    count: usize,
    why: Option<&'static str>,
}

impl Row {
    fn new(step: Step, name: &'static str, now: Instant) -> Self {
        Self {
            step,
            name,
            state: StepState::Todo,
            since: now,
            shown: false,
            freed: 0,
            count: 0,
            why: None,
        }
    }

    fn active(mut self, now: Instant) -> Self {
        self.state = StepState::Active;
        self.since = now;
        self
    }

    fn over(&self) -> bool {
        matches!(self.state, StepState::Done | StepState::Failed)
    }

    fn visible(&self, now: Instant) -> bool {
        self.shown || (self.state == StepState::Active && now >= self.since + GRACE)
    }

    fn gave_up(&self) -> bool {
        self.state == StepState::Failed && matches!(self.why, Some(UNFINISHED | SKIPPED))
    }

    fn note(&self) -> String {
        match (self.state, self.step) {
            (StepState::Failed, _) => self.why.unwrap_or(UNFINISHED).to_owned(),
            (StepState::Done, Step::Tasks) => format!("{} stopped", self.count),
            (StepState::Done, Step::Cache) if self.freed > 0 => {
                format!("{} freed", fmt_bytes(self.freed))
            }
            (StepState::Done, Step::Cache) => "within its bound".to_owned(),
            (StepState::Done, Step::Tidy) if self.count > 0 => format!("{} removed", self.count),
            (StepState::Done, Step::Tidy) => "nothing stale".to_owned(),
            _ => String::new(),
        }
    }
}

pub struct Closing {
    start: Instant,
    motion: Motion,
    rows: Vec<Row>,
    maintaining: bool,
    farewell: Option<Instant>,
    seen: Option<Instant>,
    unclean: bool,
    left: bool,
    drawn: bool,
}

impl Closing {
    // None when there is nothing to clean up: the console leaves at once
    pub fn new(now: Instant, motion: Motion, plan: Plan) -> Option<Self> {
        let mut rows = Vec::new();
        if plan.tasks > 0 {
            let mut r = Row::new(Step::Tasks, "stop tasks", now).active(now);
            r.shown = true;
            r.count = plan.tasks;
            rows.push(r);
        }
        if let Some(name) = plan.session {
            let mut r = Row::new(Step::Session, name, now).active(now);
            r.shown = true;
            rows.push(r);
        }
        if plan.maintenance {
            rows.push(Row::new(Step::Cache, "prune build cache", now));
            rows.push(Row::new(Step::Tidy, "clear stale files", now));
        }
        let seen = rows.iter().any(|r| r.shown).then_some(now);
        (!rows.is_empty()).then_some(Self {
            start: now,
            motion,
            rows,
            maintaining: false,
            farewell: None,
            seen,
            unclean: false,
            left: false,
            drawn: false,
        })
    }

    pub fn start(&self) -> Instant {
        self.start
    }

    pub fn title(&self) -> &'static str {
        if self.farewell.is_some() {
            "Closed"
        } else {
            "Closing proj"
        }
    }

    pub fn has(&self, step: Step) -> bool {
        self.rows.iter().any(|r| r.step == step && !r.over())
    }

    // a session of this process came up while the console was closing: it is stopped too
    pub fn watch_session(&mut self, name: &'static str, now: Instant) -> bool {
        if self.farewell.is_some() || self.left || self.has(Step::Session) {
            return false;
        }
        self.rows.retain(|r| r.step != Step::Session);
        let mut r = Row::new(Step::Session, name, now).active(now);
        r.shown = true;
        self.rows.insert(0, r);
        true
    }

    pub fn session_pending(&self) -> bool {
        self.has(Step::Session)
    }

    pub fn tasks_idle(&mut self, now: Instant) {
        let n = self
            .rows
            .iter()
            .find(|r| r.step == Step::Tasks)
            .map_or(0, |r| r.count);
        self.finish(Step::Tasks, now, 0, n);
    }

    // a step ended; it stays off screen unless it was already showing or it did something
    pub fn finish(&mut self, step: Step, now: Instant, freed: u64, count: usize) {
        let Some(r) = self.rows.iter_mut().find(|r| r.step == step && !r.over()) else {
            return;
        };
        let seen = r.visible(now);
        r.state = StepState::Done;
        r.freed = freed;
        r.count = count;
        r.shown = seen || freed > 0 || count > 0;
        if step == Step::Cache
            && let Some(t) = self.rows.iter_mut().find(|r| r.step == Step::Tidy)
        {
            t.state = StepState::Active;
            t.since = now;
        }
    }

    pub fn fail(&mut self, step: Step, now: Instant, why: &'static str) {
        if let Some(r) = self.rows.iter_mut().find(|r| r.step == step && !r.over()) {
            r.state = StepState::Failed;
            r.why = Some(why);
            r.shown = true;
            r.since = now;
        }
    }

    fn farewell_len(&self) -> Duration {
        match self.motion {
            Motion::Full => FAREWELL_FULL,
            Motion::Reduced => FAREWELL_REDUCED,
            Motion::Off => Duration::ZERO,
        }
    }

    fn hold(&self) -> Duration {
        match self.motion {
            Motion::Full => HOLD_FULL,
            Motion::Reduced => HOLD_REDUCED,
            Motion::Off => Duration::ZERO,
        }
    }

    pub fn screen_on(&self, now: Instant) -> bool {
        self.rows.iter().any(|r| r.visible(now))
    }

    // the first call after the screen came on answers true
    pub fn mark_drawn(&mut self) -> bool {
        !std::mem::replace(&mut self.drawn, true)
    }

    // 1 while the work shows; the farewell dissolves it with full motion
    pub fn fade(&self, now: Instant) -> f32 {
        match (self.farewell, self.motion) {
            (Some(t0), Motion::Full) => 1.0 - anim::smooth(anim::progress(t0, now, FAREWELL_FULL)),
            _ => 1.0,
        }
    }

    pub fn advance(&mut self, now: Instant) -> Advance {
        if self.left {
            return Advance::Wait;
        }
        if self.seen.is_none() && self.screen_on(now) {
            self.seen = Some(now);
        }
        if let Some(t0) = self.farewell {
            return if now >= t0 + self.farewell_len() {
                self.leave()
            } else {
                Advance::Wait
            };
        }
        if now >= self.start + CAP {
            for r in self.rows.iter_mut().filter(|r| !r.over()) {
                self.unclean |= r.step == Step::Session;
                r.why = Some(if r.state == StepState::Todo {
                    SKIPPED
                } else {
                    UNFINISHED
                });
                r.state = StepState::Failed;
                r.shown = true;
            }
            return self.wrap(now);
        }
        let held = self
            .rows
            .iter()
            .any(|r| matches!(r.step, Step::Tasks | Step::Session) && !r.over());
        if !held
            && !self.maintaining
            && let Some(c) = self
                .rows
                .iter_mut()
                .find(|r| r.step == Step::Cache && r.state == StepState::Todo)
        {
            self.maintaining = true;
            c.state = StepState::Active;
            c.since = now;
            return Advance::Maintain;
        }
        if self.rows.iter().all(Row::over) {
            return self.wrap(now);
        }
        Advance::Wait
    }

    // every step is over: a screen that was shown gets its farewell, anything else leaves at once
    fn wrap(&mut self, now: Instant) -> Advance {
        if self.farewell_len().is_zero() || !self.screen_on(now) {
            return self.leave();
        }
        let readable = self.seen.unwrap_or(now) + self.hold();
        self.farewell = Some(now.max(readable));
        Advance::Wait
    }

    fn leave(&mut self) -> Advance {
        self.left = true;
        if self.unclean {
            Advance::Force
        } else {
            Advance::Exit
        }
    }

    // the next instant the screen changes by itself; the timers run unfocused, the frames do not
    pub fn deadline(&self, now: Instant, focused: bool) -> Option<Instant> {
        if self.left {
            return None;
        }
        let mut v = Vec::new();
        match self.farewell {
            Some(t0) => {
                let end = t0 + self.farewell_len();
                v.push(end);
                if focused && self.motion == Motion::Full && now < end {
                    v.push(now + FRAME);
                }
            }
            None => {
                v.push(self.start + CAP);
                for r in &self.rows {
                    let seen_at = r.since + GRACE;
                    if r.state == StepState::Active && !r.shown && now < seen_at {
                        v.push(seen_at);
                    }
                }
                let turning = self.rows.iter().any(|r| r.state == StepState::Active);
                if focused && self.motion != Motion::Off && turning && self.screen_on(now) {
                    v.push(anim::next_spin(self.start, now, SPIN));
                }
            }
        }
        v.into_iter().min()
    }

    pub fn lines(&self, now: Instant) -> Vec<Line> {
        self.rows
            .iter()
            .filter(|r| r.visible(now))
            .map(|r| Line {
                name: r.name,
                state: r.state,
                note: r.note(),
            })
            .collect()
    }

    // what the cleanup achieved so far, in one line
    pub fn summary(&self) -> String {
        let sum = |step: Step| -> (u64, usize) {
            self.rows
                .iter()
                .filter(|r| r.step == step && r.state == StepState::Done)
                .fold((0, 0), |a, r| (a.0 + r.freed, a.1 + r.count))
        };
        let (freed, _) = sum(Step::Cache);
        let (_, stopped) = sum(Step::Tasks);
        let (_, removed) = sum(Step::Tidy);
        let mut parts = Vec::new();
        if freed > 0 {
            parts.push(format!("freed {}", fmt_bytes(freed)));
        }
        if stopped > 0 {
            let unit = if stopped == 1 { "task" } else { "tasks" };
            parts.push(format!("{stopped} {unit} stopped"));
        }
        if removed > 0 {
            let unit = if removed == 1 { "file" } else { "files" };
            parts.push(format!("{removed} stale {unit} removed"));
        }
        let undone: Vec<&str> = self
            .rows
            .iter()
            .filter(|r| r.gave_up())
            .map(|r| r.name)
            .collect();
        if !undone.is_empty() {
            parts.push(format!("unfinished: {}", undone.join(", ")));
        }
        parts.join(" · ")
    }
}

// the quick, bounded housekeeping of this machine's proj files; never touches user data
fn tidy(dirs: &Dirs) -> usize {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let s = crate::guest::retain::tidy(dirs);
        s.sockets + s.scratch
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = dirs;
        0
    }
}

// the background steps in order; each reports as it ends
pub fn maintain(dirs: Option<&Dirs>, mut report: impl FnMut(Report)) {
    let freed = dirs.map_or(0, buildcache::prune_gocache);
    report(Report {
        step: Step::Cache,
        freed,
        count: 0,
    });
    let count = dirs.map_or(0, tidy);
    report(Report {
        step: Step::Tidy,
        freed: 0,
        count,
    });
}

// runs `maintain` off the UI thread; if it cannot start, both steps report nothing done so the phase still ends
pub fn spawn_maintenance(dirs: Option<Dirs>, tx: Sender<Data>) {
    let work = tx.clone();
    let started = thread::Builder::new()
        .name("proj-closing".into())
        .spawn(move || {
            maintain(dirs.as_ref(), |r| {
                let _ = work.send(Data::Closing(r));
            });
        });
    if started.is_err() {
        maintain(None, |r| {
            let _ = tx.try_send(Data::Closing(r));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn plan(tasks: usize, session: Option<&'static str>, maintenance: bool) -> Plan {
        Plan {
            tasks,
            session,
            maintenance,
        }
    }

    fn names(c: &Closing, now: Instant) -> Vec<&'static str> {
        c.lines(now).iter().map(|l| l.name).collect()
    }

    #[test]
    fn nothing_planned_means_no_closing_phase() {
        assert!(Closing::new(Instant::now(), Motion::Full, plan(0, None, false)).is_none());
    }

    #[test]
    fn tasks_and_session_show_from_the_start_and_the_background_steps_stay_hidden() {
        let t0 = Instant::now();
        let c = Closing::new(t0, Motion::Full, plan(2, Some("unmount"), true)).unwrap();
        assert_eq!(names(&c, t0), vec!["stop tasks", "unmount"]);
        assert!(c.screen_on(t0));
    }

    #[test]
    fn the_background_steps_run_only_once_tasks_and_session_are_over() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Off, plan(1, Some("stop serving"), true)).unwrap();
        assert_eq!(c.advance(t0), Advance::Wait);
        c.tasks_idle(t0);
        assert_eq!(c.advance(t0), Advance::Wait, "the session still runs");
        c.finish(Step::Session, t0, 0, 0);
        assert_eq!(c.advance(t0), Advance::Maintain);
        assert_eq!(c.advance(t0), Advance::Wait, "asked for once");
        c.finish(Step::Cache, t0, 0, 0);
        c.finish(Step::Tidy, t0, 0, 0);
        assert_eq!(c.advance(t0), Advance::Exit);
        assert_eq!(c.advance(t0), Advance::Wait, "it leaves once");
    }

    #[test]
    fn a_step_that_finds_nothing_inside_the_grace_never_shows() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Full, plan(0, None, true)).unwrap();
        assert_eq!(c.advance(t0), Advance::Maintain);
        assert!(!c.screen_on(t0 + GRACE - ms(1)));
        c.finish(Step::Cache, t0 + ms(5), 0, 0);
        c.finish(Step::Tidy, t0 + ms(9), 0, 0);
        assert!(!c.screen_on(t0 + ms(9)));
        assert_eq!(
            c.advance(t0 + ms(9)),
            Advance::Exit,
            "no screen, no farewell"
        );
    }

    #[test]
    fn a_step_still_running_after_the_grace_shows_with_a_spinner_row() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Full, plan(0, None, true)).unwrap();
        c.advance(t0);
        assert!(c.screen_on(t0 + GRACE));
        assert_eq!(names(&c, t0 + GRACE), vec!["prune build cache"]);
        assert_eq!(c.lines(t0 + GRACE)[0].state, StepState::Active);
        assert_eq!(c.deadline(t0, true), Some(t0 + GRACE));
    }

    #[test]
    fn a_step_that_did_something_shows_with_its_result_and_the_summary_adds_up() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Full, plan(3, None, true)).unwrap();
        c.tasks_idle(t0);
        assert_eq!(c.advance(t0), Advance::Maintain);
        c.finish(Step::Cache, t0, 182 << 20, 0);
        c.finish(Step::Tidy, t0, 0, 2);
        let l = c.lines(t0);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].note, "3 stopped");
        assert_eq!(l[1].note, "182 MiB freed");
        assert_eq!(l[2].note, "2 removed");
        assert_eq!(
            c.summary(),
            "freed 182 MiB · 3 tasks stopped · 2 stale files removed"
        );
    }

    #[test]
    fn the_farewell_length_follows_motion_and_only_full_dissolves() {
        for (motion, hold, len) in [
            (Motion::Full, HOLD_FULL, FAREWELL_FULL),
            (Motion::Reduced, HOLD_REDUCED, FAREWELL_REDUCED),
        ] {
            let t0 = Instant::now();
            let mut c = Closing::new(t0, motion, plan(1, None, false)).unwrap();
            c.tasks_idle(t0);
            assert_eq!(
                c.advance(t0),
                Advance::Wait,
                "{motion:?} holds the final frame"
            );
            assert_eq!(c.title(), "Closed");
            assert_eq!(
                c.advance(t0 + hold + len - ms(1)),
                Advance::Wait,
                "{motion:?} stays readable"
            );
            assert_eq!(c.advance(t0 + hold + len), Advance::Exit);
        }
        let t0 = Instant::now();
        let mut full = Closing::new(t0, Motion::Full, plan(1, None, false)).unwrap();
        full.tasks_idle(t0);
        full.advance(t0);
        assert_eq!(
            full.fade(t0 + HOLD_FULL),
            1.0,
            "nothing fades while the card is held"
        );
        let mid = t0 + HOLD_FULL + ms(150);
        assert!(full.fade(mid) < 1.0 && full.fade(mid) > 0.0);
        assert_eq!(full.fade(t0 + HOLD_FULL + FAREWELL_FULL), 0.0);
        let mut reduced = Closing::new(t0, Motion::Reduced, plan(1, None, false)).unwrap();
        reduced.tasks_idle(t0);
        reduced.advance(t0);
        assert_eq!(
            reduced.fade(t0 + HOLD_REDUCED + ms(60)),
            1.0,
            "reduced motion never fades"
        );
        let mut off = Closing::new(t0, Motion::Off, plan(1, None, false)).unwrap();
        off.tasks_idle(t0);
        assert_eq!(off.advance(t0), Advance::Exit, "off skips the farewell");
    }

    #[test]
    fn a_card_that_came_on_late_is_held_from_when_it_appeared() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Full, plan(1, None, false)).unwrap();
        c.advance(t0);
        let done = t0 + ms(2000);
        c.tasks_idle(done);
        assert_eq!(c.advance(done), Advance::Wait);
        assert_eq!(
            c.advance(t0 + HOLD_FULL + FAREWELL_FULL),
            Advance::Wait,
            "held past the work, not from the start"
        );
        assert_eq!(c.advance(done + FAREWELL_FULL), Advance::Exit);
    }

    #[test]
    fn the_cap_ends_the_phase_and_names_what_did_not_finish() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Full, plan(1, None, true)).unwrap();
        assert_eq!(c.advance(t0 + CAP - ms(1)), Advance::Wait);
        assert_eq!(
            c.advance(t0 + CAP),
            Advance::Wait,
            "the farewell shows what was left"
        );
        let l = c.lines(t0 + CAP);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].state, StepState::Failed);
        assert_eq!(l[0].note, "not finished");
        assert_eq!(l[1].note, "skipped");
        assert_eq!(
            c.summary(),
            "unfinished: stop tasks, prune build cache, clear stale files"
        );
        assert_eq!(c.advance(t0 + CAP + FAREWELL_FULL), Advance::Exit);
    }

    #[test]
    fn an_unfinished_session_makes_the_exit_a_forced_one() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Off, plan(0, Some("unmount"), false)).unwrap();
        assert!(c.session_pending());
        assert_eq!(c.advance(t0 + CAP), Advance::Force);
        let mut ok = Closing::new(t0, Motion::Off, plan(0, Some("unmount"), false)).unwrap();
        ok.fail(Step::Session, t0, ENDED_BADLY);
        assert!(!ok.session_pending());
        assert_eq!(
            ok.advance(t0),
            Advance::Exit,
            "a session that ended badly is still over"
        );
    }

    #[test]
    fn a_session_that_comes_up_while_closing_is_watched_once() {
        let t0 = Instant::now();
        let mut c = Closing::new(t0, Motion::Off, plan(1, None, false)).unwrap();
        assert!(c.watch_session("stop serving", t0));
        assert!(
            !c.watch_session("stop serving", t0),
            "one row per live session"
        );
        assert_eq!(names(&c, t0), vec!["stop serving", "stop tasks"]);
        c.finish(Step::Session, t0, 0, 0);
        assert!(
            c.watch_session("unmount", t0),
            "a new one after the first ended"
        );
        assert_eq!(c.rows.iter().filter(|r| r.step == Step::Session).count(), 1);
    }

    #[test]
    fn the_timers_run_unfocused_but_the_spinner_frames_do_not() {
        let t0 = Instant::now();
        let c = Closing::new(t0, Motion::Full, plan(1, None, false)).unwrap();
        let focused = c.deadline(t0, true).unwrap();
        assert_eq!(focused, t0 + SPIN);
        assert_eq!(c.deadline(t0, false), Some(t0 + CAP));
        let off = Closing::new(t0, Motion::Off, plan(1, None, false)).unwrap();
        assert_eq!(
            off.deadline(t0, true),
            Some(t0 + CAP),
            "no spinner without motion"
        );
    }

    #[test]
    fn maintain_reports_the_cache_then_the_stale_files_even_with_nothing_to_do() {
        let mut got = Vec::new();
        maintain(None, |r| got.push(r));
        assert_eq!(
            got,
            vec![
                Report {
                    step: Step::Cache,
                    freed: 0,
                    count: 0
                },
                Report {
                    step: Step::Tidy,
                    freed: 0,
                    count: 0
                },
            ]
        );
    }

    #[test]
    fn the_worker_sends_its_reports_over_the_data_channel() {
        let (tx, rx) = bounded::<Data>(4);
        spawn_maintenance(None, tx);
        let mut steps = Vec::new();
        for _ in 0..2 {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Data::Closing(r) => steps.push(r.step),
                _ => panic!("only closing reports travel here"),
            }
        }
        assert_eq!(steps, vec![Step::Cache, Step::Tidy]);
    }
}
