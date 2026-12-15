use crate::{
    run::{
        Live, Problem, RunEvent, RunId, RunManager, RunReq, RunState, RunView, Task,
        history::{History, now_secs},
        inline::{clock, ratio, secs},
        jump::{self, Snippet},
        parse::{Sev, generic},
    },
    tui::{
        anim::{self, FRAME, GLIDE, Glide, Hist, SPIN, SPINNER, Tween},
        app::{
            chrome::{HeaderStatus, Seg, Tone},
            msg::{Data, Effect, Fx, Hint, HitId, HitMap, Msg, Toast, Ui},
        },
        ds::{
            self, Breakpoint, Panel,
            panel::{cols, rows},
        },
        theme::{ERR, OK, Theme, WARN},
        views::View,
        widgets::{Fill, bar, ellipsize, mid_trunc, put, put_right, spark, str_width, sweep},
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    layout::Rect,
    style::Style,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const TINY_W: u16 = 36;
const TINY_H: u16 = 8;
const SNIPPET_CTX: u32 = 2;
const PAGE: isize = 10;
const DAY_SECS: u64 = 86_400;
// runs the history spark of a task row shows, and the list width it needs
const SPARK_RUNS: u16 = 4;
const SPARK_W: u16 = 36;
// a task row shows its error count from this width
const ERRORS_W: u16 = 40;
// the detail box keeps its key line from this many text rows
const KEYS_H: u16 = 7;
// the task list's width beside the detail: wide screens give it more
const TASKS_W: u16 = 46;
const TASKS_W_FULL: u16 = 56;
// the detail box's height, and the shorter one a short column gets
const DETAIL_H: u16 = 9;
const DETAIL_SHORT_H: u16 = 7;
const DETAIL_TALL: u16 = 24;
// the log box never gets less than this, and the problems box never more
const LOG_MIN_H: u16 = 5;
const PROBLEMS_MAX_H: u16 = 7;
// the label column of the detail rows: `command   fcargo build`
const LABEL_W: u16 = 10;
// the keys the detail box lists under its rows; each is in the keymap
const RUN_KEYS: [(&str, &str); 5] = [
    ("enter", "run"),
    ("x", "cancel"),
    ("R", "rerun"),
    ("l", "full log"),
    ("e", "first error"),
];

// the most rows a cache notice takes above the task list
const NOTICE_ROWS: usize = 3;

// "31s", "1m48s", "1h02m"
fn short(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, s / 60 % 60)
    }
}

// what the view asks the shell to do, kept free of the shell's types so the reducer is testable alone
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Run(RunReq),
    Toast(String),
    Warn(String),
    Clipboard(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Task(usize),
    Problem(usize),
    Log,
}

// the read-only context of one update or draw
pub struct Env<'a> {
    pub runs: &'a RunManager,
    pub theme: &'a Theme,
    pub now: Instant,
    pub epoch: Instant,
    pub focused: bool,
    pub motion: crate::settings::Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Tasks,
    Problems,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Normal,
    Filter,
    Search,
}

enum Row {
    Group(String),
    Task(usize),
    // the blank row between two groups
    Gap,
}

pub struct BuildsView {
    root: Option<PathBuf>,
    tasks: Vec<Task>,
    loaded: bool,
    requested: bool,
    sel: usize,
    top: usize,
    filter: String,
    input: Input,
    typed: String,
    pane: Pane,
    log_open: bool,
    // newest line shown, as an absolute log index; None follows the end
    log_end: Option<u64>,
    log_h: usize,
    search: String,
    problem: usize,
    snippet: Option<Snippet>,
    detail: bool,
    cache_card: bool,
    notices: Vec<String>,
    bar: Option<(RunId, Tween)>,
    // the eased row of the selection bar
    glide: Glide,
    glide_primed: bool,
    // the sections the last frame drew, so view switches move them as units
    parts: Vec<Rect>,
}

// section, key, action: the footer hint and the help view are both drawn from this
pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("Builds", "enter", "run the task (or focus a running one)"),
        (
            "Builds",
            "x",
            "cancel: interrupt, then terminate, then kill",
        ),
        ("Builds", "R", "rerun the selected task"),
        ("Builds", "l", "expand the log to the full width"),
        ("Builds", "f", "follow the log again after scrolling it"),
        ("Builds", "e", "jump to the first error"),
        (
            "Builds",
            "o",
            "open the problem in a GUI editor, or copy file:line",
        ),
        ("Builds", "tab", "switch between tasks and problems"),
        ("Builds", "/", "filter tasks, or search the expanded log"),
        (
            "Builds",
            "n / N",
            "next match toward older / newer lines in the log",
        ),
        ("Builds", "C", "show or hide the cache card"),
        ("Builds", "D", "discover gradle tasks and bazel targets"),
        ("Builds", "r", "detect tasks again"),
        ("Builds", "esc", "close the snippet, the log or the filter"),
    ]
}

fn spans(buf: &mut Buffer, x: u16, y: u16, right: u16, parts: &[(String, Style)]) -> u16 {
    let mut cx = x;
    for (text, style) in parts {
        let room = usize::from(right.saturating_sub(cx));
        if room == 0 {
            break;
        }
        cx = put(buf, cx, y, &ellipsize(text, room), right, *style);
        if str_width(text) > room {
            break;
        }
    }
    cx
}

fn sev_style(sev: Option<Sev>, t: &Theme) -> Style {
    match sev {
        Some(Sev::Error) => t.err,
        Some(Sev::Warning) => t.warn,
        None => Style::new(),
    }
}

// writes rows downwards inside one panel and stops at its bottom edge
struct Pen<'b> {
    buf: &'b mut Buffer,
    x: u16,
    right: u16,
    y: u16,
    bottom: u16,
}

impl Pen<'_> {
    fn width(&self) -> usize {
        usize::from(self.right.saturating_sub(self.x))
    }

    fn row(&mut self, parts: &[(String, Style)]) -> Option<u16> {
        if self.y >= self.bottom {
            return None;
        }
        let y = self.y;
        spans(self.buf, self.x, y, self.right, parts);
        self.y += 1;
        Some(y)
    }

    fn text(&mut self, s: &str, style: Style) -> Option<u16> {
        let clipped = mid_trunc(s, self.width());
        self.row(&[(clipped, style)])
    }

    // a muted label, then the value in its own column: `command   fcargo build`
    fn field(&mut self, label: &str, parts: &[(String, Style)], t: &Theme) -> Option<u16> {
        if self.y >= self.bottom {
            return None;
        }
        let y = self.y;
        put(self.buf, self.x, y, label, self.right, t.dim);
        spans(self.buf, self.x + LABEL_W, y, self.right, parts);
        self.y += 1;
        Some(y)
    }

    fn gap(&mut self) {
        if self.y < self.bottom {
            self.y += 1;
        }
    }
}

fn tool_of(group: &str) -> &str {
    group.split(" · ").next().unwrap_or(group)
}

// a group's heading: the tool in capitals, then the folder when it is not the project root
fn group_head(group: &str) -> (String, &str) {
    match group.split_once(" · ") {
        Some((tool, dir)) => (tool.to_uppercase(), dir),
        None => (group.to_uppercase(), ""),
    }
}

// `enter run   x cancel` in the footer's style: the key in text-2 bold, the label muted
fn key_line(buf: &mut Buffer, x: u16, y: u16, right: u16, keys: &[(&str, &str)], t: &Theme) {
    let mut cx = x;
    for (i, (k, label)) in keys.iter().enumerate() {
        let w = str_width(k) + 1 + str_width(label);
        if usize::from(right.saturating_sub(cx)) < w + if i > 0 { 3 } else { 0 } {
            break;
        }
        if i > 0 {
            cx += 3;
        }
        cx = put(buf, cx, y, k, right, t.soft.patch(t.bold));
        cx = put(buf, cx + 1, y, label, right, t.dim);
    }
}

fn headline(t: &Task) -> String {
    format!("{} {}", tool_of(&t.group), t.name)
}

fn problem_parts(p: &Problem, t: &Theme, selected: bool) -> Vec<(String, Style)> {
    let (glyph, style) = if p.sev == Sev::Error {
        ("✗ ", t.err)
    } else {
        ("! ", t.warn)
    };
    let sel = |s: Style| if selected { s.patch(t.sel) } else { s };
    let mut v = vec![(glyph.to_owned(), sel(style))];
    if let Some(loc) = p.location() {
        v.push((format!("{loc}  "), sel(t.bold)));
    }
    v.push((p.msg.clone(), sel(Style::new())));
    v
}

