// the jobs of the project: what runs on this machine and what this machine started elsewhere, with the output of the
// selected one, and the keys to send it a line, a signal or the end of its input, to kill it or to forget it. every
// action is the op `proj jobs` sends, over the session's control socket
use super::{
    View,
    remote::{self, Line, Typed, age, command_text, exit_word, live, short_id, state_word, who},
};
use crate::{
    output::remote::JobRow,
    remote::{
        console::{self, Failure, Runner, Session, Tail, Wire},
        fleet::Fleet,
    },
    tui::{
        anim::FRAME,
        app::{
            chrome::{HeaderStatus, Seg, Tone},
            msg::{Fx, Hint, HitId, HitMap, Msg, Toast, Ui},
            nav::ListNav,
        },
        ds::{Col, Panel, TableView, Txt, ellipsize, empty, glyphs, put, table},
        view::clean,
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    layout::Rect,
};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const JOB_LIST: u8 = 0;
const OUTPUT: u8 = 1;
// how often the output of the selected job is asked for again, and how soon the answer is looked for; a job
// that stays quiet is asked half as often each time, down to once every POLL_IDLE_MAX
const POLL: Duration = Duration::from_millis(600);
const POLL_IDLE_MAX: Duration = Duration::from_millis(4800);
const SETTLE: Duration = Duration::from_millis(80);
const TABLE_MIN_H: u16 = 6;
const OUTPUT_MIN_H: u16 = 7;
// the signals the `s` key offers, by key
const SIGNALS: [(char, &str); 7] = [
    ('i', "INT"),
    ('t', "TERM"),
    ('h', "HUP"),
    ('q', "QUIT"),
    ('1', "USR1"),
    ('2', "USR2"),
    ('k', "KILL"),
];

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("Jobs", "up down", "choose a job; its output follows below"),
        ("Jobs", "tab", "move between the jobs and their output"),
        (
            "Jobs",
            "up down",
            "in the output, scroll back; end follows it again",
        ),
        ("Jobs", "i", "send the running job a line of input"),
        ("Jobs", "E", "close the running job's input"),
        (
            "Jobs",
            "s",
            "send a signal: i int, t term, h hup, q quit, 1 usr1, 2 usr2, k kill",
        ),
        ("Jobs", "x", "kill: term, then kill after a short grace"),
        ("Jobs", "D", "forget an ended job and its output"),
        ("Jobs", "r", "read the job's output again"),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Jobs,
    Output,
}

// the job a question is about, kept with it so the answer reaches that job whatever is selected by then
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    spec: String,
    label: String,
}