impl BuildsView {
    // `root` is the project directory; None means there is no local copy to build
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            tasks: Vec::new(),
            loaded: false,
            requested: false,
            sel: 0,
            top: 0,
            filter: String::new(),
            input: Input::Normal,
            typed: String::new(),
            pane: Pane::Tasks,
            log_open: false,
            log_end: None,
            log_h: 10,
            search: String::new(),
            problem: 0,
            snippet: None,
            detail: false,
            cache_card: false,
            notices: Vec::new(),
            bar: None,
            glide: Glide::new(0.0, Instant::now()),
            glide_primed: false,
            parts: Vec::new(),
        }
    }

    pub fn set_root(&mut self, root: Option<PathBuf>) {
        if root != self.root {
            *self = Self::new(root);
        }
    }

    fn current(&self) -> Option<&Task> {
        self.tasks.get(self.sel)
    }

    fn rows(&self) -> Vec<Row> {
        let f = self.filter.to_lowercase();
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, t) in self.tasks.iter().enumerate() {
            if !f.is_empty()
                && !format!("{} {}", t.group, t.name)
                    .to_lowercase()
                    .contains(&f)
            {
                continue;
            }
            match groups.iter_mut().find(|g| g.0 == t.group) {
                Some(g) => g.1.push(i),
                None => groups.push((t.group.clone(), vec![i])),
            }
        }
        let mut rows = Vec::new();
        for (n, (name, idx)) in groups.into_iter().enumerate() {
            if n > 0 {
                rows.push(Row::Gap);
            }
            rows.push(Row::Group(name));
            rows.extend(idx.into_iter().map(Row::Task));
        }
        rows
    }

    fn visible(&self) -> Vec<usize> {
        self.rows()
            .into_iter()
            .filter_map(|r| if let Row::Task(i) = r { Some(i) } else { None })
            .collect()
    }

    fn run_view(&self, env: &Env) -> Option<RunView> {
        let task = self.current()?;
        env.runs.view_at(env.runs.latest(&task.id)?, env.now)
    }

    fn problems(&self, env: &Env) -> Vec<Problem> {
        self.run_view(env)
            .map(|v| v.live.problems)
            .unwrap_or_default()
    }

    fn reset_view(&mut self) {
        self.problem = 0;
        self.snippet = None;
        self.log_end = None;
        self.pane = Pane::Tasks;
    }

    fn select(&mut self, i: usize) -> bool {
        if i == self.sel {
            return false;
        }
        self.sel = i;
        self.reset_view();
        true
    }

    fn step_tasks(&mut self, delta: isize) -> bool {
        let vis = self.visible();
        if vis.is_empty() {
            return false;
        }
        let pos = vis.iter().position(|i| *i == self.sel).unwrap_or(0) as isize;
        let next = (pos + delta).clamp(0, vis.len() as isize - 1) as usize;
        self.select(vis[next])
    }

    fn step_problems(&mut self, delta: isize, env: &Env) -> bool {
        let n = self.problems(env).len();
        if n == 0 {
            return false;
        }
        let next = (self.problem as isize + delta).clamp(0, n as isize - 1) as usize;
        let changed = next != self.problem;
        self.problem = next;
        changed
    }

    fn scroll_log(&mut self, delta: isize, env: &Env) -> bool {
        let Some(log) = self
            .current()
            .and_then(|t| env.runs.latest(&t.id))
            .and_then(|id| env.runs.log(id))
        else {
            return false;
        };
        let total = log.total();
        let floor = (log.first() + self.log_h as u64).min(total);
        let end = self.log_end.unwrap_or(total) as i64 + delta as i64;
        let end = end.clamp(floor as i64, total as i64) as u64;
        let next = (end < total).then_some(end);
        let changed = next != self.log_end;
        self.log_end = next;
        changed
    }

    fn step(&mut self, delta: isize, env: &Env) -> bool {
        if self.log_open {
            // lines are listed oldest first, so a step down moves toward newer ones
            self.scroll_log(delta, env)
        } else if self.pane == Pane::Problems {
            self.step_problems(delta, env)
        } else {
            self.step_tasks(delta)
        }
    }

    fn edge(&mut self, end: bool, env: &Env) -> bool {
        if self.log_open {
            let Some(log) = self
                .current()
                .and_then(|t| env.runs.latest(&t.id))
                .and_then(|id| env.runs.log(id))
            else {
                return false;
            };
            let next = if end {
                None
            } else {
                Some((log.first() + self.log_h as u64).min(log.total()))
            };
            let changed = next != self.log_end;
            self.log_end = next;
            changed
        } else if self.pane == Pane::Problems {
            let n = self.problems(env).len();
            let to = if end { n.saturating_sub(1) } else { 0 };
            let changed = to != self.problem;
            self.problem = to;
            changed
        } else {
            let vis = self.visible();
            let pick = if end { vis.last() } else { vis.first() };
            match pick {
                Some(i) => self.select(*i),
                None => false,
            }
        }
    }

    pub fn on_shown(&mut self, acts: &mut Vec<Act>) -> bool {
        if self.requested {
            return false;
        }
        self.requested = true;
        if let Some(root) = &self.root {
            acts.push(Act::Run(RunReq::Detect { root: root.clone() }));
        }
        true
    }

    pub fn on_run_event(&mut self, ev: &RunEvent) -> bool {
        match ev {
            RunEvent::Tasks(t) => {
                let keep = self.current().map(|c| c.id.clone());
                self.tasks = t.clone();
                self.loaded = true;
                self.sel = keep
                    .and_then(|id| self.tasks.iter().position(|t| t.id == id))
                    .unwrap_or(0);
                true
            }
            RunEvent::Started(_, task) => {
                if self.current().is_some_and(|c| &c.id == task) {
                    self.reset_view();
                }
                true
            }
            RunEvent::Finished(..) => true,
            RunEvent::CacheEnv(Ok(n)) => {
                self.notices.clone_from(n);
                true
            }
            RunEvent::CacheEnv(Err(e)) => {
                self.notices = vec![format!("build cache off: {e}")];
                true
            }
        }
    }

    fn start(&mut self, env: &Env, acts: &mut Vec<Act>) -> bool {
        let Some(task) = self.current().cloned() else {
            return false;
        };
        self.reset_view();
        self.detail = true;
        acts.push(Act::Run(RunReq::Start {
            task: task.id,
            argv: task.argv,
            cwd: task.cwd,
            env_cache: env.runs.cache_ready(),
        }));
        true
    }

    fn enter(&mut self, env: &Env, acts: &mut Vec<Act>) -> bool {
        if self.pane == Pane::Problems {
            return self.jump(env, acts, false);
        }
        let Some(task) = self.current() else {
            return false;
        };
        if env.runs.active_run(&task.id).is_some() {
            self.detail = true;
            if !self.problems(env).is_empty() {
                self.pane = Pane::Problems;
            }
            return true;
        }
        self.start(env, acts)
    }

    // the problem a jump acts on: the selected one while the problems pane has focus, else the first error
    fn target(&self, env: &Env) -> Option<(usize, Problem)> {
        let ps = self.problems(env);
        let i = if self.pane == Pane::Problems {
            self.problem
        } else {
            ps.iter().position(|p| p.sev == Sev::Error).unwrap_or(0)
        };
        ps.get(i).cloned().map(|p| (i, p))
    }

    // opens a source snippet, or with `editor` the location in a GUI editor (else it is copied)
    fn jump(&mut self, env: &Env, acts: &mut Vec<Act>, editor: bool) -> bool {
        let Some(base) = self.current().map(|t| t.cwd.clone()) else {
            return false;
        };
        let Some((i, p)) = self.target(env) else {
            acts.push(Act::Warn("no problems to jump to".into()));
            return true;
        };
        self.problem = i;
        let (Some(file), Some(loc)) = (p.file.clone(), p.location()) else {
            acts.push(Act::Warn("this problem has no source location".into()));
            return true;
        };
        let line = p.line.unwrap_or(1);
        if editor {
            if jump::open_in_editor(&base, &file, line, p.col) {
                acts.push(Act::Toast(format!("opened {loc} in your editor")));
            } else {
                acts.push(Act::Clipboard(loc.clone()));
                acts.push(Act::Toast(format!("copied {loc}")));
            }
            return true;
        }
        match jump::snippet(&base, &file, line, p.col, SNIPPET_CTX) {
            Ok(s) => {
                self.snippet = Some(s);
                self.log_open = false;
            }
            Err(e) => acts.push(Act::Warn(format!("cannot read {file}: {e}"))),
        }
        true
    }

    fn search_step(&mut self, older: bool, env: &Env) -> bool {
        if self.search.is_empty() {
            return false;
        }
        let Some(log) = self
            .current()
            .and_then(|t| env.runs.latest(&t.id))
            .and_then(|id| env.runs.log(id))
        else {
            return false;
        };
        let total = log.total();
        let end = self.log_end.unwrap_or(total);
        let hit = if older {
            let top = end.saturating_sub(self.log_h as u64);
            top.checked_sub(1)
                .and_then(|s| log.find(&self.search, s, false))
        } else {
            log.find(&self.search, end, true)
        };
        match hit {
            Some(i) => {
                let end = (i + 1 + (self.log_h / 2) as u64).min(total);
                self.log_end = (end < total).then_some(end);
                true
            }
            None => false,
        }
    }

    fn on_input_key(&mut self, k: KeyEvent, env: &Env) -> bool {
        match k.code {
            KeyCode::Esc => {
                if self.input == Input::Filter {
                    self.filter.clear();
                }
                self.input = Input::Normal;
                self.typed.clear();
                true
            }
            KeyCode::Enter => {
                let was = self.input;
                self.input = Input::Normal;
                if was == Input::Search {
                    self.search = std::mem::take(&mut self.typed);
                    self.search_step(true, env);
                } else {
                    self.typed.clear();
                }
                true
            }
            KeyCode::Backspace => {
                self.typed.pop();
                if self.input == Input::Filter {
                    self.filter.clone_from(&self.typed);
                    self.keep_selection_visible();
                }
                true
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                self.typed.push(c);
                if self.input == Input::Filter {
                    self.filter.clone_from(&self.typed);
                    self.keep_selection_visible();
                }
                true
            }
            _ => false,
        }
    }

    // a filter can hide the selected task; move to the first one still shown
    fn keep_selection_visible(&mut self) {
        let vis = self.visible();
        if let Some(first) = vis.first()
            && !vis.contains(&self.sel)
        {
            self.sel = *first;
            self.reset_view();
        }
    }

    pub fn on_key(&mut self, k: KeyEvent, env: &Env, acts: &mut Vec<Act>) -> bool {
        if k.kind == KeyEventKind::Release {
            return false;
        }
        if self.input != Input::Normal {
            return self.on_input_key(k, env);
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => return self.step(-1, env),
            KeyCode::Down | KeyCode::Char('j') => return self.step(1, env),
            KeyCode::PageUp => return self.step(-PAGE, env),
            KeyCode::PageDown => return self.step(PAGE, env),
            KeyCode::Home | KeyCode::Char('g') => return self.edge(false, env),
            KeyCode::End | KeyCode::Char('G') => return self.edge(true, env),
            _ => {}
        }
        // a held key may scroll but never starts, stops or opens anything
        if repeat {
            return false;
        }
        match k.code {
            KeyCode::Enter => self.enter(env, acts),
            KeyCode::Char('x') => match self.current().and_then(|t| env.runs.active_run(&t.id)) {
                Some(id) => {
                    acts.push(Act::Run(RunReq::Cancel(id)));
                    true
                }
                None => {
                    acts.push(Act::Warn("nothing is running".into()));
                    true
                }
            },
            KeyCode::Char('R') => match self.current() {
                Some(t) => {
                    let id = t.id.clone();
                    self.reset_view();
                    self.detail = true;
                    acts.push(Act::Run(RunReq::Rerun(id)));
                    true
                }
                None => false,
            },
            KeyCode::Char('l') => {
                if self
                    .current()
                    .and_then(|t| env.runs.latest(&t.id))
                    .is_none()
                {
                    acts.push(Act::Warn("no run yet".into()));
                } else {
                    self.log_open = !self.log_open;
                    self.snippet = None;
                    self.log_end = None;
                    self.detail = true;
                }
                true
            }
            KeyCode::Char('f') if self.log_end.is_some() => {
                self.log_end = None;
                true
            }
            KeyCode::Char('e') => self.jump(env, acts, false),
            KeyCode::Char('o') => self.jump(env, acts, true),
            KeyCode::Tab | KeyCode::BackTab => {
                self.pane = if self.pane == Pane::Tasks && !self.problems(env).is_empty() {
                    Pane::Problems
                } else {
                    Pane::Tasks
                };
                true
            }
            KeyCode::Char('/') => {
                self.input = if self.log_open {
                    Input::Search
                } else {
                    Input::Filter
                };
                self.typed = if self.input == Input::Filter {
                    self.filter.clone()
                } else {
                    String::new()
                };
                true
            }
            KeyCode::Char('n') if self.log_open => self.search_step(true, env),
            KeyCode::Char('N') if self.log_open => self.search_step(false, env),
            KeyCode::Char('C') => {
                self.cache_card = !self.cache_card;
                true
            }
            KeyCode::Char('D') => match &self.root {
                Some(root) => {
                    acts.push(Act::Run(RunReq::Discover { root: root.clone() }));
                    acts.push(Act::Toast(
                        "discovering gradle tasks and bazel targets".into(),
                    ));
                    true
                }
                None => false,
            },
            KeyCode::Char('r') => match &self.root {
                Some(root) => {
                    acts.push(Act::Run(RunReq::Detect { root: root.clone() }));
                    true
                }
                None => false,
            },
            KeyCode::Esc => {
                if self.snippet.is_some() {
                    self.snippet = None;
                } else if self.log_open {
                    self.log_open = false;
                    self.log_end = None;
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                } else if self.pane == Pane::Problems {
                    self.pane = Pane::Tasks;
                } else if self.detail {
                    self.detail = false;
                } else {
                    return false;
                }
                true
            }
            _ => false,
        }
    }

    pub fn on_mouse(&mut self, m: MouseEvent, hit: Option<Hit>, env: &Env) -> bool {
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => match hit {
                Some(Hit::Task(i)) => {
                    self.pane = Pane::Tasks;
                    self.select(i);
                    true
                }
                Some(Hit::Problem(i)) => {
                    self.pane = Pane::Problems;
                    self.problem = i;
                    true
                }
                _ => false,
            },
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let d = if m.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                match hit {
                    // the log under the pointer scrolls, tail or full; f follows it again
                    Some(Hit::Log) => self.scroll_log(d * 3, env),
                    Some(Hit::Problem(_)) => self.step_problems(d, env),
                    _ => self.step_tasks(d),
                }
            }
            _ => false,
        }
    }

    pub fn deadline(&self, env: &Env) -> Option<Instant> {
        if !env.focused {
            return None;
        }
        if env.runs.active() > 0 {
            return Some(anim::next_spin(env.epoch, env.now, SPIN));
        }
        if self.glide.moving(env.now) {
            return Some(env.now + FRAME);
        }
        match &self.bar {
            Some((_, tw)) if tw.moving(env.now) => Some(env.now + FRAME),
            _ => None,
        }
    }

    pub fn hint(&self, env: &Env) -> Hint {
        let keys = match self.input {
            Input::Filter => vec![("enter", "keep"), ("esc", "clear"), ("type", "filter")],
            Input::Search => vec![("enter", "search"), ("esc", "cancel"), ("type", "text")],
            Input::Normal if self.log_open => vec![
                ("↑↓", "scroll"),
                ("/", "search"),
                ("n N", "next"),
                ("l", "close log"),
            ],
            Input::Normal => vec![
                ("enter", "run"),
                ("x", "cancel"),
                ("R", "rerun"),
                ("l", "log"),
                ("/", "filter"),
            ],
        };
        Hint {
            keys,
            mouse: true,
            captures_text: self.input != Input::Normal,
            busy: env.runs.active() > 0,
        }
    }

    fn row_info(&self, task: &Task, env: &Env) -> RowInfo {
        let t = env.theme;
        let (last, durations) = env
            .runs
            .with_history(|h: &History| (h.runs(&task.id).last().cloned(), h.durations(&task.id)));
        let latest = env
            .runs
            .latest(&task.id)
            .and_then(|id| env.runs.view_at(id, env.now));
        let spin = SPINNER[anim::spin_index(env.epoch, env.now, SPIN)];
        let (glyph, style, dur, dur_style, errors) = match latest {
            Some(v) => match &v.state {
                RunState::Running | RunState::Stopping(_) => (
                    spin,
                    t.accent,
                    short(v.elapsed(env.now)),
                    t.text,
                    v.live.errors,
                ),
                RunState::Done(s) if s.cancelled => {
                    ("■", t.warn, short(s.elapsed), t.dim, s.errors)
                }
                RunState::Done(s) if s.ok => ("✓", t.ok, short(s.elapsed), t.dim, s.errors),
                RunState::Done(s) => ("✗", t.err, short(s.elapsed), t.dim, s.errors),
            },
            // a run from an earlier session, from the history
            None => match last {
                Some(r) if r.ok => ("✓", t.ok, short(Duration::from_millis(r.ms)), t.dim, 0),
                Some(r) => ("✗", t.err, short(Duration::from_millis(r.ms)), t.dim, 0),
                None => ("·", t.faint, "—".to_owned(), t.faint, 0),
            },
        };
        let mut hist = Hist::default();
        for ms in durations {
            hist.push(ms as f32);
        }
        RowInfo {
            glyph,
            style,
            dur,
            dur_style,
            errors,
            hist,
        }
    }

    fn draw_tasks(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        env: &Env,
        focused: bool,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = env.theme;
        let typing = self.input == Input::Filter;
        let text = if typing { &self.typed } else { &self.filter };
        let meta = if text.is_empty() && !typing {
            "/ filter".to_owned()
        } else {
            let room = usize::from(area.width).saturating_sub(20).max(1);
            let cursor = if typing { ds::glyphs(t).bar_lead } else { "" };
            format!("/ {}{cursor}", mid_trunc(text, room))
        };
        let inner = Panel::new("Tasks")
            .meta(&meta)
            .focused(self.pane == Pane::Tasks)
            .draw(buf, area, t);
        if inner.height == 0 || inner.width < 4 {
            return;
        }
        let (x, right) = (inner.x, inner.right());
        let w = usize::from(inner.width);
        let mut y = inner.y;
        if let Some(n) = self.notices.first() {
            let lines = wrap(n, w);
            let left = usize::from(inner.bottom() - y);
            let take = lines
                .len()
                .min(NOTICE_ROWS)
                .min(left.saturating_sub(3).max(1));
            for (i, line) in lines.iter().take(take).enumerate() {
                let line = if i + 1 == take && lines.len() > take {
                    format!("{line}…")
                } else {
                    line.clone()
                };
                put(buf, x, y, &ellipsize(&line, w), right, t.warn);
                y += 1;
            }
            if y < inner.bottom() {
                y += 1;
            }
        }
        let list_h = inner.bottom().saturating_sub(y);
        if self.tasks.is_empty() {
            let msg = match (&self.root, self.loaded) {
                (None, _) => "no local copy · proj join to mount it",
                (_, false) => "detecting tasks…",
                _ => {
                    "no tasks found: Cargo.toml, package.json, Makefile, go.mod, gradle or bazel files"
                }
            };
            let mut pen = Pen {
                buf,
                x,
                right,
                y,
                bottom: y + list_h,
            };
            for line in wrap(msg, w) {
                pen.text(&line, t.dim);
            }
            return;
        }
        let rows = self.rows();
        let h = usize::from(list_h);
        let sel_row = rows
            .iter()
            .position(|r| matches!(r, Row::Task(i) if *i == self.sel))
            .unwrap_or(0);
        if self.glide_primed {
            self.glide
                .set_for(sel_row as f32, env.now, GLIDE, env.motion);
        } else {
            self.glide.jump(sel_row as f32, env.now);
            self.glide_primed = true;
        }
        let bar_row = self.glide.value(env.now).round().max(0.0) as usize;
        if h > 0 {
            if sel_row < self.top {
                self.top = sel_row;
            } else if sel_row >= self.top + h {
                self.top = sel_row + 1 - h;
            }
            // keep a group's header with its first row
            if self.top > 0
                && self.top == sel_row
                && matches!(rows.get(sel_row - 1), Some(Row::Group(_)))
            {
                self.top -= 1;
            }
        }
        for (n, row) in rows.iter().enumerate().skip(self.top).take(h) {
            let ry = y + (n - self.top) as u16;
            let strip = Rect::new(inner.x, ry, inner.width, 1);
            match row {
                Row::Gap => {}
                Row::Group(g) => {
                    let (tool, dir) = group_head(g);
                    let end = put(buf, x, ry, &mid_trunc(&tool, w), right, t.dim);
                    if !dir.is_empty() && end + 2 < right {
                        put(
                            buf,
                            end + 2,
                            ry,
                            &mid_trunc(dir, usize::from(right - end - 2)),
                            right,
                            t.faint,
                        );
                    }
                }
                Row::Task(i) => {
                    let task = &self.tasks[*i];
                    let info = self.row_info(task, env);
                    let selected = n == bar_row;
                    self.draw_task_row(buf, strip, task, &info, selected, focused, t);
                    hits.push((strip, Hit::Task(*i)));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_task_row(
        &self,
        buf: &mut Buffer,
        strip: Rect,
        task: &Task,
        info: &RowInfo,
        selected: bool,
        focused: bool,
        t: &Theme,
    ) {
        let right = strip.right();
        if selected {
            buf.set_style(strip, t.sel);
            put(
                buf,
                strip.x,
                strip.y,
                ds::glyphs(t).bar_lead,
                right,
                if focused { t.accent } else { t.dim },
            );
        }
        let x = strip.x + ds::INSET;
        put(buf, x, strip.y, info.glyph, right, info.style);
        let name_x = x + 2;
        // the spark keeps its place without history so durations line up
        let mut edge = right.saturating_sub(1);
        if strip.width >= SPARK_W {
            if info.hist.any() {
                spark(
                    buf,
                    Rect::new(edge - SPARK_RUNS, strip.y, SPARK_RUNS, 1),
                    &info.hist,
                    info.hist.max(),
                    t,
                    None,
                );
            }
            edge -= SPARK_RUNS + ds::GUTTER;
        }
        let dw = str_width(&info.dur) as u16;
        if dw > 0 && edge >= name_x + 2 + dw {
            put(buf, edge - dw, strip.y, &info.dur, right, info.dur_style);
            edge -= dw + 1;
        }
        if strip.width >= ERRORS_W && info.errors > 0 {
            let e = format!("{} err", info.errors);
            let w = str_width(&e) as u16;
            if edge >= name_x + 2 + w {
                put(buf, edge - w, strip.y, &e, right, t.err);
                edge -= w + 1;
            }
        }
        let room = usize::from(edge.saturating_sub(name_x));
        put(
            buf,
            name_x,
            strip.y,
            &mid_trunc(&task.name, room),
            edge,
            t.text,
        );
    }

    // `cache     turbo 38 hit · 2 miss this run      history 91%`: this run's hits, else the last run's, else what is wired
    fn cache_row(&self, pen: &mut Pen, task: &Task, live: Option<&Live>, env: &Env) {
        let t = env.theme;
        if pen.y >= pen.bottom {
            return;
        }
        let sep = ds::glyphs(t).sep;
        let counts = |c: &[(&'static str, u64, u64)]| {
            c.iter()
                .map(|(tool, h, m)| format!("{tool} {h} hit{sep}{m} miss"))
                .collect::<Vec<_>>()
                .join("   ")
        };
        let (text, style) = match live.filter(|l| !l.cache.is_empty()) {
            Some(l) => (format!("{} this run", counts(l.cache.as_slice())), t.text),
            None => match env.runs.last(&task.id).filter(|s| !s.cache.is_empty()) {
                Some(s) => (format!("{} last run", counts(s.cache.as_slice())), t.text),
                None => (
                    cache_idle_text(env.runs.cache_off(), &env.runs.cache_tools()),
                    t.dim,
                ),
            },
        };
        let rate = env
            .runs
            .with_history(|h| h.hit_rate(&task.id))
            .map(|r| format!("history {:.0}%", r * 100.0));
        let y = pen.y;
        let row = Rect::new(pen.x, y, pen.right.saturating_sub(pen.x), 1);
        put(pen.buf, pen.x, y, "cache", pen.right, t.dim);
        let x = pen.x + LABEL_W;
        let rw = rate
            .as_ref()
            .map_or(0, |r| str_width(r) as u16 + ds::GUTTER);
        let end = pen.right.saturating_sub(rw);
        if x < end {
            put(
                pen.buf,
                x,
                y,
                &mid_trunc(&text, usize::from(end - x)),
                end,
                style,
            );
        }
        if let Some(r) = &rate
            && x + rw <= pen.right
        {
            put_right(pen.buf, row, y, r, t.dim);
        }
        pen.y += 1;
    }

    fn tween(&mut self, id: RunId, target: f64, now: Instant) -> f64 {
        match &mut self.bar {
            Some((rid, tw)) if *rid == id => {
                tw.set(target, now);
                tw.value(now)
            }
            _ => {
                self.bar = Some((id, Tween::new(target, now)));
                target
            }
        }
    }

    // where a task runs, from the project root: "apps/web", or "." at the root itself
    fn place(&self, task: &Task) -> String {
        match self
            .root
            .as_ref()
            .and_then(|r| task.cwd.strip_prefix(r).ok())
        {
            Some(p) if p.as_os_str().is_empty() => ".".to_owned(),
            Some(p) => p.display().to_string(),
            None => task.cwd.display().to_string(),
        }
    }

    // the run state shown in the detail box's border
    fn state_text(v: Option<&RunView>, env: &Env) -> String {
        match v.map(|v| (&v.state, v)) {
            None => "not run yet".to_owned(),
            Some((RunState::Running, v)) => format!("running   {}", short(v.elapsed(env.now))),
            Some((RunState::Stopping(_), _)) => "stopping…".to_owned(),
            Some((RunState::Done(s), _)) if s.cancelled => {
                format!("cancelled   {}", short(s.elapsed))
            }
            Some((RunState::Done(s), _)) if s.ok => format!("✓ {}", secs(s.elapsed)),
            Some((RunState::Done(s), _)) => format!("✗ exit {}", s.code),
        }
    }

    // the selected task's boxes stacked: its detail, the problems of its run when it has any, and its log filling the rest.
    // `lead` is set when no task list sits beside them, so they carry the focus
    fn draw_column(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        env: &Env,
        show_cache: bool,
        lead: bool,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = env.theme;
        let Some(task) = self.current().cloned() else {
            let inner = Panel::new("Task").focused(lead).draw(buf, area, t);
            put(buf, inner.x, inner.y, "select a task", inner.right(), t.dim);
            return;
        };
        let view = self.run_view(env);
        let problems = view.as_ref().map_or(0, |v| v.live.problems.len());
        let detail_h = if area.height >= DETAIL_TALL {
            DETAIL_H
        } else {
            DETAIL_SHORT_H
        };
        let problems_h = if problems == 0 {
            0
        } else {
            (problems as u16 + ds::panel::BORDER_ROWS).min(PROBLEMS_MAX_H)
        };
        let parts = rows(area, &[(detail_h, 0), (problems_h, 0), (LOG_MIN_H, 1)]);
        let meta = Self::state_text(view.as_ref(), env);
        let inner = Panel::new(&headline(&task))
            .meta(&meta)
            .focused(lead && self.pane == Pane::Tasks)
            .draw(buf, parts[0], t);
        self.draw_detail(buf, inner, &task, view.as_ref(), env, show_cache);
        if problems_h > 0
            && let Some(v) = &view
        {
            self.draw_problems(buf, parts[1], v, env, hits);
        }
        self.draw_log(buf, parts[2], env, false, hits);
    }

    // the command and the cache, then the run's progress, or how to start the task
    fn draw_detail(
        &mut self,
        buf: &mut Buffer,
        inner: Rect,
        task: &Task,
        view: Option<&RunView>,
        env: &Env,
        show_cache: bool,
    ) {
        let t = env.theme;
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let keys = view.is_some() && inner.height >= KEYS_H;
        if keys {
            key_line(
                buf,
                inner.x,
                inner.bottom() - 1,
                inner.right(),
                &RUN_KEYS,
                t,
            );
        }
        let mut pen = Pen {
            buf,
            x: inner.x,
            right: inner.right(),
            y: inner.y,
            bottom: if keys {
                inner.bottom() - 1
            } else {
                inner.bottom()
            },
        };
        pen.field(
            "command",
            &[
                (task.argv.join(" "), t.text),
                (format!("{}{}", ds::glyphs(t).sep, self.place(task)), t.dim),
            ],
            t,
        );
        match view {
            None => {
                if show_cache {
                    self.cache_row(&mut pen, task, None, env);
                }
                self.last_run_row(&mut pen, task, env);
                pen.gap();
                pen.row(&[
                    ("enter".into(), t.soft.patch(t.bold)),
                    (" runs it".into(), t.dim),
                ]);
            }
            Some(v) => self.draw_run(&mut pen, task, v, env, show_cache),
        }
    }

    // `last run  ✓ 31s · median 28s · 4 runs`, or a dash before the first one
    fn last_run_row(&self, pen: &mut Pen, task: &Task, env: &Env) {
        let t = env.theme;
        let (n, med, last) = env.runs.with_history(|h| {
            (
                h.runs(&task.id).len(),
                h.median_ms(&task.id),
                h.runs(&task.id).last().cloned(),
            )
        });
        let Some(r) = last else {
            pen.field("last run", &[("—".into(), t.text)], t);
            return;
        };
        let med = med
            .map(|m| format!(" · median {}", secs(Duration::from_millis(m))))
            .unwrap_or_default();
        let mark = if r.ok { ("✓", t.ok) } else { ("✗", t.err) };
        pen.field(
            "last run",
            &[
                (mark.0.into(), mark.1),
                (
                    format!(" {}{med} · {n} runs", secs(Duration::from_millis(r.ms))),
                    t.dim,
                ),
            ],
            t,
        );
    }

    // the progress of the selected task's latest run: the bar, what it is doing, the tests and the cache
    fn draw_run(&mut self, pen: &mut Pen, task: &Task, v: &RunView, env: &Env, show_cache: bool) {
        let t = env.theme;
        let median_units = env.runs.with_history(|h| h.median_units(&task.id));
        let (target, solid) = match &v.state {
            RunState::Done(s) if s.cancelled => (
                v.live.done as f64 / v.live.total.unwrap_or(v.live.done.max(1)) as f64,
                Some(WARN),
            ),
            RunState::Done(s) => (1.0, Some(if s.ok { OK } else { ERR })),
            _ => (ratio(&v.live, median_units).unwrap_or(-1.0), None),
        };
        let shown = if target < 0.0 {
            None
        } else {
            Some(self.tween(v.id, target, env.now).clamp(0.0, 1.0))
        };
        let inner = Rect::new(pen.x, pen.y, pen.right.saturating_sub(pen.x), 1);

        // the bar with the share done; a sweep while the length is unknown
        if pen.y < pen.bottom {
            let y = pen.y;
            let pct = shown
                .map(|r| format!("{:.0}%", r * 100.0))
                .unwrap_or_default();
            let pw = if pct.is_empty() {
                0
            } else {
                str_width(&pct) as u16 + 2
            };
            let track = Rect::new(pen.x, y, inner.width.saturating_sub(pw), 1);
            match (shown, solid) {
                (Some(r), Some(c)) => bar(pen.buf, track, r, t, &Fill::Solid(c)),
                (Some(r), None) => bar(pen.buf, track, r, t, &Fill::Gradient),
                (None, _) => sweep(
                    pen.buf,
                    track,
                    (env.now.saturating_duration_since(env.epoch).as_millis() % 1600) as f32
                        / 1600.0,
                    t,
                ),
            }
            if pw > 0 {
                put_right(pen.buf, inner, y, &pct, t.dim);
            }
            pen.y += 1;
        }

        match &v.state {
            RunState::Done(s) => {
                let verb = if s.cancelled {
                    format!("cancelled after {}", secs(s.elapsed))
                } else if let Some(e) = &s.error {
                    e.clone()
                } else {
                    let m = s
                        .median_ms
                        .map(|m| format!(" (median {})", secs(std::time::Duration::from_millis(m))))
                        .unwrap_or_default();
                    format!(
                        "{} in {}{m}",
                        if s.ok { "passed" } else { "failed" },
                        secs(s.elapsed)
                    )
                };
                let style = if s.cancelled {
                    t.warn
                } else if s.ok {
                    t.ok
                } else {
                    t.err
                };
                pen.row(&[(verb, style)]);
            }
            _ => {
                // what it is doing: "compiling 214 of 345 crates"
                let phase = if v.live.phase.is_empty() {
                    "starting".to_owned()
                } else {
                    v.live.phase.to_lowercase()
                };
                let count = match (v.live.total, v.live.done) {
                    (Some(total), d) => format!(" {d} of {total} {}", v.live.unit),
                    (None, d) if d > 0 => format!(" {d} {}", v.live.unit),
                    _ => String::new(),
                };
                pen.row(&[(phase, t.text), (count.trim_end().to_owned(), t.dim)]);
                let elapsed = clock(v.elapsed(env.now));
                let eta = match v.eta {
                    Some(e) => {
                        let n = env.runs.with_history(|h| h.prior_runs(&task.id));
                        format!("ETA ~{}  (median of {n} runs)  elapsed {elapsed}", clock(e))
                    }
                    None => format!("elapsed {elapsed}  (no ETA until 2 successful runs)"),
                };
                pen.text(&eta, t.dim);
            }
        }
        if let Some((p, f, s)) = v.live.tests {
            let mut parts = vec![
                ("test result  ".to_owned(), t.dim),
                (format!("{p} passed"), t.ok),
                ("  ".into(), t.dim),
            ];
            parts.push((format!("{f} failed"), if f > 0 { t.err } else { t.dim }));
            parts.push((format!("  {s} ignored"), t.dim));
            pen.row(&parts);
        }
        if show_cache {
            self.cache_row(pen, task, Some(&v.live), env);
        }
    }

    // the problems of the selected task's run, one per row, the focused one highlighted
    fn draw_problems(
        &self,
        buf: &mut Buffer,
        area: Rect,
        v: &RunView,
        env: &Env,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = env.theme;
        let (errs, warns) = (v.live.errors, v.live.warnings);
        let meta = format!("{errs} err {warns} warn");
        let inner = Panel::new("Problems")
            .count(errs + warns)
            .meta(&meta)
            .focused(self.pane == Pane::Problems)
            .draw(buf, area, t);
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let rows = usize::from(inner.height);
        let start = (self.problem + 1).saturating_sub(rows);
        let mut pen = Pen {
            buf,
            x: inner.x,
            right: inner.right(),
            y: inner.y,
            bottom: inner.bottom(),
        };
        for (i, p) in v.live.problems.iter().enumerate().skip(start).take(rows) {
            let selected = self.pane == Pane::Problems && i == self.problem;
            let y = pen.y;
            if pen.row(&problem_parts(p, t, selected)).is_some() {
                let strip = Rect::new(inner.x, y, inner.width, 1);
                if selected {
                    pen.buf.set_style(strip, t.sel);
                }
                hits.push((strip, Hit::Problem(i)));
            }
        }
    }

    // the log of the selected task, or the source snippet a jump opened; `expanded` is the full-screen log with its search
    fn draw_log(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        env: &Env,
        expanded: bool,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = env.theme;
        let Some(task) = self.current().cloned() else {
            return;
        };
        let view = self.run_view(env);
        if let Some(s) = self.snippet.clone() {
            let col = s.col.map(|c| format!(":{c}")).unwrap_or_default();
            let shown = s.file.strip_prefix(&task.cwd).unwrap_or(s.file.as_path());
            let title = format!("{}:{}{col}", shown.display(), s.hit);
            let inner = Panel::new(&title)
                .meta("o open  Esc close")
                .focused(false)
                .draw(buf, area, t);
            let mut pen = Pen {
                buf,
                x: inner.x,
                right: inner.right(),
                y: inner.y,
                bottom: inner.bottom(),
            };
            let gutter = (s.first + s.lines.len() as u32).to_string().len();
            for (i, text) in s.lines.iter().enumerate() {
                let n = s.first + i as u32;
                let hit = n == s.hit;
                let style = if hit { t.err } else { Style::new() };
                let row = [
                    (format!("{n:>gutter$} "), t.dim),
                    ("│ ".into(), t.faint),
                    (text.clone(), style),
                ];
                if pen.row(&row).is_some()
                    && hit
                    && let Some(c) = s.col
                {
                    let caret = format!(
                        "{:>gutter$} │ {}^",
                        "",
                        " ".repeat(c.saturating_sub(1) as usize)
                    );
                    pen.text(&caret, t.err);
                }
            }
            return;
        }
        let log = view.as_ref().and_then(|v| env.runs.log(v.id));
        let total = log.as_ref().map_or(0, |l| l.total());
        let tail = match (&self.input, self.log_end) {
            (Input::Search, _) if expanded => format!("/{}", self.typed),
            (_, Some(end)) => {
                let follow = if expanded { "End" } else { "f" };
                format!("line {end}/{total}  {follow} follows")
            }
            _ if expanded && !self.search.is_empty() => {
                format!("/{}  n older  N newer", self.search)
            }
            _ if log.is_some() => "following".to_owned(),
            _ => String::new(),
        };
        let sep = ds::glyphs(t).sep;
        let meta = if tail.is_empty() {
            headline(&task)
        } else {
            format!("{}{sep}{tail}", headline(&task))
        };
        let mut panel = Panel::new("Log").meta(&meta).focused(expanded);
        if log.is_some() {
            panel = panel.count(total);
        }
        let inner = panel.draw(buf, area, t);
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let Some(log) = log else {
            put(buf, inner.x, inner.y, "no output yet", inner.right(), t.dim);
            return;
        };
        let h = usize::from(inner.height);
        self.log_h = h;
        let end = self.log_end.unwrap_or(total).min(total);
        // the newest lines while following, the window it was scrolled to otherwise
        let lines = match (self.log_end, expanded) {
            (None, false) => log.tail(h),
            _ => log.window(end.saturating_sub(h as u64), h),
        };
        let needle = if expanded {
            self.search.to_lowercase()
        } else {
            String::new()
        };
        let mut pen = Pen {
            buf,
            x: inner.x,
            right: inner.right(),
            y: inner.y,
            bottom: inner.bottom(),
        };
        for l in lines {
            let mut style = sev_style(generic::severity(&l.text), t);
            if !needle.is_empty() && l.text.to_lowercase().contains(&needle) {
                style = style.patch(t.sel);
            }
            pen.row(&[(l.text, style)]);
        }
        hits.push((inner, Hit::Log));
    }

    // draws into the frame and returns what a click or wheel over each region means
    pub fn draw_core(&mut self, f: &mut Frame, area: Rect, env: &Env) -> Vec<(Rect, Hit)> {
        let t = env.theme;
        let mut hits = Vec::new();
        let term = f.area();
        let bp = Breakpoint::of(term.width, term.height);
        let buf = f.buffer_mut();
        if area.width < TINY_W || area.height < TINY_H {
            let line = format!(
                "builds: {} tasks, {} running",
                self.tasks.len(),
                env.runs.active()
            );
            put(
                buf,
                area.x,
                area.y,
                &mid_trunc(&line, usize::from(area.width)),
                area.right(),
                t.dim,
            );
            return hits;
        }
        let tasks_focused = self.pane == Pane::Tasks && env.focused;
        // the cache row shows from the two-column layout up; C flips it either way
        let show_cache = (bp != Breakpoint::Compact) != self.cache_card;
        let open = self.current().is_some();
        if self.log_open && open {
            // the expanded log takes the whole body
            self.parts = vec![area];
            self.draw_log(buf, area, env, true, &mut hits);
            return hits;
        }
        let (list, column) = if bp == Breakpoint::Compact {
            if self.detail && open {
                (None, Some(area))
            } else {
                (Some(area), None)
            }
        } else {
            let w = if bp == Breakpoint::Full {
                TASKS_W_FULL
            } else {
                TASKS_W
            };
            let c = cols(area, &[(w, 0), (0, 1)]);
            (Some(c[0]), Some(c[1]))
        };
        self.parts = list.into_iter().chain(column).collect();
        if let Some(r) = list {
            self.draw_tasks(buf, r, env, tasks_focused, &mut hits);
        }
        if let Some(r) = column {
            self.draw_column(buf, r, env, show_cache, list.is_none(), &mut hits);
        }
        hits
    }
}

struct RowInfo {
    glyph: &'static str,
    style: Style,
    dur: String,
    dur_style: Style,
    errors: u32,
    hist: Hist,
}

fn wrap(s: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if !cur.is_empty() && str_width(&cur) + 1 + str_width(word) > width {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn hit_of(id: &HitId) -> Option<Hit> {
    match id {
        HitId::Row { list: 0, index } => Some(Hit::Task(*index)),
        HitId::Row { list: 1, index } => Some(Hit::Problem(*index)),
        HitId::Scroll(1) => Some(Hit::Log),
        _ => None,
    }
}

fn env_of<'a>(ui: &'a Ui) -> Env<'a> {
    Env {
        runs: ui.runs,
        theme: &ui.theme,
        now: ui.now,
        epoch: ui.epoch,
        focused: ui.focused,
        motion: ui.motion,
    }
}

impl View for BuildsView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        let env = env_of(ui);
        let mut acts = Vec::new();
        let changed = match msg {
            Msg::Key(k) => self.on_key(*k, &env, &mut acts),
            Msg::Mouse(m, hit) => self.on_mouse(*m, hit.as_ref().and_then(hit_of), &env),
            Msg::Shown => self.on_shown(&mut acts),
            Msg::Focus(on) => *on,
            Msg::Data(Data::Run(ev)) => self.on_run_event(ev),
            Msg::Data(Data::RunTick) => env.runs.active() > 0,
            Msg::Paste(_) | Msg::Hidden | Msg::Tick | Msg::Data(_) => false,
        };
        for a in acts {
            fx.list.push(match a {
                Act::Run(r) => Effect::Run(r),
                Act::Toast(s) => Effect::Toast(Toast::Ok(s)),
                Act::Warn(s) => Effect::Toast(Toast::Warn(s)),
                Act::Clipboard(s) => Effect::Clipboard(s),
            });
        }
        changed
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let env = env_of(ui);
        let mut map = HitMap::default();
        self.parts.clear();
        let hits = self.draw_core(f, area, &env);
        for r in &self.parts {
            map.part(*r);
        }
        for (rect, hit) in hits {
            map.push(
                rect,
                match hit {
                    Hit::Task(index) => HitId::Row { list: 0, index },
                    Hit::Problem(index) => HitId::Row { list: 1, index },
                    Hit::Log => HitId::Scroll(1),
                },
            );
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        BuildsView::deadline(self, &env_of(ui))
    }

    fn hint(&self, ui: &Ui) -> Hint {
        BuildsView::hint(self, &env_of(ui))
    }

    fn status(&self, ui: &Ui, _up: Option<Duration>) -> HeaderStatus {
        let mut s = HeaderStatus::default();
        let n = self.tasks.len();
        if n > 0 {
            s.left = Some((
                format!("{n} {}", if n == 1 { "task" } else { "tasks" }),
                Tone::Dim,
            ));
        }
        let running = ui.runs.active();
        if running > 0 {
            s.top
                .push(Seg::kv("running", Tone::Accent, running.to_string()));
        }
        if let Some(rate) = cache_hit_today(ui.runs, &self.tasks) {
            s.top.push(Seg::kv(
                "cache hit",
                Tone::Text,
                format!("{:.0}% today", rate * 100.0),
            ));
        }
        for t in &self.tasks {
            let tool = tool_of(&t.group);
            if !s.sub.iter().any(|x| x == tool) {
                s.sub.push(tool.to_owned());
            }
        }
        if !s.sub.is_empty() {
            s.sub_key = Some("tools");
        }
        s
    }
}

// what the cache line says when nothing has run yet: off by default, else what is wired
fn cache_idle_text(off: bool, tools: &[&str]) -> String {
    if off {
        "off (opt-in): only the user turns it on, in their own terminal".to_owned()
    } else if tools.is_empty() {
        "no cache tools detected".to_owned()
    } else {
        format!("wired: {}", tools.join(", "))
    }
}

// the share of cache lookups that hit over the last day's runs of the listed tasks; None without any lookup
fn cache_hit_today(runs: &RunManager, tasks: &[Task]) -> Option<f64> {
    let since = now_secs().saturating_sub(DAY_SECS);
    runs.with_history(|h| {
        let (hit, miss) = tasks
            .iter()
            .flat_map(|t| h.runs(&t.id))
            .filter(|r| r.ts >= since)
            .fold((0u64, 0u64), |a, r| {
                (a.0 + r.cache_hits, a.1 + r.cache_misses)
            });
        (hit + miss > 0).then(|| hit as f64 / (hit + miss) as f64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::symlink;
    use crate::{config::Dirs, run::Summary, tui::theme::Depth};
    use crossbeam_channel::{Receiver, bounded, unbounded};
    use ratatui::{Terminal, backend::TestBackend, crossterm::event::KeyEventState};
    use std::{fs, path::Path, time::Duration};

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c))
    }

    struct Rig {
        runs: RunManager,
        events: Receiver<RunEvent>,
        dir: PathBuf,
        theme: Theme,
        epoch: Instant,
    }

    impl Rig {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("proj-builds-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let (etx, events) = unbounded();
            let (wtx, _wrx) = bounded(1);
            Self {
                runs: RunManager::new(Dirs::under(&dir.join("home")), etx, wtx),
                events,
                dir,
                theme: Theme::new(Depth::True),
                epoch: Instant::now(),
            }
        }

        fn env(&self, focused: bool) -> Env<'_> {
            Env {
                runs: &self.runs,
                theme: &self.theme,
                now: Instant::now(),
                epoch: self.epoch,
                focused,
                motion: crate::settings::Motion::Off,
            }
        }

        // a program named cargo that is really sh, so the cargo parser is chosen without writing an executable
        fn cargo(&self, script: &str) -> Vec<String> {
            let bin = self.dir.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let link = bin.join("cargo");
            if !link.exists() {
                symlink("/bin/sh", &link).unwrap();
            }
            vec![link.display().to_string(), "-c".into(), script.into()]
        }

        fn finish(&self) -> Summary {
            loop {
                match self
                    .events
                    .recv_timeout(Duration::from_secs(60))
                    .expect("a run finishes")
                {
                    RunEvent::Finished(_, s) => return s,
                    _ => continue,
                }
            }
        }
    }

    fn task(group: &str, name: &str, argv: Vec<String>, cwd: &Path) -> Task {
        let id = argv.join(" ");
        Task {
            id,
            group: group.into(),
            name: name.into(),
            argv,
            cwd: cwd.to_path_buf(),
        }
    }

    fn sample_tasks(cwd: &Path) -> Vec<Task> {
        vec![
            task("cargo", "build", vec!["cargo".into(), "build".into()], cwd),
            task("cargo", "test", vec!["cargo".into(), "test".into()], cwd),
            task(
                "pnpm",
                "lint",
                vec!["pnpm".into(), "run".into(), "lint".into()],
                cwd,
            ),
            task(
                "make",
                "release",
                vec!["make".into(), "release".into()],
                cwd,
            ),
        ]
    }

    fn view_with(f: &Rig) -> BuildsView {
        let mut v = BuildsView::new(Some(f.dir.clone()));
        v.on_run_event(&RunEvent::Tasks(sample_tasks(&f.dir)));
        v
    }

    fn render(
        v: &mut BuildsView,
        f: &Rig,
        w: u16,
        h: u16,
        focused: bool,
    ) -> (Vec<String>, Vec<(Rect, Hit)>) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut hits = Vec::new();
        term.draw(|fr| {
            let area = fr.area();
            hits = v.draw_core(fr, area, &f.env(focused));
        })
        .unwrap();
        let buf = term.backend().buffer().clone();
        let rows = (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        (rows, hits)
    }

    fn press(v: &mut BuildsView, f: &Rig, k: KeyEvent) -> Vec<Act> {
        let mut acts = Vec::new();
        v.on_key(k, &f.env(true), &mut acts);
        acts
    }

    #[test]
    fn shown_requests_detection_once() {
        let f = Rig::new("shown");
        let mut v = BuildsView::new(Some(f.dir.clone()));
        let mut acts = Vec::new();
        assert!(v.on_shown(&mut acts));
        assert_eq!(
            acts,
            vec![Act::Run(RunReq::Detect {
                root: f.dir.clone()
            })]
        );
        let mut again = Vec::new();
        assert!(!v.on_shown(&mut again));
        assert!(again.is_empty());
        let mut none = BuildsView::new(None);
        let mut acts = Vec::new();
        none.on_shown(&mut acts);
        assert!(acts.is_empty());
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn arrows_move_through_tasks_in_group_order_and_clamp() {
        let f = Rig::new("nav");
        let mut v = view_with(&f);
        assert_eq!(v.sel, 0);
        press(&mut v, &f, key(KeyCode::Down));
        press(&mut v, &f, ch('j'));
        assert_eq!(v.current().unwrap().name, "lint");
        press(&mut v, &f, key(KeyCode::End));
        assert_eq!(v.current().unwrap().name, "release");
        press(&mut v, &f, ch('j'));
        assert_eq!(v.current().unwrap().name, "release");
        press(&mut v, &f, key(KeyCode::Home));
        assert_eq!(v.sel, 0);
        press(&mut v, &f, ch('k'));
        assert_eq!(v.sel, 0);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn enter_starts_the_selected_task_with_its_command_and_cwd() {
        let f = Rig::new("enter");
        let mut v = view_with(&f);
        press(&mut v, &f, ch('j'));
        let acts = press(&mut v, &f, key(KeyCode::Enter));
        assert_eq!(
            acts,
            vec![Act::Run(RunReq::Start {
                task: "cargo test".into(),
                argv: vec!["cargo".into(), "test".into()],
                cwd: f.dir.clone(),
                env_cache: false
            })]
        );
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_held_enter_never_starts_a_run() {
        let f = Rig::new("repeat");
        let mut v = view_with(&f);
        let mut k = key(KeyCode::Enter);
        k.kind = KeyEventKind::Repeat;
        assert!(press(&mut v, &f, k).is_empty());
        let mut x = ch('x');
        x.kind = KeyEventKind::Repeat;
        assert!(press(&mut v, &f, x).is_empty());
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn x_cancels_the_active_run_and_warns_when_there_is_none() {
        let f = Rig::new("cancel");
        let mut v = view_with(&f);
        assert_eq!(
            press(&mut v, &f, ch('x')),
            vec![Act::Warn("nothing is running".into())]
        );
        let id = f
            .runs
            .handle(RunReq::Start {
                task: "cargo build".into(),
                argv: vec!["sleep".into(), "30".into()],
                cwd: f.dir.clone(),
                env_cache: false,
            })
            .unwrap();
        assert_eq!(
            press(&mut v, &f, ch('x')),
            vec![Act::Run(RunReq::Cancel(id))]
        );
        f.runs.cancel(id);
        f.runs.cancel(id);
        f.finish();
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn enter_on_a_running_task_focuses_it_instead_of_starting_again() {
        let f = Rig::new("running");
        let mut v = view_with(&f);
        let id = f
            .runs
            .handle(RunReq::Start {
                task: "cargo build".into(),
                argv: vec!["sleep".into(), "30".into()],
                cwd: f.dir.clone(),
                env_cache: false,
            })
            .unwrap();
        let acts = press(&mut v, &f, key(KeyCode::Enter));
        assert!(acts.is_empty());
        f.runs.cancel(id);
        f.runs.cancel(id);
        f.finish();
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn rerun_discover_and_detect_keys_emit_their_requests() {
        let f = Rig::new("keys");
        let mut v = view_with(&f);
        assert_eq!(
            press(&mut v, &f, ch('R')),
            vec![Act::Run(RunReq::Rerun("cargo build".into()))]
        );
        assert_eq!(
            press(&mut v, &f, ch('D')),
            vec![
                Act::Run(RunReq::Discover {
                    root: f.dir.clone()
                }),
                Act::Toast("discovering gradle tasks and bazel targets".into())
            ]
        );
        assert_eq!(
            press(&mut v, &f, ch('r')),
            vec![Act::Run(RunReq::Detect {
                root: f.dir.clone()
            })]
        );
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_filter_narrows_live_keeps_on_enter_and_clears_on_escape() {
        let f = Rig::new("filter");
        let mut v = view_with(&f);
        press(&mut v, &f, ch('/'));
        assert!(v.hint(&f.env(true)).captures_text);
        for c in "lint".chars() {
            press(&mut v, &f, ch(c));
        }
        assert_eq!(v.visible(), vec![2]);
        assert_eq!(v.current().unwrap().name, "lint");
        press(&mut v, &f, key(KeyCode::Enter));
        assert!(!v.hint(&f.env(true)).captures_text);
        assert_eq!(v.filter, "lint");
        press(&mut v, &f, ch('j'));
        assert_eq!(v.current().unwrap().name, "lint");
        press(&mut v, &f, key(KeyCode::Esc));
        assert!(v.filter.is_empty());
        assert_eq!(v.visible().len(), 4);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn typing_into_the_filter_does_not_trigger_commands() {
        let f = Rig::new("typing");
        let mut v = view_with(&f);
        press(&mut v, &f, ch('/'));
        for c in "xRDe".chars() {
            assert!(press(&mut v, &f, ch(c)).is_empty());
        }
        assert_eq!(v.typed, "xRDe");
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_new_task_list_keeps_the_selection_by_id() {
        let f = Rig::new("retain");
        let mut v = view_with(&f);
        press(&mut v, &f, key(KeyCode::End));
        let mut more = sample_tasks(&f.dir);
        more.insert(
            0,
            task(
                "cargo",
                "clippy",
                vec!["cargo".into(), "clippy".into()],
                &f.dir,
            ),
        );
        v.on_run_event(&RunEvent::Tasks(more));
        assert_eq!(v.current().unwrap().name, "release");
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn cache_notices_become_a_header_row_and_failures_name_the_reason() {
        let f = Rig::new("notice");
        let mut v = view_with(&f);
        v.on_run_event(&RunEvent::CacheEnv(Ok(vec![
            "build cache off: not signed in".into(),
        ])));
        let (rows, _) = render(&mut v, &f, 120, 30, true);
        assert!(
            rows.iter()
                .any(|r| r.contains("build cache off: not signed in"))
        );
        v.on_run_event(&RunEvent::CacheEnv(Err("plan".into())));
        assert_eq!(v.notices, vec!["build cache off: plan".to_owned()]);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_cache_line_says_off_when_the_cache_is_not_enabled() {
        assert!(cache_idle_text(true, &[]).starts_with("off (opt-in)"));
        assert!(cache_idle_text(true, &["go"]).starts_with("off (opt-in)"));
        assert_eq!(cache_idle_text(false, &[]), "no cache tools detected");
        assert_eq!(cache_idle_text(false, &["go", "nx"]), "wired: go, nx");
    }

    #[test]
    fn a_long_cache_notice_wraps_in_the_list_and_never_cuts_in_the_middle() {
        let f = Rig::new("notice-wrap");
        let mut v = view_with(&f);
        v.on_run_event(&RunEvent::CacheEnv(Err(
            "not signed in; run `proj login`".into()
        )));
        let (rows, _) = render(&mut v, &f, 120, 34, true);
        let list: Vec<String> = rows
            .iter()
            .map(|r| r.chars().take(46).collect::<String>())
            .collect();
        assert!(
            list.iter()
                .any(|r| r.contains("build cache off: not signed in;"))
                && list.iter().any(|r| r.contains("login`")),
            "the whole sentence is on screen across rows: {list:?}"
        );
        assert!(
            !list.iter().any(|r| r.contains('…')),
            "no ellipsis when the text wraps: {list:?}"
        );
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        let all = rows.join("\n");
        assert!(all.contains("build cache off: not"), "{all}");
        assert!(rows.iter().any(|r| r.contains("login`")), "{all}");
    }

    // the column a string starts at, in cells
    fn col(row: &str, needle: &str) -> Option<usize> {
        row.find(needle).map(|b| row[..b].chars().count())
    }

    fn is_edge(c: Option<&char>) -> bool {
        c.is_some_and(|c| "╭╮╰╯│".contains(*c))
    }

    #[test]
    fn the_idle_layout_at_135x30_is_a_task_box_beside_the_detail_over_the_log() {
        let f = Rig::new("idle");
        let mut v = view_with(&f);
        let (rows, hits) = render(&mut v, &f, 135, 30, true);
        assert!(
            rows[0].starts_with("╭─ Tasks") && rows[0].contains("/ filter"),
            "the task box carries its filter hint in the border: {}",
            rows[0]
        );
        assert_eq!(col(&rows[0], "╭─ cargo build"), Some(46), "{}", rows[0]);
        assert!(
            rows[0].contains("not run yet"),
            "the detail box carries the run state: {}",
            rows[0]
        );
        assert_eq!(
            col(&rows[1], "CARGO"),
            Some(2),
            "groups are headed by the tool, straight under the border: {}",
            rows[1]
        );
        assert!(
            rows[2].contains("▌") && rows[2].contains("build"),
            "{}",
            rows[2]
        );
        assert!(
            rows[2].contains('·') && rows[2].contains('—'),
            "a task never run shows a dot and a dash: {}",
            rows[2]
        );
        assert!(
            rows.iter().any(|r| r.contains("PNPM")) && rows.iter().any(|r| r.contains("release"))
        );
        assert!(
            rows[1].contains("command") && rows[1].contains("cargo build · ."),
            "the command and its folder: {}",
            rows[1]
        );
        assert!(rows[2].contains(" cache     "), "{}", rows[2]);
        assert!(
            rows[3].contains("last run") && rows[3].contains('—'),
            "{}",
            rows[3]
        );
        assert!(rows[5].contains("enter runs it"), "{}", rows[5]);
        assert!(
            rows[9].contains("╭─ Log") && rows[9].contains("cargo build"),
            "the log starts under the 9-row detail box: {}",
            rows[9]
        );
        assert!(rows.iter().any(|r| r.contains("no output yet")));
        assert_eq!(
            hits.iter()
                .filter(|(_, h)| matches!(h, Hit::Task(_)))
                .count(),
            4
        );
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_80_column_layout_drops_the_cache_row() {
        let f = Rig::new("idle80");
        let mut v = view_with(&f);
        v.detail = true;
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        assert!(
            rows[0].starts_with("╭─ cargo build") && rows[0].contains("not run yet"),
            "{}",
            rows[0]
        );
        assert!(!rows.iter().any(|r| r.contains(" cache     ")));
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_boxes_tile_the_body_exactly_at_every_breakpoint() {
        let f = Rig::new("tiling");
        let mut v = view_with(&f);
        // width, height, the column where the detail box starts, whether the detail is open
        let cases = [
            (135, 30, Some(46), false),
            (180, 45, Some(56), false),
            (100, 24, None, false),
            (100, 24, None, true),
        ];
        for (w, h, split, detail) in cases {
            v.detail = detail;
            let (rows, _) = render(&mut v, &f, w, h, true);
            assert_eq!(rows.len(), usize::from(h));
            for (y, r) in rows.iter().enumerate() {
                let cells: Vec<char> = r.chars().collect();
                assert!(
                    cells.len() == usize::from(w)
                        && is_edge(cells.first())
                        && is_edge(cells.last()),
                    "{w}x{h} row {y} reaches both sides: {r}"
                );
                if let Some(s) = split {
                    assert!(
                        is_edge(cells.get(s - 1)) && is_edge(cells.get(s)),
                        "{w}x{h} row {y} has the two columns side by side: {r}"
                    );
                }
            }
            assert!(
                rows[usize::from(h) - 1].chars().all(|c| "╰╯─".contains(c)),
                "{w}x{h} the bottom row is all border: {}",
                rows[usize::from(h) - 1]
            );
        }
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_wide_layout_adds_history_sparks_and_the_cache_line() {
        let f = Rig::new("wide");
        let mut v = BuildsView::new(Some(f.dir.clone()));
        let mut tasks = sample_tasks(&f.dir);
        tasks[0].argv = vec!["sh".into(), "-c".into(), "sleep 0.05; echo built".into()];
        tasks[0].id = "slow build".into();
        v.on_run_event(&RunEvent::Tasks(tasks));
        let Some(Act::Run(req)) = press(&mut v, &f, key(KeyCode::Enter)).into_iter().next() else {
            panic!("starts")
        };
        f.runs.handle(req);
        assert!(f.finish().ok);
        let (rows, _) = render(&mut v, &f, 120, 30, true);
        let all = rows.join("\n");
        let build = rows
            .iter()
            .find(|r| r.contains("▌"))
            .expect("the selected row");
        let list: String = build.chars().take(usize::from(TASKS_W)).collect();
        assert!(
            list.contains('✓') && list.contains("0s"),
            "the last result and its duration: {list}"
        );
        assert!(
            list.contains('█'),
            "a history spark of the last runs: {list}"
        );
        assert!(
            all.contains(" cache     "),
            "wide screens show the cache line:\n{all}"
        );
        assert!(
            all.contains("history") || all.contains("wired") || all.contains("no cache tools"),
            "{all}"
        );
        assert!(all.contains("✓ "), "{all}");
        assert!(
            all.contains("Log") && all.contains("following") && all.contains("built"),
            "the log follows:\n{all}"
        );
        assert!(
            rows[7].contains("enter run") && rows[7].contains("e first error"),
            "the key line closes the detail box: {}",
            rows[7]
        );
        press(&mut v, &f, ch('C'));
        let (rows, _) = render(&mut v, &f, 120, 30, true);
        assert!(
            !rows.join("\n").contains(" cache     "),
            "C hides the cache line"
        );
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn l_expands_the_log_to_the_full_width_and_the_tail_scrolls_under_the_pointer() {
        let f = Rig::new("fulllog");
        let script = "i=1; while [ $i -le 80 ]; do echo \"row $i\"; i=$((i+1)); done";
        let mut v = BuildsView::new(Some(f.dir.clone()));
        v.on_run_event(&RunEvent::Tasks(vec![Task {
            id: "sh".into(),
            group: "sh".into(),
            name: "rows".into(),
            argv: vec!["sh".into(), "-c".into(), script.into()],
            cwd: f.dir.clone(),
        }]));
        let Some(Act::Run(req)) = press(&mut v, &f, key(KeyCode::Enter)).into_iter().next() else {
            panic!("starts")
        };
        f.runs.handle(req);
        f.finish();
        let (rows, hits) = render(&mut v, &f, 120, 30, true);
        assert!(
            rows.iter().any(|r| r.contains("row 80")),
            "the tail follows the newest line"
        );
        let (_, log) = hits
            .iter()
            .find(|(_, h)| *h == Hit::Log)
            .copied()
            .expect("the log is a region");
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 60,
            row: 20,
            modifiers: KeyModifiers::NONE,
        };
        assert!(v.on_mouse(wheel, Some(log), &f.env(true)));
        let (rows, _) = render(&mut v, &f, 120, 30, true);
        assert!(
            !rows.iter().any(|r| r.contains("row 80")),
            "the wheel scrolled the tail"
        );
        assert!(rows.iter().any(|r| r.contains("f follows")));
        press(&mut v, &f, ch('f'));
        assert_eq!(v.log_end, None, "f follows again");
        press(&mut v, &f, ch('l'));
        let (rows, _) = render(&mut v, &f, 120, 30, true);
        assert!(
            !rows.iter().any(|r| r.contains("/ filter")),
            "the full log hides the list"
        );
        assert!(rows.iter().any(|r| r.contains("╭─ Log 80")));
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_cargo_run_shows_its_problem_summary_and_log() {
        let f = Rig::new("failed");
        let argv = f.cargo("echo '   Compiling a v1.0.0'; echo 'warning: unused variable'; echo '  --> src/cli.rs:12:5'; echo 'error[E0308]: mismatched types'; echo '  --> src/net/quic.rs:2:5'; exit 101");
        let mut v = BuildsView::new(Some(f.dir.clone()));
        let t = Task {
            id: "cargo build".into(),
            group: "cargo".into(),
            name: "build".into(),
            argv: argv.clone(),
            cwd: f.dir.clone(),
        };
        v.on_run_event(&RunEvent::Tasks(vec![t]));
        let acts = press(&mut v, &f, key(KeyCode::Enter));
        let Some(Act::Run(req)) = acts.into_iter().next() else {
            panic!("Enter starts the run")
        };
        f.runs.handle(req);
        let s = f.finish();
        assert_eq!((s.code, s.errors, s.warnings), (101, 1, 1));
        let (rows, hits) = render(&mut v, &f, 80, 24, true);
        let all = rows.join("\n");
        assert!(all.contains("✗ exit 101"), "{all}");
        assert!(all.contains("failed in"), "{all}");
        assert!(all.contains("Problems 2"), "{all}");
        assert!(
            all.contains("✗ src/net/quic.rs:2:5  mismatched types"),
            "{all}"
        );
        assert!(all.contains("! src/cli.rs:12:5  unused variable"), "{all}");
        assert!(all.contains("Log"), "{all}");
        assert!(hits.iter().any(|(_, h)| matches!(h, Hit::Problem(1))));
        assert!(rows.iter().any(|r| r.contains("1 err")), "{all}");
        assert!(
            rows.iter()
                .all(|r| is_edge(r.chars().next().as_ref()) && is_edge(r.chars().last().as_ref())),
            "the stacked boxes tile the column to both edges: {all}"
        );
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[cfg(unix)]
    #[test]
    fn e_opens_a_snippet_around_the_first_error_and_escape_closes_it() {
        let f = Rig::new("snippet");
        fs::create_dir_all(f.dir.join("src/net")).unwrap();
        fs::write(
            f.dir.join("src/net/quic.rs"),
            "a\nb\nlet x = foo(1u8);\nd\ne\n",
        )
        .unwrap();
        let argv = f.cargo(
            "echo 'error[E0308]: mismatched types'; echo '  --> src/net/quic.rs:3:9'; exit 1",
        );
        let mut v = BuildsView::new(Some(f.dir.clone()));
        v.on_run_event(&RunEvent::Tasks(vec![Task {
            id: "cargo build".into(),
            group: "cargo".into(),
            name: "build".into(),
            argv,
            cwd: f.dir.clone(),
        }]));
        let Some(Act::Run(req)) = press(&mut v, &f, key(KeyCode::Enter)).into_iter().next() else {
            panic!("starts")
        };
        f.runs.handle(req);
        f.finish();
        assert!(press(&mut v, &f, ch('e')).is_empty());
        let s = v.snippet.clone().expect("a snippet opened");
        assert_eq!((s.hit, s.col, s.first), (3, Some(9), 1));
        let (rows, _) = render(&mut v, &f, 100, 30, true);
        let all = rows.join("\n");
        assert!(all.contains("let x = foo(1u8);"), "{all}");
        assert!(all.contains("o open  Esc close"), "{all}");
        assert!(all.contains("^"), "{all}");
        press(&mut v, &f, key(KeyCode::Esc));
        assert!(v.snippet.is_none());
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn e_warns_when_there_is_nothing_to_jump_to() {
        let f = Rig::new("nojump");
        let mut v = view_with(&f);
        assert_eq!(
            press(&mut v, &f, ch('e')),
            vec![Act::Warn("no problems to jump to".into())]
        );
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_expanded_log_scrolls_and_searches() {
        let f = Rig::new("log");
        let script = "i=1; while [ $i -le 200 ]; do echo \"line $i\"; i=$((i+1)); done";
        let mut v = BuildsView::new(Some(f.dir.clone()));
        v.on_run_event(&RunEvent::Tasks(vec![Task {
            id: "sh".into(),
            group: "sh".into(),
            name: "lines".into(),
            argv: vec!["sh".into(), "-c".into(), script.into()],
            cwd: f.dir.clone(),
        }]));
        let Some(Act::Run(req)) = press(&mut v, &f, key(KeyCode::Enter)).into_iter().next() else {
            panic!("starts")
        };
        f.runs.handle(req);
        f.finish();
        press(&mut v, &f, ch('l'));
        assert!(v.log_open);
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        assert!(rows.iter().any(|r| r.contains("line 200")));
        assert!(rows.iter().any(|r| r.contains("╭─ Log 200")));
        press(&mut v, &f, key(KeyCode::PageUp));
        press(&mut v, &f, key(KeyCode::PageUp));
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        assert!(!rows.iter().any(|r| r.contains("line 200")));
        press(&mut v, &f, key(KeyCode::End));
        assert_eq!(v.log_end, None);
        press(&mut v, &f, ch('/'));
        for c in "line 42".chars() {
            press(&mut v, &f, ch(c));
        }
        press(&mut v, &f, key(KeyCode::Enter));
        assert_eq!(v.search, "line 42");
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        assert!(
            rows.iter().any(|r| r.contains("line 42")),
            "{}",
            rows.join("\n")
        );
        press(&mut v, &f, key(KeyCode::Esc));
        assert!(!v.log_open);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn every_size_and_depth_lays_out_without_panics_or_control_characters() {
        let f = Rig::new("sizes");
        let argv = f.cargo(
            "echo '   Compiling a v1.0.0'; echo 'error: bad'; echo '  --> src/a.rs:1:1'; exit 1",
        );
        let mut v = BuildsView::new(Some(f.dir.clone()));
        let mut tasks = sample_tasks(&f.dir);
        tasks[0].argv = argv;
        v.on_run_event(&RunEvent::Tasks(tasks));
        let Some(Act::Run(req)) = press(&mut v, &f, key(KeyCode::Enter)).into_iter().next() else {
            panic!("starts")
        };
        f.runs.handle(req);
        f.finish();
        for (w, h) in [
            (80, 24),
            (120, 40),
            (200, 50),
            (60, 20),
            (59, 20),
            (30, 8),
            (36, 8),
            (10, 3),
        ] {
            for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
                let theme = Theme::new(depth);
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|fr| {
                    let area = fr.area();
                    let env = Env {
                        runs: &f.runs,
                        theme: &theme,
                        now: Instant::now(),
                        epoch: f.epoch,
                        focused: true,
                        motion: crate::settings::Motion::Off,
                    };
                    v.draw_core(fr, area, &env);
                })
                .unwrap();
                let buf = term.backend().buffer();
                for y in 0..h {
                    for x in 0..w {
                        assert!(
                            !buf[(x, y)].symbol().chars().any(char::is_control),
                            "{w}x{h} {depth:?}"
                        );
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn narrow_terminals_show_one_panel_and_enter_switches_to_the_detail() {
        let f = Rig::new("narrow");
        let mut v = view_with(&f);
        let (rows, _) = render(&mut v, &f, 50, 20, true);
        assert!(
            rows[0].starts_with("╭─ Tasks") && rows[0].contains("/ filter"),
            "{}",
            rows[0]
        );
        assert!(!rows.iter().any(|r| r.contains("not run yet")));
        v.detail = true;
        let (rows, _) = render(&mut v, &f, 50, 20, true);
        assert!(rows[0].starts_with("╭─ cargo build"), "{}", rows[0]);
        press(&mut v, &f, key(KeyCode::Esc));
        assert!(!v.detail);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn tiny_areas_get_a_one_line_status() {
        let f = Rig::new("tiny");
        let mut v = view_with(&f);
        let (rows, hits) = render(&mut v, &f, 30, 8, true);
        assert_eq!(rows[0], "builds: 4 tasks, 0 running");
        assert!(hits.is_empty());
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn an_empty_project_explains_itself_and_a_missing_root_says_no_local_copy() {
        let f = Rig::new("empty");
        let mut v = BuildsView::new(Some(f.dir.clone()));
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        assert!(rows.iter().any(|r| r.contains("detecting tasks")));
        v.on_run_event(&RunEvent::Tasks(Vec::new()));
        let (rows, _) = render(&mut v, &f, 80, 24, true);
        assert!(rows.iter().any(|r| r.contains("no tasks found")));
        let mut none = BuildsView::new(None);
        let (rows, _) = render(&mut none, &f, 80, 24, true);
        assert!(rows.iter().any(|r| r.contains("no local copy")));
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn a_click_selects_the_row_under_the_pointer_and_the_wheel_moves_the_selection() {
        let f = Rig::new("mouse");
        let mut v = view_with(&f);
        let (_, hits) = render(&mut v, &f, 80, 24, true);
        let (_, third) = hits
            .iter()
            .find(|(_, h)| *h == Hit::Task(2))
            .copied()
            .unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        assert!(v.on_mouse(click, Some(third), &f.env(true)));
        assert_eq!(v.sel, 2);
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        v.on_mouse(wheel, None, &f.env(true));
        assert_eq!(v.sel, 1);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn deadlines_exist_only_while_focused_and_a_run_is_alive() {
        let f = Rig::new("deadline");
        let v = view_with(&f);
        assert_eq!(v.deadline(&f.env(true)), None);
        let id = f
            .runs
            .handle(RunReq::Start {
                task: "cargo build".into(),
                argv: vec!["sleep".into(), "30".into()],
                cwd: f.dir.clone(),
                env_cache: false,
            })
            .unwrap();
        let env = f.env(true);
        let d = v.deadline(&env).expect("a running build animates");
        assert!(d > env.now && d <= env.now + SPIN);
        assert_eq!(v.deadline(&f.env(false)), None);
        assert!(v.hint(&env).busy);
        f.runs.cancel(id);
        f.runs.cancel(id);
        f.finish();
        assert_eq!(v.deadline(&f.env(true)), None);
        assert!(!v.hint(&f.env(true)).busy);
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn the_keymap_documents_every_footer_key() {
        let f = Rig::new("keymap");
        let v = view_with(&f);
        let keys: Vec<&str> = keymap().iter().map(|k| k.1).collect();
        for (k, _) in v.hint(&f.env(true)).keys.into_iter().chain(RUN_KEYS) {
            if k == "↑↓" {
                continue;
            }
            assert!(keys.contains(&k), "{k} is not in the keymap");
        }
        let _ = fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn wrap_breaks_on_words() {
        assert_eq!(wrap("one two three", 7), vec!["one two", "three"]);
        assert!(wrap("", 5).is_empty());
    }
}