impl Target {
    fn of(j: &JobRow) -> Self {
        Self {
            spec: spec_of(j),
            label: format!("{} {}", short_id(&j.job), clean(&command_text(j), 30)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Prompt {
    Off,
    Input(Target, Line),
    Signal(Target),
    Kill(Target),
    Forget(Target),
}

impl Prompt {
    fn target(&self) -> Option<&Target> {
        match self {
            Prompt::Off => None,
            Prompt::Input(t, _) | Prompt::Signal(t) | Prompt::Kill(t) | Prompt::Forget(t) => {
                Some(t)
            }
        }
    }
}

// what a thread of the page brings back
enum Done {
    // the lines the session answered a poll of one job's output with
    // with the generation of the tail that asked, so a reply for a tail since replaced is dropped
    Tail(u64, String, Result<Vec<Value>, Failure>),
    // what an action did, in words
    Act(Result<String, Failure>),
}

pub struct JobsView {
    nav: ListNav,
    pane: Pane,
    wire: Option<Arc<dyn Wire>>,
    tail: Option<Tail>,
    // counts the tails made, to tell a reply for the current one from an older one's
    generation: u64,
    // lines scrolled back from the newest; 0 follows the output
    back: usize,
    asking: bool,
    next_poll: Instant,
    // answers in a row that changed nothing
    idle: u32,
    work: Runner<Done>,
    // actions in flight
    acting: usize,
    prompt: Prompt,
    keys: Vec<String>,
    table_h: usize,
    out_h: usize,
    parts: Vec<Rect>,
}

// the jobs to list: running ones first, each group newest first
fn listing(f: &Fleet) -> Vec<&JobRow> {
    let mut v: Vec<&JobRow> = f.here.iter().chain(&f.there).collect();
    v.sort_by_key(|j| {
        (
            !live(j),
            std::cmp::Reverse(j.created_ms),
            j.machine.clone(),
            j.job.clone(),
        )
    });
    v
}

fn spec_of(j: &JobRow) -> String {
    console::job_spec(&j.machine, &j.job)
}

fn failed(f: &Failure) -> String {
    clean(&f.message, 200)
}

impl JobsView {
    pub fn new(now: Instant) -> Self {
        Self {
            nav: ListNav::new(now),
            pane: Pane::Jobs,
            wire: None,
            tail: None,
            generation: 0,
            back: 0,
            asking: false,
            next_poll: now,
            idle: 0,
            work: Runner::new(),
            acting: 0,
            prompt: Prompt::Off,
            keys: Vec::new(),
            table_h: 8,
            out_h: 8,
            parts: Vec::new(),
        }
    }

    // the session the actions go to, for tests
    pub fn with_wire(wire: Arc<dyn Wire>, now: Instant) -> Self {
        let mut v = Self::new(now);
        v.wire = Some(wire);
        v
    }

    fn wire(&mut self, ui: &Ui) -> Option<Arc<dyn Wire>> {
        if self.wire.is_none() {
            let root = ui
                .snap
                .and_then(|s| s.root.clone().or_else(|| s.mount.clone()))?;
            self.wire = Some(Arc::new(Session::new(root)));
        }
        self.wire.clone()
    }

    fn selected<'a>(&self, rows: &[&'a JobRow]) -> Option<&'a JobRow> {
        rows.get(self.nav.sel).copied()
    }

    // keeps the selection on its job while jobs come and go, and follows the output of whichever is selected
    fn sync(&mut self, f: &Fleet, ui: &Ui) {
        let rows = listing(f);
        let keys: Vec<String> = rows.iter().map(|j| spec_of(j)).collect();
        if keys != self.keys {
            self.nav.restore(&keys, self.table_h, ui.now, ui.motion);
            self.keys = keys;
        }
        if self
            .prompt
            .target()
            .is_some_and(|t| !self.keys.contains(&t.spec))
        {
            self.prompt = Prompt::Off;
        }
        let want = self.selected(&rows).map(spec_of);
        if self.tail.as_ref().map(|t| &t.spec) != want.as_ref() {
            self.restart(want, ui);
        }
    }

    // a fresh tail, or none; replies still on their way for the one before are not its own
    fn restart(&mut self, spec: Option<String>, ui: &Ui) {
        self.generation += 1;
        self.tail = spec.map(Tail::new);
        self.back = 0;
        self.poll_now(ui);
    }

    fn poll_now(&mut self, ui: &Ui) {
        self.idle = 0;
        self.next_poll = ui.now;
    }

    fn poll_wait(&self) -> Duration {
        POLL.saturating_mul(1 << self.idle.min(4))
            .min(POLL_IDLE_MAX)
    }

    // takes what the threads finished and starts the next poll when it is due; true when something shown changed
    fn pump(&mut self, ui: &Ui, fx: &mut Fx) -> bool {
        let mut changed = false;
        for d in self.work.take() {
            match d {
                Done::Tail(generation, spec, r) => {
                    self.asking = false;
                    let current = generation == self.generation;
                    let mut fresh = false;
                    if let Some(t) = self.tail.as_mut().filter(|t| current && t.spec == spec) {
                        fresh = match r {
                            Ok(lines) => t.apply(&lines),
                            Err(e) => t.failed(e),
                        };
                    }
                    changed |= fresh;
                    self.idle = if fresh {
                        0
                    } else {
                        self.idle.saturating_add(1)
                    };
                    self.next_poll = ui.now + self.poll_wait();
                }
                Done::Act(r) => {
                    self.acting = self.acting.saturating_sub(1);
                    self.poll_now(ui);
                    fx.toast(match r {
                        Ok(m) => Toast::Ok(m),
                        Err(e) => Toast::Err(failed(&e)),
                    });
                    changed = true;
                }
            }
        }
        if !self.asking && ui.now >= self.next_poll && self.tail.as_ref().is_some_and(|t| !t.done())
        {
            changed |= self.poll(ui, fx);
        }
        changed
    }

    fn poll(&mut self, ui: &Ui, fx: &mut Fx) -> bool {
        let (Some(w), Some(t)) = (self.wire(ui), self.tail.as_ref()) else {
            return false;
        };
        let (spec, req, generation) = (t.spec.clone(), t.request(), self.generation);
        let ok = self.work.spawn(move || {
            let r = w
                .ask(&req, &[])
                .map_err(|e| Failure::new("offline", format!("the session did not answer: {e}")));
            Done::Tail(generation, spec, r)
        });
        match ok {
            Ok(()) => {
                self.asking = true;
                false
            }
            Err(e) => {
                self.next_poll = ui.now + POLL;
                fx.toast(Toast::Err(format!("cannot read the job's output: {e}")));
                true
            }
        }
    }

    // runs an action on its own thread; its words come back as a toast
    fn act(
        &mut self,
        ui: &Ui,
        fx: &mut Fx,
        run: impl FnOnce(&dyn Wire) -> Result<String, Failure> + Send + 'static,
    ) {
        let Some(w) = self.wire(ui) else {
            fx.toast(Toast::Err("no session of this process to ask".into()));
            return;
        };
        match self.work.spawn(move || Done::Act(run(&*w))) {
            Ok(()) => self.acting += 1,
            Err(e) => fx.toast(Toast::Err(format!("cannot start the action: {e}"))),
        }
    }

    fn on_prompt(&mut self, k: KeyEvent, ui: &Ui, fx: &mut Fx) -> bool {
        if k.kind == KeyEventKind::Repeat && !matches!(self.prompt, Prompt::Input(..)) {
            return false;
        }
        let prompt = std::mem::replace(&mut self.prompt, Prompt::Off);
        match prompt {
            Prompt::Off => false,
            Prompt::Input(t, mut l) => match l.key(k) {
                Typed::Edited(changed) => {
                    self.prompt = Prompt::Input(t, l);
                    changed
                }
                Typed::Cancel => true,
                Typed::Submit(text) => {
                    let mut bytes = text.into_bytes();
                    bytes.push(b'\n');
                    let n = bytes.len();
                    self.act(ui, fx, move |w| {
                        console::input(w, &t.spec, &bytes, false)
                            .map(|()| format!("sent {n} bytes"))
                    });
                    true
                }
            },
            Prompt::Signal(t) => match k.code {
                KeyCode::Esc => true,
                KeyCode::Char(c) => match SIGNALS.iter().find(|(key, _)| *key == c) {
                    Some((_, name)) => {
                        let name: &'static str = name;
                        self.act(ui, fx, move |w| {
                            console::signal(w, &t.spec, name).map(|()| format!("sent {name}"))
                        });
                        true
                    }
                    None => {
                        self.prompt = Prompt::Signal(t);
                        false
                    }
                },
                _ => {
                    self.prompt = Prompt::Signal(t);
                    false
                }
            },
            Prompt::Kill(t) => match k.code {
                KeyCode::Char('y' | 'Y') => {
                    self.act(ui, fx, move |w| {
                        console::kill(w, &t.spec).map(|x| format!("ended: {}", x.reason))
                    });
                    true
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => true,
                _ => {
                    self.prompt = Prompt::Kill(t);
                    false
                }
            },
            Prompt::Forget(t) => match k.code {
                KeyCode::Char('y' | 'Y') => {
                    self.act(ui, fx, move |w| {
                        console::forget(w, &t.spec).map(|()| "forgotten".to_owned())
                    });
                    true
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => true,
                _ => {
                    self.prompt = Prompt::Forget(t);
                    false
                }
            },
        }
    }

    fn step(&mut self, d: isize, len: usize, ui: &Ui) {
        self.nav.step(d, len, self.table_h, ui.now, ui.motion);
        self.nav.remember(&self.keys);
    }

    fn on_key(&mut self, k: KeyEvent, f: &Fleet, ui: &Ui, fx: &mut Fx) -> bool {
        if k.kind == KeyEventKind::Release {
            return false;
        }
        self.sync(f, ui);
        let rows = listing(f);
        if self.prompt != Prompt::Off {
            return self.on_prompt(k, ui, fx);
        }
        let Some(job) = self.selected(&rows).cloned() else {
            return false;
        };
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let len = rows.len();
        let page = self.out_h.saturating_sub(1).max(1);
        let held = k.kind == KeyEventKind::Repeat;
        match (self.pane, k.code) {
            (Pane::Output, KeyCode::Up | KeyCode::Char('k')) => {
                self.back = self.back.saturating_add(1).min(self.most_back())
            }
            (Pane::Output, KeyCode::Down | KeyCode::Char('j')) => {
                self.back = self.back.saturating_sub(1)
            }
            (Pane::Output, KeyCode::PageUp) => {
                self.back = self.back.saturating_add(page).min(self.most_back())
            }
            (Pane::Output, KeyCode::PageDown) => self.back = self.back.saturating_sub(page),
            (Pane::Output, KeyCode::Home | KeyCode::Char('g')) => self.back = self.most_back(),
            (Pane::Output, KeyCode::End | KeyCode::Char('G')) => self.back = 0,
            (Pane::Jobs, KeyCode::Up | KeyCode::Char('k')) => self.step(-1, len, ui),
            (Pane::Jobs, KeyCode::Down | KeyCode::Char('j')) => self.step(1, len, ui),
            (Pane::Jobs, KeyCode::PageUp) => self.step(-(self.table_h as isize), len, ui),
            (Pane::Jobs, KeyCode::PageDown) => self.step(self.table_h as isize, len, ui),
            (Pane::Jobs, KeyCode::Home) => self.step(-(len as isize), len, ui),
            (Pane::Jobs, KeyCode::End) => self.step(len as isize, len, ui),
            _ if held => return false,
            (_, KeyCode::Tab | KeyCode::Enter) => {
                self.pane = if self.pane == Pane::Jobs {
                    Pane::Output
                } else {
                    Pane::Jobs
                };
            }
            (_, KeyCode::Char('i')) if live(&job) => {
                self.prompt = Prompt::Input(Target::of(&job), Line::default())
            }
            (_, KeyCode::Char('E')) if live(&job) => {
                let spec = spec_of(&job);
                self.act(ui, fx, move |w| {
                    console::input(w, &spec, &[], true).map(|()| "input closed".to_owned())
                });
            }
            (_, KeyCode::Char('i' | 'E' | 's' | 'x')) if !live(&job) => {
                fx.toast(Toast::Warn("the job has ended".into()));
            }
            (_, KeyCode::Char('s')) => self.prompt = Prompt::Signal(Target::of(&job)),
            (_, KeyCode::Char('x')) => self.prompt = Prompt::Kill(Target::of(&job)),
            (_, KeyCode::Char('D')) if !live(&job) => {
                self.prompt = Prompt::Forget(Target::of(&job))
            }
            (_, KeyCode::Char('D')) => fx.toast(Toast::Warn(
                "a running job cannot be forgotten; kill it first".into(),
            )),
            (_, KeyCode::Char('r' | 'R')) => {
                self.restart(Some(spec_of(&job)), ui);
            }
            _ => return false,
        }
        self.sync(f, ui);
        true
    }

    fn most_back(&self) -> usize {
        self.tail
            .as_ref()
            .map_or(0, |t| t.rows().count().saturating_sub(self.out_h))
    }

    fn on_mouse(&mut self, kind: MouseEventKind, hit: Option<HitId>, f: &Fleet, ui: &Ui) -> bool {
        let len = listing(f).len();
        match (kind, hit) {
            (
                MouseEventKind::Down(MouseButton::Left),
                Some(HitId::Row {
                    list: JOB_LIST,
                    index,
                }),
            ) => {
                self.pane = Pane::Jobs;
                self.nav.set(index, len, self.table_h, ui.now, ui.motion);
                self.nav.remember(&self.keys);
                true
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Scroll(OUTPUT))) => {
                self.pane = Pane::Output;
                true
            }
            (
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown,
                Some(HitId::Scroll(OUTPUT)),
            ) => {
                self.back = if kind == MouseEventKind::ScrollUp {
                    (self.back + 3).min(self.most_back())
                } else {
                    self.back.saturating_sub(3)
                };
                true
            }
            (
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown,
                Some(HitId::Row { list: JOB_LIST, .. }),
            ) => {
                self.step(
                    if kind == MouseEventKind::ScrollDown {
                        1
                    } else {
                        -1
                    },
                    len,
                    ui,
                );
                true
            }
            _ => false,
        }
    }

    fn draw_jobs(&mut self, buf: &mut Buffer, area: Rect, f: &Fleet, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let rows = listing(f);
        let running = rows.iter().filter(|j| live(j)).count();
        let focused = ui.focused && self.pane == Pane::Jobs && self.prompt == Prompt::Off;
        let inner = Panel::new("Jobs")
            .count(rows.len())
            .meta(&format!("{running} running"))
            .focused(focused)
            .draw(buf, area, t);
        if inner.height < 2 {
            return;
        }
        self.table_h = usize::from(inner.height - 1);
        self.nav.refit(rows.len(), self.table_h, ui.now, ui.motion);
        if rows.is_empty() {
            empty(
                buf,
                inner,
                "no jobs",
                "`proj exec` starts one on a machine of the project; it shows here",
                t,
            );
            return;
        }
        let cols = [
            Col::fixed("ID", 8, 3),
            Col::fixed("MACHINE", 12, 2),
            Col::flex("COMMAND", 14),
            Col::fixed("STATE", 9, 0),
            Col::fixed("AGE", 4, 1),
            Col::fixed("EXIT", 6, 0),
        ];
        let body: Vec<Vec<Txt>> = rows
            .iter()
            .map(|j| {
                let state = match (j.state.as_str(), j.code) {
                    ("running", _) => t.ok,
                    ("pending", _) => t.warn,
                    (_, Some(0)) => t.dim,
                    _ => t.err,
                };
                vec![
                    Txt::new(short_id(&j.job), t.dim),
                    Txt::new(clean(&j.name, 24), t.text),
                    Txt::new(clean(&command_text(j), 200), t.text),
                    Txt::new(state_word(j), state),
                    Txt::new(age(j.created_ms, ui.wall_ms), t.dim),
                    Txt::new(exit_word(j), t.dim),
                ]
            })
            .collect();
        let n = table(
            buf,
            inner,
            &cols,
            &body,
            TableView {
                top: self.nav.top,
                bar_row: Some(self.nav.bar(ui.now)),
                focused,
            },
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: JOB_LIST,
                    index: self.nav.top + i,
                },
            );
        }
    }

    fn draw_output(&mut self, buf: &mut Buffer, area: Rect, f: &Fleet, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let rows = listing(f);
        let job = self.selected(&rows);
        let busy = self.prompt != Prompt::Off;
        let meta = job
            .map(|j| format!("{} · {}", short_id(&j.job), state_word(j)))
            .unwrap_or_default();
        let inner = Panel::new("Output")
            .meta(&meta)
            .focused(ui.focused && (self.pane == Pane::Output || busy))
            .draw(buf, area, t);
        if inner.height == 0 {
            return;
        }
        map.push(area, HitId::Scroll(OUTPUT));
        let (Some(job), Some(tail)) = (job, self.tail.as_ref()) else {
            empty(buf, inner, "select a job to read its output", "", t);
            return;
        };
        let w = usize::from(inner.width);
        let by = who(f, &job.caller);
        let head = format!(
            "{} · by {} on {}",
            clean(&command_text(job), 200),
            clean(&by, 24),
            clean(&job.name, 24)
        );
        put(
            buf,
            inner.x,
            inner.y,
            &ellipsize(&head, w),
            inner.right(),
            t.dim,
        );
        let prompt_rows = u16::from(busy);
        let foot = tail_foot(tail);
        let foot_rows = u16::from(foot.is_some());
        let body_h = inner.height.saturating_sub(1 + prompt_rows + foot_rows);
        self.out_h = usize::from(body_h).max(1);
        let lines: Vec<&str> = tail.rows().collect();
        let end = lines
            .len()
            .saturating_sub(self.back.min(lines.len().saturating_sub(self.out_h)));
        let start = end.saturating_sub(usize::from(body_h));
        for (i, l) in lines[start..end].iter().enumerate() {
            put(
                buf,
                inner.x,
                inner.y + 1 + i as u16,
                &ellipsize(&clean_line(l), w),
                inner.right(),
                t.text,
            );
        }
        if lines.is_empty() && body_h > 0 {
            let text = if tail.done() {
                "no output"
            } else {
                "waiting for output"
            };
            put(buf, inner.x, inner.y + 1, text, inner.right(), t.faint);
        }
        if let Some((text, bad)) = foot {
            let y = inner.y + 1 + body_h;
            put(
                buf,
                inner.x,
                y,
                &ellipsize(&text, w),
                inner.right(),
                if bad { t.err } else { t.dim },
            );
        }
        if busy {
            let y = inner.bottom() - 1;
            let cursor = glyphs(t).bar_lead;
            let text = match &self.prompt {
                Prompt::Off => String::new(),
                Prompt::Input(t, l) => format!("send to {}: {}{cursor}", t.label, l.text),
                Prompt::Signal(t) => format!(
                    "signal {}: i int · t term · h hup · q quit · 1 usr1 · 2 usr2 · k kill · esc",
                    t.label
                ),
                Prompt::Kill(t) => format!("kill {}? y / n", t.label),
                Prompt::Forget(t) => format!("forget {} and its output? y / n", t.label),
            };
            let n = text.chars().count();
            let shown: String = text.chars().skip(n.saturating_sub(w)).collect();
            put(buf, inner.x, y, &shown, inner.right(), t.key);
        }
    }
}

// the line under the output: how the job ended, what the output lost, or why it cannot be read
fn tail_foot(t: &Tail) -> Option<(String, bool)> {
    if let Some(e) = &t.error {
        return Some((
            format!("cannot read the output: {}", clean(&e.message, 120)),
            true,
        ));
    }
    if let Some(x) = &t.exit {
        let how = match (x.code, x.signal) {
            (Some(c), _) => format!("exit {c}"),
            (None, Some(s)) => format!("signal {s}"),
            (None, None) => x.reason.clone(),
        };
        let lost = if t.dropped > 0 {
            format!(
                " · {} lost to the output limit",
                crate::tui::view::fmt_bytes(t.dropped)
            )
        } else {
            String::new()
        };
        return Some((
            format!(
                "ended: {how} ({}) after {}s{lost}",
                x.reason,
                x.elapsed_ms / 1000
            ),
            x.code != Some(0),
        ));
    }
    (t.dropped > 0).then(|| {
        (
            format!(
                "{} lost to the output limit",
                crate::tui::view::fmt_bytes(t.dropped)
            ),
            false,
        )
    })
}

// a tab is spaces on screen, so a line's columns stay where the cells are
fn clean_line(l: &str) -> String {
    l.replace('\t', "    ")
}

impl View for JobsView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        let Some(f) = remote::fleet(ui) else {
            self.prompt = Prompt::Off;
            return false;
        };
        match msg {
            Msg::Shown => {
                self.sync(f, ui);
                self.poll_now(ui);
                self.pump(ui, fx);
                true
            }
            Msg::Focus(on) => *on,
            Msg::Tick => {
                self.sync(f, ui);
                self.pump(ui, fx)
            }
            Msg::Key(k) => self.on_key(*k, f, ui, fx) | self.pump(ui, fx),
            Msg::Paste(text) => match &mut self.prompt {
                Prompt::Input(_, l) => l.paste(text),
                _ => false,
            },
            Msg::Mouse(m, hit) => self.on_mouse(m.kind, *hit, f, ui),
            _ => false,
        }
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let mut map = HitMap::default();
        self.parts.clear();
        let buf = f.buffer_mut();
        let Some(fl) = remote::fleet(ui) else {
            let inner = Panel::new("Jobs").draw(buf, area, &ui.theme);
            empty(
                buf,
                inner,
                remote::no_fleet(ui),
                remote::no_fleet_hint(ui),
                &ui.theme,
            );
            map.part(area);
            return map;
        };
        self.sync(fl, ui);
        if area.height < TABLE_MIN_H + OUTPUT_MIN_H {
            self.draw_jobs(buf, area, fl, ui, &mut map);
            self.parts.push(area);
        } else {
            let r = crate::tui::ds::panel::rows(area, &[(TABLE_MIN_H, 2), (OUTPUT_MIN_H, 3)]);
            self.draw_jobs(buf, r[0], fl, ui, &mut map);
            self.draw_output(buf, r[1], fl, ui, &mut map);
            self.parts = r;
        }
        for r in &self.parts {
            map.part(*r);
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused || remote::fleet(ui).is_none() {
            return None;
        }
        if self.asking || self.acting > 0 {
            return Some(ui.now + SETTLE);
        }
        let polling = self.tail.as_ref().is_some_and(|t| !t.done());
        let glide = (self.nav.moving(ui.now)).then(|| ui.now + FRAME);
        let poll = polling.then(|| self.next_poll.max(ui.now + SETTLE));
        [glide, poll].into_iter().flatten().min()
    }

    fn hint(&self, ui: &Ui) -> Hint {
        // a question about a job that is no longer listed is gone, and takes no keys
        let fleet = remote::fleet(ui);
        let asked = self.prompt.target().is_some_and(|t| {
            fleet.is_some_and(|f| listing(f).iter().any(|j| spec_of(j) == t.spec))
        });
        let off = Prompt::Off;
        let prompt = if asked { &self.prompt } else { &off };
        let keys = match (prompt, fleet.is_some()) {
            (Prompt::Input(..), _) => vec![("enter", "send"), ("esc", "cancel")],
            (Prompt::Signal(_), _) => vec![
                ("i", "int"),
                ("t", "term"),
                ("k", "kill"),
                ("esc", "cancel"),
            ],
            (Prompt::Kill(_) | Prompt::Forget(_), _) => vec![("y", "yes"), ("n", "no")],
            (Prompt::Off, false) => vec![],
            (Prompt::Off, true) => match self.pane {
                Pane::Jobs => vec![
                    ("i", "input"),
                    ("s", "signal"),
                    ("x", "kill"),
                    ("D", "forget"),
                    ("tab", "output"),
                ],
                Pane::Output => vec![("up", "scroll"), ("end", "follow"), ("tab", "jobs")],
            },
        };
        Hint {
            keys,
            mouse: true,
            captures_text: matches!(prompt, Prompt::Input(..)),
            busy: self.acting > 0,
        }
    }

    fn status(&self, ui: &Ui, _up: Option<Duration>) -> HeaderStatus {
        let mut s = HeaderStatus::default();
        let Some(f) = remote::fleet(ui) else {
            return s;
        };
        let all = listing(f);
        s.left = Some((
            format!(
                "{} {}",
                all.len(),
                if all.len() == 1 { "job" } else { "jobs" }
            ),
            Tone::Dim,
        ));
        let running = all.iter().filter(|j| live(j)).count();
        if running > 0 {
            s.top
                .push(Seg::kv("running", Tone::Accent, running.to_string()));
        }
        if !f.notes.is_empty() {
            s.top
                .push(Seg::kv("not asked", Tone::Warn, f.notes.len().to_string()));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{
        UiSnapshot,
        app::msg::{Effect, Toast},
        views::remote::fixture::*,
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ratatui::crossterm::event::{KeyEventKind, MouseEvent};
    use serde_json::json;
    use std::{
        collections::{HashMap, VecDeque},
        io,
        sync::Mutex,
    };

    const NOW_MS: u64 = 2_000_000_000_000;

    // answers each op the way the session would, and remembers what it was asked
    struct Fake {
        asked: Mutex<Vec<(Value, Vec<Value>)>>,
        logs: Mutex<HashMap<String, VecDeque<Vec<Value>>>>,
        // the op that is answered with an error line, and the one that fails to connect
        refuse: Mutex<Option<&'static str>>,
        down: Mutex<bool>,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                asked: Mutex::new(Vec::new()),
                logs: Mutex::new(HashMap::new()),
                refuse: Mutex::new(None),
                down: Mutex::new(false),
            })
        }

        // what the session answers the next polls of one job's output with, in order
        fn script(&self, job: &str, answers: Vec<Vec<Value>>) {
            self.logs
                .lock()
                .unwrap()
                .entry(job.to_owned())
                .or_default()
                .extend(answers);
        }

        fn ops(&self) -> Vec<String> {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .map(|(r, _)| r["op"].as_str().unwrap_or("").to_owned())
                .collect()
        }

        fn last(&self, op: &str) -> Option<(Value, Vec<Value>)> {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(r, _)| r["op"] == op)
                .cloned()
        }
    }

    impl Wire for Fake {
        fn ask(&self, req: &Value, follow: &[Value]) -> io::Result<Vec<Value>> {
            self.asked
                .lock()
                .unwrap()
                .push((req.clone(), follow.to_vec()));
            if *self.down.lock().unwrap() {
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"));
            }
            let op = req["op"].as_str().unwrap_or("");
            if *self.refuse.lock().unwrap() == Some(op) {
                return Ok(vec![
                    json!({"t": "error", "code": "not_found", "message": "no job matches"}),
                ]);
            }
            Ok(match op {
                "jobs.logs" => self
                    .logs
                    .lock()
                    .unwrap()
                    .get_mut(req["job"].as_str().unwrap_or(""))
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| {
                        vec![json!({"t": "job", "machine": "m1", "job": "x", "state": "running"})]
                    }),
                "jobs.kill" => vec![
                    json!({"t": "job", "machine": "m1", "job": "x", "state": "running"}),
                    json!({"t": "exit", "code": null, "signal": 15, "reason": "killed", "elapsed_ms": 70}),
                ],
                _ => vec![json!({"t": "result", "data": {}})],
            })
        }
    }

    fn out(off: u64, text: &str) -> Value {
        json!({"t": "out", "stream": "out", "off": off, "text": text})
    }

    fn exit() -> Value {
        json!({"t": "exit", "code": 0, "signal": null, "reason": "normal", "elapsed_ms": 2500})
    }

    // two machines; the newest running job is on this one, then one elsewhere, then an ended one
    fn fleet() -> Fleet {
        let me = machine(1, "laptop", true, true);
        let mut a = job(
            "m1",
            "laptop",
            "a1b2c3d4e5f60718",
            "sleep 30",
            "running",
            NOW_MS - 5_000,
        );
        a.caller = me.fpr.clone();
        let mut b = job(
            "m2",
            "ipad",
            "b2c3d4e5f6071829",
            "make test",
            "running",
            NOW_MS - 90_000,
        );
        b.caller = me.fpr.clone();
        let mut c = job(
            "m1",
            "laptop",
            "c3d4e5f607182930",
            "ls -l",
            "exited",
            NOW_MS - 400_000,
        );
        c.caller = machine(2, "ipad", false, true).fpr;
        Fleet {
            machines: vec![me, machine(2, "ipad", false, true)],
            here: vec![c, a],
            there: vec![b],
            ..Fleet::default()
        }
    }

    fn area() -> Rect {
        Rect::new(0, 0, 120, 36)
    }

    fn toasts(fx: &Fx) -> Vec<String> {
        fx.list
            .iter()
            .filter_map(|e| match e {
                Effect::Toast(Toast::Ok(m)) => Some(format!("ok: {m}")),
                Effect::Toast(Toast::Warn(m)) => Some(format!("warn: {m}")),
                Effect::Toast(Toast::Err(m)) => Some(format!("err: {m}")),
                _ => None,
            })
            .collect()
    }

    // ticks the page with a clock that moves by `POLL` each time, until `done` holds; the toasts it saw
    fn settle(
        v: &mut JobsView,
        e: &Env,
        snap: &UiSnapshot,
        clock: &mut Instant,
        done: impl Fn(&JobsView) -> bool,
    ) -> Vec<String> {
        let mut seen = Vec::new();
        for _ in 0..400 {
            if done(v) {
                return seen;
            }
            *clock += POLL + SETTLE;
            let u = ui_at(e, Some(snap), area(), *clock);
            let (_, fx) = send(v, &u, Msg::Tick);
            seen.extend(toasts(&fx));
            std::thread::sleep(Duration::from_millis(3));
        }
        panic!(
            "the page never settled; asked {:?}",
            v.tail.as_ref().map(|t| t.spec.clone())
        );
    }

    fn rows_of(s: &str) -> Vec<String> {
        s.lines().map(str::to_owned).collect()
    }

    fn line_with(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is not on the page:\n{}", rows.join("\n")))
    }

    #[test]
    fn jobs_are_listed_running_first_newest_first_with_id_machine_command_state_age_and_exit() {
        let e = env();
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = JobsView::with_wire(Fake::new(), e.epoch);
        let rows = rows_of(&text(&render(&mut v, &u, 120, 36)));
        for head in ["ID", "MACHINE", "COMMAND", "STATE", "AGE", "EXIT"] {
            assert!(
                rows[1].contains(head),
                "{head} heads a column: {:?}",
                rows[1]
            );
        }
        let (sleep, make, ls) = (
            line_with(&rows, "sleep 30"),
            line_with(&rows, "make test"),
            line_with(&rows, "ls -l"),
        );
        assert!(
            sleep < make && make < ls,
            "running newest first, then the ended one:\n{}",
            rows.join("\n")
        );
        assert!(
            rows[sleep].contains("a1b2c3d4")
                && rows[sleep].contains("laptop")
                && rows[sleep].contains("running")
                && rows[sleep].contains("5s"),
            "{}",
            rows[sleep]
        );
        assert!(
            rows[make].contains("ipad") && rows[make].contains("1m"),
            "{}",
            rows[make]
        );
        assert!(
            rows[ls].contains("exited")
                && rows[ls].contains("6m")
                && rows[ls].trim_end_matches(['│', ' ']).ends_with('0'),
            "{}",
            rows[ls]
        );
        assert!(
            rows[0].contains("Jobs 3") && rows[0].contains("2 running"),
            "{}",
            rows[0]
        );
    }

    #[test]
    fn the_selected_jobs_output_is_asked_for_shown_and_then_asked_from_where_it_ended() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        w.script(
            "m1:a1b2c3d4e5f60718",
            vec![
                vec![
                    json!({"t": "job", "machine": "m1", "job": "x", "state": "running"}),
                    out(40, "compiling\nlinking\n"),
                ],
                vec![
                    json!({"t": "job", "machine": "m1", "job": "x", "state": "running"}),
                    out(58, "done\n"),
                ],
            ],
        );
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, Msg::Shown);
        settle(&mut v, &e, &snap, &mut clock, |v| {
            v.tail.as_ref().is_some_and(|t| t.rows().count() >= 3)
        });
        let first = w.asked.lock().unwrap()[0].0.clone();
        assert_eq!(
            first,
            json!({"op": "jobs.logs", "job": "m1:a1b2c3d4e5f60718", "tail": console::TAIL_FIRST})
        );
        let u = ui_at(&e, Some(&snap), area(), clock);
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(
            s.contains("compiling") && s.contains("linking") && s.contains("done"),
            "{s}"
        );
        assert!(
            s.contains("sleep 30 · by laptop on laptop"),
            "the output says whose job it is:\n{s}"
        );
        let second = w.asked.lock().unwrap()[1].0.clone();
        assert_eq!(
            second,
            json!({"op": "jobs.logs", "job": "m1:a1b2c3d4e5f60718", "from": 58})
        );
    }

    #[test]
    fn a_quiet_jobs_output_is_asked_for_less_often_until_it_speaks() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        send(&mut v, &ui_at(&e, Some(&snap), area(), clock), Msg::Shown);
        let spec = v.tail.as_ref().map(|t| t.spec.clone()).unwrap();
        settle(&mut v, &e, &snap, &mut clock, |v| v.idle >= 5);
        assert_eq!(v.poll_wait(), POLL_IDLE_MAX);
        let u = ui_at(&e, Some(&snap), area(), clock);
        assert_eq!(v.deadline(&u), Some(clock + POLL_IDLE_MAX));
        w.script(&spec, vec![vec![out(0, "woke\n")]]);
        settle(&mut v, &e, &snap, &mut clock, |v| v.idle == 0);
        assert_eq!(v.poll_wait(), POLL);
        assert!(
            v.tail
                .as_ref()
                .is_some_and(|t| t.rows().any(|r| r == "woke"))
        );
    }

    #[test]
    fn an_ended_job_is_read_once_and_then_left_alone() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        w.script(
            "m1:c3d4e5f607182930",
            vec![vec![
                json!({"t": "job", "machine": "m1", "job": "x", "state": "exited"}),
                out(0, "total 0\n"),
                exit(),
            ]],
        );
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, Msg::Shown);
        send(&mut v, &u, press(KeyCode::Down));
        send(&mut v, &u, press(KeyCode::Down));
        assert_eq!(
            v.tail.as_ref().map(|t| t.spec.as_str()),
            Some("m1:c3d4e5f607182930")
        );
        settle(&mut v, &e, &snap, &mut clock, |v| {
            v.tail.as_ref().is_some_and(Tail::done)
        });
        let asked = w.asked.lock().unwrap().len();
        for _ in 0..5 {
            clock += POLL * 2;
            send(&mut v, &ui_at(&e, Some(&snap), area(), clock), Msg::Tick);
        }
        assert_eq!(
            w.asked.lock().unwrap().len(),
            asked,
            "nothing is asked once the job's end was read"
        );
        let u = ui_at(&e, Some(&snap), area(), clock);
        assert_eq!(v.deadline(&u), None, "the page sleeps");
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(
            s.contains("total 0") && s.contains("ended: exit 0 (normal) after 2s"),
            "{s}"
        );
    }

    #[test]
    fn moving_the_selection_follows_the_other_jobs_output_and_drops_a_late_answer() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        w.script(
            "m1:a1b2c3d4e5f60718",
            vec![vec![out(0, "from the first\n")]],
        );
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, Msg::Shown);
        send(&mut v, &u, ch('j'));
        assert_eq!(
            v.tail.as_ref().map(|t| t.spec.as_str()),
            Some("m2:b2c3d4e5f6071829")
        );
        settle(&mut v, &e, &snap, &mut clock, |v| v.work_idle());
        let s = text(&render(
            &mut v,
            &ui_at(&e, Some(&snap), area(), clock),
            120,
            36,
        ));
        assert!(
            !s.contains("from the first"),
            "an answer for a job that is no longer selected is dropped:\n{s}"
        );
        assert!(w.asked.lock().unwrap().iter().all(|(r, _)| r["job"] != "x"));
    }

    #[test]
    fn a_line_of_input_goes_to_the_running_job_with_its_newline() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, ch('i'));
        assert!(v.hint(&u).captures_text, "typing owns the keys");
        for c in "yes please".chars() {
            send(&mut v, &u, ch(c));
        }
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(s.contains("send to a1b2c3d4 sleep 30: yes please"), "{s}");
        let mut seen = toasts(&send(&mut v, &u, press(KeyCode::Enter)).1);
        seen.extend(settle(&mut v, &e, &snap, &mut clock, |v| {
            v.acting == 0 && w.last("jobs.input").is_some()
        }));
        let (req, follow) = w.last("jobs.input").unwrap();
        assert_eq!(
            req,
            json!({"op": "jobs.input", "job": "m1:a1b2c3d4e5f60718", "eof": false})
        );
        assert_eq!(
            follow,
            vec![json!({"input": STANDARD.encode(b"yes please\n")})]
        );
        assert!(seen.contains(&"ok: sent 11 bytes".to_owned()), "{seen:?}");
        send(&mut v, &u, ch('E'));
        settle(&mut v, &e, &snap, &mut clock, |v| v.acting == 0);
        let (req, follow) = w.last("jobs.input").unwrap();
        assert_eq!(
            (req["eof"].clone(), follow),
            (json!(true), vec![json!({"input": ""})])
        );
    }

    #[test]
    fn an_ended_job_takes_no_input_signal_or_kill() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let u = ui_at(&e, Some(&snap), area(), e.epoch);
        send(&mut v, &u, press(KeyCode::End));
        for k in ['i', 'E', 's', 'x'] {
            let (_, fx) = send(&mut v, &u, ch(k));
            assert_eq!(toasts(&fx), ["warn: the job has ended"], "{k}");
            assert_eq!(v.prompt, Prompt::Off);
        }
        assert!(w.ops().iter().all(|o| o == "jobs.logs"), "{:?}", w.ops());
    }

    #[test]
    fn a_signal_is_picked_with_one_key_and_sent_as_its_name() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, ch('s'));
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(s.contains("signal a1b2c3d4 sleep 30: i int"), "{s}");
        send(&mut v, &u, ch('z'));
        assert!(
            matches!(v.prompt, Prompt::Signal(_)),
            "an unknown key keeps the question"
        );
        send(&mut v, &u, key_of(KeyCode::Char('t'), KeyEventKind::Repeat));
        assert!(
            matches!(v.prompt, Prompt::Signal(_)),
            "a held key answers nothing"
        );
        assert!(w.last("jobs.signal").is_none());
        let mut seen = toasts(&send(&mut v, &u, ch('t')).1);
        seen.extend(settle(&mut v, &e, &snap, &mut clock, |v| {
            v.acting == 0 && w.last("jobs.signal").is_some()
        }));
        assert_eq!(
            w.last("jobs.signal").unwrap().0,
            json!({"op": "jobs.signal", "job": "m1:a1b2c3d4e5f60718", "signal": "TERM"})
        );
        assert!(seen.contains(&"ok: sent TERM".to_owned()), "{seen:?}");
        for (key, name) in SIGNALS {
            send(&mut v, &u, ch('s'));
            send(&mut v, &u, ch(key));
            settle(&mut v, &e, &snap, &mut clock, |v| v.acting == 0);
            assert_eq!(w.last("jobs.signal").unwrap().0["signal"], json!(name));
        }
        send(&mut v, &u, ch('s'));
        send(&mut v, &u, press(KeyCode::Esc));
        assert_eq!(v.prompt, Prompt::Off);
    }

    #[test]
    fn kill_and_forget_ask_first_and_report_what_the_session_said() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, ch('x'));
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(s.contains("kill a1b2c3d4 sleep 30? y / n"), "{s}");
        send(&mut v, &u, ch('n'));
        assert!(w.last("jobs.kill").is_none());
        send(&mut v, &u, ch('x'));
        let mut seen = toasts(&send(&mut v, &u, ch('y')).1);
        seen.extend(settle(&mut v, &e, &snap, &mut clock, |v| {
            v.acting == 0 && w.last("jobs.kill").is_some()
        }));
        assert_eq!(
            w.last("jobs.kill").unwrap().0,
            json!({"op": "jobs.kill", "job": "m1:a1b2c3d4e5f60718"})
        );
        assert!(seen.contains(&"ok: ended: killed".to_owned()), "{seen:?}");

        let (_, fx) = send(&mut v, &u, ch('D'));
        assert!(toasts(&fx)[0].starts_with("warn: a running job cannot be forgotten"));
        send(&mut v, &u, press(KeyCode::End));
        send(&mut v, &u, ch('D'));
        assert!(matches!(v.prompt, Prompt::Forget(_)));
        send(&mut v, &u, ch('n'));
        assert!(w.last("jobs.forget").is_none());
        send(&mut v, &u, ch('D'));
        let mut seen = toasts(&send(&mut v, &u, ch('y')).1);
        seen.extend(settle(&mut v, &e, &snap, &mut clock, |v| {
            v.acting == 0 && w.last("jobs.forget").is_some()
        }));
        assert_eq!(
            w.last("jobs.forget").unwrap().0,
            json!({"op": "jobs.forget", "job": "m1:c3d4e5f607182930"})
        );
        assert!(seen.contains(&"ok: forgotten".to_owned()), "{seen:?}");
    }

    #[test]
    fn a_refused_action_and_an_unreachable_session_are_shown() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        *w.refuse.lock().unwrap() = Some("jobs.signal");
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, ch('s'));
        let mut seen = toasts(&send(&mut v, &u, ch('h')).1);
        seen.extend(settle(&mut v, &e, &snap, &mut clock, |v| {
            v.acting == 0 && w.last("jobs.signal").is_some()
        }));
        assert!(seen.contains(&"err: no job matches".to_owned()), "{seen:?}");

        *w.down.lock().unwrap() = true;
        send(&mut v, &u, ch('r'));
        settle(&mut v, &e, &snap, &mut clock, |v| {
            v.tail.as_ref().is_some_and(Tail::done)
        });
        let s = text(&render(
            &mut v,
            &ui_at(&e, Some(&snap), area(), clock),
            120,
            36,
        ));
        assert!(
            s.contains("cannot read the output: the session did not answer: refused"),
            "{s}"
        );
    }

    #[test]
    fn the_output_scrolls_back_and_follows_again() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let text_in: String = (0..80).map(|i| format!("line {i:02}\n")).collect();
        w.script("m1:a1b2c3d4e5f60718", vec![vec![out(0, &text_in)]]);
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, Msg::Shown);
        settle(&mut v, &e, &snap, &mut clock, |v| {
            v.tail.as_ref().is_some_and(|t| t.rows().count() >= 80)
        });
        let u = ui_at(&e, Some(&snap), area(), clock);
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(
            s.contains("line 79") && !s.contains("line 00"),
            "the newest lines show:\n{s}"
        );
        send(&mut v, &u, press(KeyCode::Tab));
        assert_eq!(v.pane, Pane::Output);
        send(&mut v, &u, press(KeyCode::Home));
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(
            s.contains("line 00") && !s.contains("line 79"),
            "the oldest lines show:\n{s}"
        );
        send(&mut v, &u, press(KeyCode::PageDown));
        send(&mut v, &u, press(KeyCode::End));
        assert_eq!(v.back, 0);
        send(&mut v, &u, press(KeyCode::Up));
        assert_eq!(v.back, 1);
        let wheel = |kind| MouseEvent {
            kind,
            column: 3,
            row: 30,
            modifiers: KeyModifiers::NONE,
        };
        send(
            &mut v,
            &u,
            Msg::Mouse(wheel(MouseEventKind::ScrollUp), Some(HitId::Scroll(OUTPUT))),
        );
        assert_eq!(v.back, 4);
        send(
            &mut v,
            &u,
            Msg::Mouse(
                wheel(MouseEventKind::ScrollDown),
                Some(HitId::Scroll(OUTPUT)),
            ),
        );
        assert_eq!(v.back, 1);
        send(&mut v, &u, press(KeyCode::Tab));
        assert_eq!(v.pane, Pane::Jobs);
    }

    #[test]
    fn a_click_selects_a_job_and_the_wheel_moves_through_them() {
        let e = env();
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = JobsView::with_wire(Fake::new(), e.epoch);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
        let mut map = HitMap::default();
        term.draw(|f| map = v.draw(f, area(), &u)).unwrap();
        let (r, id) = map
            .regions
            .iter()
            .find(|(_, id)| {
                *id == HitId::Row {
                    list: JOB_LIST,
                    index: 2,
                }
            })
            .copied()
            .expect("a row for the third job");
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        };
        send(&mut v, &u, Msg::Mouse(click, Some(id)));
        assert_eq!(v.nav.sel, 2);
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        };
        send(&mut v, &u, Msg::Mouse(wheel, Some(id)));
        assert_eq!(v.nav.sel, 1);
    }

    #[test]
    fn without_jobs_or_a_peer_node_the_page_says_so() {
        let e = env();
        let mut v = JobsView::with_wire(Fake::new(), e.epoch);
        let u = ui(&e, None, area());
        let s = text(&render(&mut v, &u, 100, 24));
        assert!(s.contains("no session on this machine"), "{s}");
        assert!(!send(&mut v, &u, ch('i')).0 && v.hint(&u).keys.is_empty());
        assert_eq!(v.deadline(&u), None);
        let snap = snapshot(Fleet::default());
        let u = ui(&e, Some(&snap), area());
        let s = text(&render(&mut v, &u, 100, 24));
        assert!(s.contains("no jobs") && s.contains("proj exec"), "{s}");
        let (changed, fx) = send(&mut v, &u, ch('x'));
        assert!(!changed && fx.list.is_empty());
    }

    #[test]
    fn the_page_fits_every_size_and_its_footer_keys_are_in_the_keymap() {
        let e = env();
        let snap = snapshot(fleet());
        let mut v = JobsView::with_wire(Fake::new(), e.epoch);
        for (w, h) in [
            (36u16, 8u16),
            (60, 12),
            (80, 24),
            (110, 24),
            (160, 40),
            (200, 60),
        ] {
            let u = ui(&e, Some(&snap), Rect::new(0, 0, w, h));
            let rows = render(&mut v, &u, w, h);
            assert!(
                rows.iter().all(|r| r.chars().count() == usize::from(w)),
                "{w}x{h}"
            );
        }
        let u = ui(&e, Some(&snap), area());
        let target = Target::of(&fleet().here[1]);
        let documented: Vec<&str> = keymap()
            .iter()
            .flat_map(|k| k.1.split(' '))
            .chain(["tab", "end", "up", "enter", "esc", "n", "y", "t", "k"])
            .collect();
        for p in [
            Prompt::Off,
            Prompt::Input(target.clone(), Line::default()),
            Prompt::Signal(target.clone()),
            Prompt::Kill(target.clone()),
        ] {
            for pane in [Pane::Jobs, Pane::Output] {
                v.prompt = p.clone();
                v.pane = pane;
                for (k, _) in v.hint(&u).keys {
                    assert!(documented.contains(&k), "{k} is documented");
                }
            }
        }
    }

    #[test]
    fn the_header_counts_jobs_and_names_the_machines_not_asked() {
        let e = env();
        let mut f = fleet();
        f.notes = vec!["m3: not paired".into()];
        let snap = snapshot(f);
        let u = ui(&e, Some(&snap), area());
        let v = JobsView::with_wire(Fake::new(), e.epoch);
        let s = v.status(&u, None);
        assert_eq!(s.left.map(|l| l.0), Some("3 jobs".to_owned()));
        let tops: Vec<String> = s
            .top
            .iter()
            .map(|t| format!("{}={}", t.key.clone().unwrap_or_default(), t.text))
            .collect();
        assert_eq!(tops, ["running=2", "not asked=1"]);
    }

    fn without(f: &Fleet, job: &str) -> Fleet {
        let mut f = f.clone();
        f.here.retain(|j| j.job != job);
        f.there.retain(|j| j.job != job);
        f
    }

    #[test]
    fn a_question_belongs_to_its_job_and_the_answer_reaches_that_job_only() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, ch('i'));
        let s = text(&render(&mut v, &u, 120, 36));
        assert!(
            s.contains("send to a1b2c3d4 sleep 30: "),
            "the question names the job:\n{s}"
        );
        // the selection moves under the open question
        v.nav.sel = 1;
        for c in "hi".chars() {
            send(&mut v, &u, ch(c));
        }
        send(&mut v, &u, press(KeyCode::Enter));
        settle(&mut v, &e, &snap, &mut clock, |v| {
            v.acting == 0 && w.last("jobs.input").is_some()
        });
        assert_eq!(
            w.last("jobs.input").unwrap().0["job"],
            json!("m1:a1b2c3d4e5f60718"),
            "the line goes to the job it was asked about"
        );
    }

    #[test]
    fn a_question_about_a_job_that_left_the_list_is_dropped_and_never_hits_another_job() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let u = ui(&e, Some(&snap), area());
        send(&mut v, &u, ch('x'));
        assert!(matches!(v.prompt, Prompt::Kill(_)));
        let gone = snapshot(without(&fleet(), "a1b2c3d4e5f60718"));
        let u = ui(&e, Some(&gone), area());
        assert!(!v.hint(&u).captures_text);
        let (_, fx) = send(&mut v, &u, ch('y'));
        assert!(v.prompt == Prompt::Off && toasts(&fx).is_empty());
        std::thread::sleep(Duration::from_millis(30));
        assert!(w.last("jobs.kill").is_none(), "{:?}", w.ops());
    }

    #[test]
    fn an_open_input_line_does_not_swallow_the_keys_when_no_job_is_left() {
        let e = env();
        let snap = snapshot(fleet());
        let mut v = JobsView::with_wire(Fake::new(), e.epoch);
        let u = ui(&e, Some(&snap), area());
        send(&mut v, &u, ch('i'));
        assert!(v.hint(&u).captures_text);
        let empty = snapshot(Fleet::default());
        let u = ui(&e, Some(&empty), area());
        assert!(!v.hint(&u).captures_text, "no text field has the cursor");
        let (changed, fx) = send(&mut v, &u, press(KeyCode::Esc));
        assert!(!changed && fx.list.is_empty(), "esc is left to the shell");
        assert_eq!(v.prompt, Prompt::Off);
        assert!(!send(&mut v, &u, ch('5')).0, "so are the digit tabs");

        let u = ui(&e, Some(&snap), area());
        send(&mut v, &u, ch('i'));
        let u = ui(&e, None, area());
        assert!(!v.hint(&u).captures_text);
        send(&mut v, &u, Msg::Tick);
        assert_eq!(
            v.prompt,
            Prompt::Off,
            "a session that is gone takes the question with it"
        );
    }

    #[test]
    fn a_reply_for_a_tail_that_was_refreshed_meanwhile_is_dropped() {
        let e = env();
        let snap = snapshot(fleet());
        let w = Fake::new();
        w.script("m1:a1b2c3d4e5f60718", vec![vec![out(500, "stale\n")]]);
        let mut v = JobsView::with_wire(w.clone(), e.epoch);
        let mut clock = e.epoch;
        let u = ui_at(&e, Some(&snap), area(), clock);
        send(&mut v, &u, Msg::Shown);
        assert!(v.asking, "a request for the first tail is out");
        send(&mut v, &u, ch('r'));
        settle(&mut v, &e, &snap, &mut clock, |v| v.work_idle());
        let t = v.tail.as_ref().unwrap();
        assert_eq!(
            t.rows().count(),
            0,
            "the old reply did not land in the new tail"
        );
        assert_eq!(
            t.request(),
            json!({"op": "jobs.logs", "job": "m1:a1b2c3d4e5f60718", "tail": console::TAIL_FIRST}),
            "the new tail still asks from the start"
        );
    }

    impl JobsView {
        // no poll or action is in flight
        fn work_idle(&self) -> bool {
            !self.asking && self.acting == 0
        }
    }
}
