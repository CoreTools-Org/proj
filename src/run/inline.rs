// `proj run`: an inline viewport with structured progress when a person is watching, plain passthrough otherwise

use super::{
    Exit, Line, Live, Problem, RunHandle, Runner, Spawn, StdinMode, Summary,
    cachestat::Probe,
    frust,
    history::{self, History, task_key},
    parse::{self, Kind, Sev, generic},
    shell, spawn_code,
};
use crate::{
    cloud::buildcache::{self, Wiring},
    config::Dirs,
    tui::{
        anim::{self, SPINNER},
        theme::{Depth, Theme},
        widgets::{Fill, bar, mid_trunc, put, put_right, str_width, sweep},
    },
};
use crossbeam_channel::{Receiver, bounded, never, select};
use ratatui::{
    Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    buffer::Buffer,
    crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    },
    layout::Rect,
    style::Style,
    text::{Line as TextLine, Span},
    widgets::{Block, BorderType, Padding, Widget},
};
use rustix::process::{Pid, Signal, kill_process};
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const VIEW_ROWS: u16 = 6;
// how long the build cache setup may delay the command before it runs uncached
const CACHE_BUDGET: Duration = Duration::from_millis(800);
const TAIL_ON_FAILURE: usize = 20;
const STREAM_BATCH: usize = 200;
const WARNINGS_PRINTED: usize = 10;
const CARD_PROBLEMS: usize = 4;
const CARD_WIDTH: u16 = 100;
type Term = Terminal<CrosstermBackend<io::Stdout>>;

#[derive(Clone, Copy, Debug, Default)]
pub struct Opts {
    // never wrap, even on a terminal
    pub plain: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    // the command owns the terminal; proj prints nothing
    Passthrough,
    // known build tool: proj owns the keys, the command gets no stdin
    Structured,
    // unknown command: output is wrapped but stdin goes to the command and proj reads no keys
    Interactive,
}

const SHELLS_AND_PAGERS: [&str; 24] = [
    "sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "nu", "vi", "vim", "nvim", "nano", "emacs",
    "micro", "hx", "less", "more", "man", "top", "htop", "btop", "watch", "ssh", "mosh",
];
const INTERPRETERS: [&str; 9] = [
    "python", "python3", "node", "ruby", "irb", "lua", "perl", "php", "deno",
];
const CONTAINER_TOOLS: [&str; 4] = ["docker", "podman", "kubectl", "nerdctl"];

// commands that need a real terminal on their output: shells, editors, pagers, REPLs and `docker run -it`
fn takes_terminal(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let name = Path::new(first)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(first);
    let rest = &argv[1..];
    if SHELLS_AND_PAGERS.contains(&name)
        || matches!(name, "telnet" | "psql" | "mysql" | "sqlite3" | "ghci" | "R")
    {
        return true;
    }
    if INTERPRETERS.iter().any(|i| name.starts_with(i)) && rest.iter().all(|a| a.starts_with('-')) {
        return true;
    }
    CONTAINER_TOOLS.contains(&name)
        && rest.iter().any(|a| {
            matches!(
                a.as_str(),
                "-it" | "-ti" | "-dit" | "-i" | "-t" | "--interactive" | "--tty"
            )
        })
}

pub fn mode(argv: &[String], all_tty: bool, plain: bool) -> Mode {
    if plain || !all_tty || parse::prompts(argv) || takes_terminal(argv) {
        return Mode::Passthrough;
    }
    match parse::kind(argv) {
        Kind::Other => Mode::Interactive,
        _ => Mode::Structured,
    }
}

pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

// how far along a run is: from the parser's total, else from the usual unit count; None means unknown
pub fn ratio(live: &Live, median_units: Option<u64>) -> Option<f64> {
    if live.done == 0 {
        return None;
    }
    let r = match (live.total, median_units) {
        (Some(t), _) if t > 0 => live.done as f64 / t as f64,
        (_, Some(u)) if u > 0 => (live.done as f64 / u as f64).min(0.97),
        _ => return None,
    };
    Some(r.clamp(0.0, 1.0))
}

fn exit_code(st: ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    let code = st
        .code()
        .or_else(|| st.signal().map(|s| 128 + s))
        .unwrap_or(1);
    (code & 0xff) as u8
}

pub(super) struct CacheSetup {
    pub(super) wiring: Option<Wiring>,
    pub(super) notices: Vec<String>,
}

// the build cache setup, abandoned (and the command run uncached) if it takes longer than the budget
pub(super) fn cache_setup(cwd: &Path, show_notices: bool) -> CacheSetup {
    let none = CacheSetup {
        wiring: None,
        notices: Vec::new(),
    };
    let Ok(dirs) = Dirs::discover() else {
        return none;
    };
    let (tx, rx) = bounded(1);
    let root = cwd.to_path_buf();
    let started = thread::Builder::new()
        .name("proj-run-cache".into())
        .spawn(move || {
            // a missing account cannot wire the cache, and passthrough never prints cache notices
            if !show_notices
                && std::fs::symlink_metadata(dirs.config.join(crate::cloud::ACCOUNT_FILE))
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                let _ = tx.send(Ok(buildcache::Prepared {
                    wiring: None,
                    tools: Vec::new(),
                    notices: Vec::new(),
                }));
                return;
            }
            let _ = tx.send(crate::settings::load_default().and_then(|(central, _)| {
                buildcache::prepare(&dirs, &root, &central.build_defaults())
            }));
        });
    if started.is_err() {
        return none;
    }
    match rx.recv_timeout(CACHE_BUDGET) {
        Ok(Ok(p)) => CacheSetup {
            wiring: p.wiring,
            notices: p.notices,
        },
        Ok(Err(m)) => CacheSetup {
            wiring: None,
            notices: vec![m],
        },
        Err(_) => none,
    }
}

// runs the command with its own stdio and proj's process group, so a Ctrl-C reaches both
pub(super) fn passthrough(argv: &[String], env: &[(String, String)]) -> u8 {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).envs(env.iter().map(|(k, v)| (k, v)));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("proj: {}: {e}", argv[0]);
            return spawn_code(&e) as u8;
        }
    };
    let pid = Pid::from_child(&child);
    let finished = Arc::new(AtomicBool::new(false));
    // the terminal already delivers INT to the shared group; TERM and HUP sent to proj alone are passed on
    if let Ok(rx) = crate::sys::signal::signals() {
        let done = finished.clone();
        let _ = thread::Builder::new()
            .name("proj-run-signals".into())
            .spawn(move || {
                for s in rx.iter() {
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    let sig = match s {
                        libc::SIGTERM => Signal::TERM,
                        libc::SIGHUP => Signal::HUP,
                        _ => continue,
                    };
                    let _ = kill_process(pid, sig);
                }
            });
    }
    let status = child.wait();
    finished.store(true, Ordering::Release);
    match status {
        Ok(st) => exit_code(st),
        Err(e) => {
            eprintln!("proj: {}: {e}", argv[0]);
            1
        }
    }
}

pub struct Panel<'a> {
    pub title: &'a str,
    pub elapsed: Duration,
    pub eta: Option<Duration>,
    pub live: &'a Live,
    pub ratio: Option<f64>,
    pub tail: Option<&'a str>,
    pub hint: &'a str,
    pub spin: usize,
    pub stopping: bool,
    // 0..1 position of the indeterminate sweep
    pub phase: f32,
}

fn severity_style(sev: Option<Sev>, t: &Theme) -> Style {
    match sev {
        Some(Sev::Error) => t.err,
        Some(Sev::Warning) => t.warn,
        None => t.dim,
    }
}

// writes the pieces left to right and returns the column after the last one
fn put_all(buf: &mut Buffer, x: u16, y: u16, right: u16, parts: &[(String, Style)]) -> u16 {
    let mut cx = x;
    for (text, style) in parts {
        cx = put(buf, cx, y, text, right, *style);
    }
    cx
}

fn sep(v: &mut Vec<(String, Style)>, t: &Theme) {
    if !v.is_empty() {
        v.push(("  ".into(), t.dim));
    }
}

pub fn counters(live: &Live, t: &Theme) -> Vec<(String, Style)> {
    let mut v: Vec<(String, Style)> = Vec::new();
    if live.errors > 0 {
        sep(&mut v, t);
        v.push((format!("errors {}", live.errors), t.err));
    }
    if live.warnings > 0 {
        sep(&mut v, t);
        v.push((format!("warnings {}", live.warnings), t.warn));
    }
    if let Some((p, f, s)) = live.tests {
        sep(&mut v, t);
        v.push((format!("{p} passed"), t.ok));
        v.push((" ".into(), t.dim));
        v.push((format!("{f} failed"), if f > 0 { t.err } else { t.dim }));
        if s > 0 {
            v.push((format!(" {s} skipped"), t.dim));
        }
    }
    for (tool, hits, misses) in &live.cache {
        sep(&mut v, t);
        v.push((cache_text(tool, *hits, *misses), t.info));
    }
    v
}

pub fn cache_text(tool: &str, hits: u64, misses: u64) -> String {
    let total = hits + misses;
    if total == 0 {
        return format!("{tool} 0/0");
    }
    format!("{tool} {hits}/{total} ({}%)", hits * 100 / total)
}

pub fn draw_panel(buf: &mut Buffer, area: Rect, p: &Panel, t: &Theme) {
    if area.height < VIEW_ROWS || area.width < 12 {
        return;
    }
    let (x, right) = (area.x, area.right());
    let y = area.y;
    let after = put(buf, x, y, SPINNER[p.spin % SPINNER.len()], right, t.accent);
    put(
        buf,
        after + 1,
        y,
        &mid_trunc(p.title, usize::from(area.width) / 2),
        right,
        t.bold,
    );
    let mut meta = clock(p.elapsed);
    if let Some(e) = p.eta {
        meta = format!("ETA ~{}  {meta}", clock(e));
    }
    if p.stopping {
        meta = format!("stopping…  {meta}");
    }
    put_right(buf, area, y, &meta, t.dim);

    let count = match (p.live.total, p.live.done) {
        (Some(total), done) => format!("{done}/{total}"),
        (None, done) if done > 0 => done.to_string(),
        _ => String::new(),
    };
    let reserve = if count.is_empty() {
        0
    } else {
        str_width(&count) as u16 + 1
    };
    let track = Rect::new(x, y + 1, area.width.saturating_sub(reserve), 1);
    match p.ratio {
        Some(r) => bar(buf, track, r, t, &Fill::Gradient),
        None => sweep(buf, track, p.phase, t),
    }
    put_right(
        buf,
        Rect::new(x, y + 1, area.width, 1),
        y + 1,
        &count,
        t.dim,
    );

    let phase = if p.live.phase.is_empty() {
        "starting"
    } else {
        p.live.phase.as_str()
    };
    let cx = put(buf, x, y + 2, phase, right, t.accent);
    let room = usize::from(right.saturating_sub(cx + 2));
    put(
        buf,
        cx + 2,
        y + 2,
        &mid_trunc(&p.live.unit, room),
        right,
        t.dim,
    );

    put_all(buf, x, y + 3, right, &counters(p.live, t));
    if let Some(tail) = p.tail {
        let style = severity_style(generic::severity(tail), t);
        put(
            buf,
            x,
            y + 4,
            &mid_trunc(tail, usize::from(area.width)),
            right,
            style,
        );
    }
    put(buf, x, y + 5, p.hint, right, t.faint);
}

pub struct Card {
    pub title: String,
    pub ok: bool,
    pub cancelled: bool,
    pub code: i32,
    pub elapsed: Duration,
    pub median_ms: Option<u64>,
    pub units: u64,
    pub tests: Option<(u64, u64, u64)>,
    pub cache: Vec<(&'static str, u64, u64)>,
    pub warnings: u32,
    pub errors: u32,
    pub problems: Vec<Problem>,
    pub notices: Vec<String>,
    pub error: Option<String>,
}

impl Card {
    pub fn new(title: &str, s: &Summary, live: &Live, notices: &[String]) -> Self {
        Self {
            title: title.to_owned(),
            ok: s.ok,
            cancelled: s.cancelled,
            code: s.code,
            elapsed: s.elapsed,
            median_ms: s.median_ms,
            units: s.units,
            tests: s.tests,
            cache: s.cache.clone(),
            warnings: s.warnings,
            errors: s.errors,
            problems: live.problems.clone(),
            notices: notices.to_vec(),
            error: s.error.clone(),
        }
    }

    fn status(&self) -> String {
        if self.cancelled {
            return format!("✗ cancelled after {}", secs(self.elapsed));
        }
        let verb = if self.ok { "✓ passed" } else { "✗ failed" };
        match self.median_ms {
            Some(m) => format!(
                "{verb} in {} (median {})",
                secs(self.elapsed),
                secs(Duration::from_millis(m))
            ),
            None => format!("{verb} in {}", secs(self.elapsed)),
        }
    }

    // errors first, then warnings, as many as fit
    fn shown(&self) -> Vec<&Problem> {
        let mut v: Vec<&Problem> = self
            .problems
            .iter()
            .filter(|p| p.sev == Sev::Error)
            .collect();
        v.extend(self.problems.iter().filter(|p| p.sev == Sev::Warning));
        v.truncate(CARD_PROBLEMS);
        v
    }

    fn rows(&self, t: &Theme) -> Vec<Vec<(String, Style)>> {
        let mut rows = Vec::new();
        let mut stats = counters_for_card(self, t);
        if self.code != 0 {
            if !stats.is_empty() {
                stats.push(("  ".into(), t.dim));
            }
            stats.push((format!("exit code {}", self.code), t.dim));
        }
        if stats.is_empty() {
            stats.push(("no output parsed".into(), t.dim));
        }
        rows.push(stats);
        if let Some(e) = &self.error {
            rows.push(vec![(e.clone(), t.err)]);
        }
        for p in self.shown() {
            let (glyph, style) = if p.sev == Sev::Error {
                ("✗ ", t.err)
            } else {
                ("! ", t.warn)
            };
            let mut row = vec![(glyph.to_owned(), style)];
            if let Some(loc) = p.location() {
                row.push((format!("{loc}  "), t.bold));
            }
            row.push((p.msg.clone(), t.text));
            rows.push(row);
        }
        let more =
            (self.errors as usize + self.warnings as usize).saturating_sub(self.shown().len());
        if more > 0 {
            rows.push(vec![(format!("+{more} more"), t.dim)]);
        }
        for n in &self.notices {
            rows.push(vec![(n.clone(), t.dim)]);
        }
        rows
    }

    pub fn height(&self, t: &Theme) -> u16 {
        self.rows(t).len() as u16 + 2
    }
}

fn counters_for_card(c: &Card, t: &Theme) -> Vec<(String, Style)> {
    let live = Live {
        units: c.units,
        tests: c.tests,
        cache: c.cache.clone(),
        warnings: c.warnings,
        errors: c.errors,
        ..Live::default()
    };
    let mut v: Vec<(String, Style)> = Vec::new();
    if c.units > 0 {
        v.push((format!("{} units", c.units), t.text));
    }
    let rest = counters(&live, t);
    if !v.is_empty() && !rest.is_empty() {
        v.push(("  ".into(), t.dim));
    }
    v.extend(rest);
    v
}

pub fn render_card(buf: &mut Buffer, area: Rect, c: &Card, t: &Theme) {
    let border = if c.cancelled {
        t.warn
    } else if c.ok {
        t.ok
    } else {
        t.err
    };
    let title = TextLine::from(vec![
        Span::styled(format!(" {} ", c.title), t.bold),
        Span::styled("─ ", border),
        Span::styled(format!("{} ", c.status()), border),
    ]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title(title)
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    block.render(area, buf);
    for (i, row) in c.rows(t).iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        put_all(buf, inner.x, y, inner.right(), row);
    }
}

type Printable = Vec<(String, Style)>;

// prints lines above the viewport, where they stay in the scrollback
fn print_above(term: &mut Term, lines: &[Printable]) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let width = term.size()?.width;
    for chunk in lines.chunks(STREAM_BATCH) {
        term.insert_before(chunk.len() as u16, |buf| {
            for (i, parts) in chunk.iter().enumerate() {
                put_all(buf, 0, i as u16, width, parts);
            }
        })?;
    }
    Ok(())
}

fn problem_line(p: &Problem, t: &Theme) -> Printable {
    let (glyph, style) = if p.sev == Sev::Error {
        ("✗ ", t.err)
    } else {
        ("! ", t.warn)
    };
    let mut row = vec![(glyph.to_owned(), style)];
    if let Some(loc) = p.location() {
        row.push((format!("{loc}  "), t.bold));
    }
    row.push((p.msg.clone(), t.text));
    row
}

fn log_line(l: &Line, t: &Theme) -> Printable {
    vec![(
        l.text.clone(),
        severity_style(generic::severity(&l.text), t),
    )]
}

struct Raw;

impl Raw {
    fn on() -> io::Result<Raw> {
        terminal::enable_raw_mode()?;
        Ok(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

fn spawn_keys(stop: Arc<AtomicBool>) -> Receiver<event::KeyEvent> {
    let (tx, rx) = bounded(16);
    let _ = thread::Builder::new()
        .name("proj-run-keys".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match event::poll(Duration::from_millis(100)) {
                    Ok(true) => {
                        if let Ok(Event::Key(k)) = event::read()
                            && k.kind != KeyEventKind::Release
                        {
                            let _ = tx.try_send(k);
                        }
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });
    rx
}

struct Watch {
    stream_log: bool,
    printed_lines: u64,
    printed_problems: usize,
    printed_warnings: usize,
    first_error: bool,
}

// everything new since the last call goes above the viewport: diagnostics always, the log when streaming
fn flush_above(term: &mut Term, h: &RunHandle, w: &mut Watch, t: &Theme) -> io::Result<()> {
    let live = h.log.live();
    let mut out: Vec<Printable> = Vec::new();
    while w.printed_problems < live.problems.len() {
        let p = &live.problems[w.printed_problems];
        w.printed_problems += 1;
        if p.sev == Sev::Warning {
            if w.printed_warnings >= WARNINGS_PRINTED {
                continue;
            }
            w.printed_warnings += 1;
        }
        out.push(problem_line(p, t));
    }
    if w.first_error {
        w.first_error = false;
        out.push(match live.first_error() {
            Some(p) => {
                let mut row = vec![("first error  ".to_owned(), t.dim)];
                row.extend(problem_line(p, t));
                row
            }
            None => vec![("no error seen yet".to_owned(), t.dim)],
        });
    }
    if w.stream_log {
        let start = w.printed_lines.max(h.log.first());
        let lines = h.log.window(start, STREAM_BATCH);
        w.printed_lines = start + lines.len() as u64;
        out.extend(lines.iter().map(|l| log_line(l, t)));
    }
    print_above(term, &out)
}

fn finish(term: &mut Term, h: &RunHandle, w: &mut Watch, t: &Theme, card: &Card) -> io::Result<()> {
    flush_above(term, h, w, t)?;
    if !card.ok && !w.stream_log {
        let tail = h.log.tail(TAIL_ON_FAILURE);
        if !tail.is_empty() {
            let mut rows: Vec<Printable> =
                vec![vec![(format!("last {} lines", tail.len()), t.faint)]];
            rows.extend(tail.iter().map(|l| log_line(l, t)));
            print_above(term, &rows)?;
        }
    }
    let width = term.size()?.width.min(CARD_WIDTH);
    let height = card.height(t);
    term.insert_before(height, |buf| {
        let area = Rect::new(0, 0, width.min(buf.area.width), height);
        render_card(buf, area, card, t);
    })?;
    term.clear()?;
    term.show_cursor()
}

fn spawn_failed(term: &mut Term, argv: &[String], e: &io::Error) -> u8 {
    let _ = term.clear();
    let _ = term.show_cursor();
    eprintln!("proj: {}: {e}", argv[0]);
    spawn_code(e) as u8
}

fn forward_signals(h: &RunHandle, interactive: bool) {
    let Ok(rx) = crate::sys::signal::signals() else {
        return;
    };
    let h = h.clone();
    let _ = thread::Builder::new()
        .name("proj-run-signals".into())
        .spawn(move || {
            for s in rx.iter() {
                if h.log.exit().is_some() {
                    break;
                }
                if interactive {
                    // the terminal delivers INT to the shared group by itself
                    match s {
                        libc::SIGTERM => h.signal(Signal::TERM),
                        libc::SIGHUP => h.signal(Signal::HUP),
                        _ => {}
                    }
                } else {
                    h.cancel();
                }
            }
        });
}

fn viewport(
    argv: &[String],
    env: Vec<(String, String)>,
    cwd: &Path,
    key: &str,
    mode: Mode,
    notices: &[String],
    used_frust: bool,
) -> Option<u8> {
    let theme = Theme::new(Depth::detect());
    let structured = mode == Mode::Structured;
    let mut term: Term = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(VIEW_ROWS),
        },
    )
    .ok()?;
    if used_frust {
        let _ = print_above(&mut term, &[vec![("using frust".to_owned(), theme.dim)]]);
    }
    let dirs = Dirs::discover().ok();
    let mut hist = dirs
        .as_ref()
        .map(|d| History::load(&d.project_dir(cwd)))
        .unwrap_or_default();
    let (wake_tx, wake_rx) = bounded::<()>(1);
    let probe = if env.is_empty() {
        None
    } else {
        Probe::start(&env, cwd)
    };
    let spawned = Runner::spawn(Spawn {
        argv: argv.to_vec(),
        cwd: cwd.to_path_buf(),
        env,
        stdin: if structured {
            StdinMode::Null
        } else {
            StdinMode::Inherit
        },
        group: structured,
        wake: Some(wake_tx),
        parsers: parse::pick(argv),
        probe,
    });
    let h = match spawned {
        Ok(h) => h,
        Err(e) => return Some(spawn_failed(&mut term, argv, &e)),
    };
    forward_signals(&h, !structured);
    let stop = Arc::new(AtomicBool::new(false));
    let (keys, _raw) = if structured {
        match Raw::on() {
            Ok(r) => (spawn_keys(stop.clone()), Some(r)),
            Err(_) => (never(), None),
        }
    } else {
        (never(), None)
    };
    let title = argv.join(" ");
    let hint = if structured {
        "l log  x cancel  e first error"
    } else {
        "input goes to the command"
    };
    let mut watch = Watch {
        stream_log: false,
        printed_lines: 0,
        printed_problems: 0,
        printed_warnings: 0,
        first_error: false,
    };
    let epoch = Instant::now();
    let median_units = hist.median_units(key);
    loop {
        let live = h.log.live();
        let now = Instant::now();
        let tail = h.log.tail(1);
        let panel = Panel {
            title: &title,
            elapsed: now.saturating_duration_since(h.started),
            eta: hist.eta(
                key,
                now.saturating_duration_since(h.started),
                live.done,
                live.total,
            ),
            live: &live,
            ratio: ratio(&live, median_units),
            tail: tail.first().map(|l| l.text.as_str()),
            hint,
            spin: anim::spin_index(epoch, now, anim::SPIN),
            stopping: h.log.stage() > 0,
            phase: (now.saturating_duration_since(epoch).as_millis() % 1600) as f32 / 1600.0,
        };
        let _ = term.draw(|f| {
            let area = f.area();
            draw_panel(f.buffer_mut(), area, &panel, &theme);
        });
        let _ = flush_above(&mut term, &h, &mut watch, &theme);
        select! {
            recv(wake_rx) -> _ => {
                // a chatty build wakes constantly: redraw at the spinner rate at most
                let wait = anim::SPIN.saturating_sub(now.elapsed());
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
                while wake_rx.try_recv().is_ok() {}
            }
            recv(keys) -> k => {
                if let Ok(k) = k {
                    let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                    match k.code {
                        KeyCode::Char('x') => h.cancel(),
                        _ if ctrl_c => h.cancel(),
                        KeyCode::Char('l') => {
                            watch.stream_log = !watch.stream_log;
                            if watch.stream_log {
                                watch.printed_lines = h.log.total().saturating_sub(TAIL_ON_FAILURE as u64);
                            }
                        }
                        KeyCode::Char('e') => watch.first_error = true,
                        _ => {}
                    }
                }
            }
            recv(h.done) -> _ => break,
            default(anim::SPIN) => {}
        }
    }
    stop.store(true, Ordering::Release);
    let exit = h.log.exit().unwrap_or(Exit {
        code: 1,
        signal: None,
    });
    let live = h.log.live();
    let cancelled = h.log.stage() > 0;
    let elapsed = h.started.elapsed();
    let summary = Summary::from_live(&live, exit, elapsed, cancelled, hist.median_ms(key));
    if !cancelled {
        let (hits, misses) = live.cache_totals();
        hist.record(
            key,
            history::Run {
                ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                units: summary.units,
                ok: summary.ok,
                cache_hits: hits,
                cache_misses: misses,
                ts: history::now_secs(),
            },
        );
        let _ = hist.save();
    }
    let card = Card::new(&title, &summary, &live, notices);
    let _ = finish(&mut term, &h, &mut watch, &theme, &card);
    Some((exit.code & 0xff) as u8)
}

pub fn main(argv: Vec<String>, opts: Opts) -> u8 {
    if argv.is_empty() {
        eprintln!("proj: run needs a command");
        return 2;
    }
    if !opts.plain && shell::flavor_of(&argv).is_some() {
        return shell::run(argv);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let all_tty = !opts.plain
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal();
    let swapped = frust::rewrite(&argv, &cwd);
    let used_frust = swapped.is_some();
    let how = mode(swapped.as_deref().unwrap_or(&argv), all_tty, opts.plain);
    let key = (how != Mode::Passthrough).then(|| task_key(&cwd, &cwd, &argv));
    let mut argv = swapped.unwrap_or(argv);
    let cache = cache_setup(&cwd, key.is_some());
    let mut env = Vec::new();
    if let Some(w) = &cache.wiring {
        buildcache::inject_args(&mut argv, w);
        env = w.env.clone();
    }
    if let Some(key) = key
        && let Some(code) = viewport(
            &argv,
            env.clone(),
            &cwd,
            &key,
            how,
            &cache.notices,
            used_frust,
        )
    {
        return code;
    }
    passthrough(&argv, &env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn text(buf: &Buffer) -> Vec<String> {
        let a = buf.area;
        (a.top()..a.bottom())
            .map(|y| {
                (a.left()..a.right())
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn nothing_is_wrapped_unless_every_stream_is_a_terminal() {
        assert_eq!(
            mode(&v(&["cargo", "build"]), false, false),
            Mode::Passthrough
        );
        assert_eq!(mode(&v(&["cargo", "build"]), true, true), Mode::Passthrough);
        assert_eq!(mode(&v(&["cargo", "build"]), true, false), Mode::Structured);
    }

    #[test]
    fn unknown_commands_keep_their_stdin_and_terminal_programs_keep_everything() {
        assert_eq!(mode(&v(&["./build.sh"]), true, false), Mode::Interactive);
        assert_eq!(
            mode(&v(&["python3", "tool.py"]), true, false),
            Mode::Interactive
        );
        assert_eq!(mode(&v(&["vim", "a.txt"]), true, false), Mode::Passthrough);
        assert_eq!(mode(&v(&["/bin/zsh"]), true, false), Mode::Passthrough);
        assert_eq!(mode(&v(&["python3"]), true, false), Mode::Passthrough);
        assert_eq!(
            mode(&v(&["node", "--inspect"]), true, false),
            Mode::Passthrough
        );
        assert_eq!(
            mode(&v(&["docker", "run", "-it", "alpine"]), true, false),
            Mode::Passthrough
        );
        assert_eq!(
            mode(&v(&["docker", "build", "."]), true, false),
            Mode::Interactive
        );
        assert_eq!(mode(&v(&["npm", "init"]), true, false), Mode::Passthrough);
    }

    #[test]
    fn clocks_and_seconds_format() {
        assert_eq!(clock(Duration::from_secs(9)), "0:09");
        assert_eq!(clock(Duration::from_secs(61)), "1:01");
        assert_eq!(clock(Duration::from_secs(3725)), "1:02:05");
        assert_eq!(secs(Duration::from_millis(41_240)), "41.2 s");
    }

    #[test]
    fn ratio_prefers_the_parser_total_and_never_claims_completion_from_history() {
        let mut live = Live {
            done: 50,
            total: Some(100),
            ..Live::default()
        };
        assert_eq!(ratio(&live, Some(10)), Some(0.5));
        live.total = None;
        assert_eq!(ratio(&live, Some(40)), Some(0.97));
        assert_eq!(ratio(&live, None), None);
        live.done = 0;
        assert_eq!(ratio(&live, Some(40)), None);
    }

    #[test]
    fn cache_text_shows_the_hit_rate() {
        assert_eq!(cache_text("sccache", 312, 28), "sccache 312/340 (91%)");
        assert_eq!(cache_text("go", 0, 0), "go 0/0");
    }

    fn live() -> Live {
        Live {
            phase: "Compiling".into(),
            unit: "quinn v0.11.12".into(),
            done: 71,
            total: Some(98),
            warnings: 1,
            errors: 1,
            tests: Some((128, 0, 2)),
            cache: vec![("sccache", 312, 28)],
            ..Live::default()
        }
    }

    #[test]
    fn the_panel_shows_title_progress_counters_and_tail() {
        let t = Theme::new(Depth::True);
        let l = live();
        let p = Panel {
            title: "cargo test",
            elapsed: Duration::from_secs(21),
            eta: Some(Duration::from_secs(9)),
            live: &l,
            ratio: Some(71.0 / 98.0),
            tail: Some("   Compiling quinn v0.11.12"),
            hint: "l log  x cancel  e first error",
            spin: 2,
            stopping: false,
            phase: 0.0,
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, 6));
        let area = buf.area;
        draw_panel(&mut buf, area, &p, &t);
        let rows = text(&buf);
        assert!(rows[0].starts_with("⠹ cargo test"));
        assert!(rows[0].ends_with("ETA ~0:09  0:21"));
        assert!(rows[1].ends_with("71/98") && rows[1].contains('█'));
        assert!(rows[2].starts_with("Compiling  quinn v0.11.12"));
        assert!(
            rows[3].contains("errors 1")
                && rows[3].contains("warnings 1")
                && rows[3].contains("128 passed")
        );
        assert!(rows[3].contains("sccache 312/340"));
        assert_eq!(rows[4].trim(), "Compiling quinn v0.11.12");
        assert!(rows[5].starts_with("l log"));
    }

    #[test]
    fn the_panel_says_stopping_and_sweeps_when_progress_is_unknown() {
        let t = Theme::new(Depth::True);
        let l = Live::default();
        let p = Panel {
            title: "make",
            elapsed: Duration::from_secs(1),
            eta: None,
            live: &l,
            ratio: None,
            tail: None,
            hint: "",
            spin: 0,
            stopping: true,
            phase: 0.5,
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 50, 6));
        let area = buf.area;
        draw_panel(&mut buf, area, &p, &t);
        let rows = text(&buf);
        assert!(rows[0].contains("stopping…"));
        assert!(rows[1].contains('█') || rows[1].contains('▓'));
        assert!(rows[2].starts_with("starting"));
    }

    fn summary(ok: bool, code: i32, elapsed: u64, median: Option<u64>) -> Summary {
        let l = live();
        let mut s = Summary::from_live(
            &l,
            Exit { code, signal: None },
            Duration::from_millis(elapsed),
            false,
            median,
        );
        s.ok = ok;
        s
    }

    #[test]
    fn the_card_titles_the_outcome_with_time_and_median() {
        let t = Theme::new(Depth::True);
        let l = Live {
            problems: vec![],
            ..live()
        };
        let s = summary(true, 0, 41_200, Some(44_000));
        let card = Card::new("cargo test", &s, &l, &[]);
        let mut buf = Buffer::empty(Rect::new(0, 0, 100, card.height(&t)));
        let area = buf.area;
        render_card(&mut buf, area, &card, &t);
        let rows = text(&buf);
        assert!(rows[0].starts_with("╭ cargo test ─ ✓ passed in 41.2 s (median 44.0 s)"));
        assert!(
            rows[1].contains("71 units")
                && rows[1].contains("128 passed")
                && rows[1].contains("sccache 312/340")
        );
        assert!(rows.last().unwrap().starts_with('╰'));
    }

    #[test]
    fn a_failed_card_lists_errors_first_with_locations_and_counts_the_rest() {
        let t = Theme::new(Depth::True);
        let mut l = live();
        let mk = |sev, msg: &str, line| Problem {
            sev,
            msg: msg.into(),
            file: Some("src/a.rs".into()),
            line: Some(line),
            col: Some(1),
        };
        l.problems = vec![
            mk(Sev::Warning, "unused", 1),
            mk(Sev::Warning, "unused too", 2),
            mk(Sev::Error, "mismatched types", 3),
            mk(Sev::Warning, "w3", 4),
            mk(Sev::Warning, "w4", 5),
        ];
        l.errors = 1;
        l.warnings = 4;
        let s = Summary::from_live(
            &l,
            Exit {
                code: 101,
                signal: None,
            },
            Duration::from_millis(3_000),
            false,
            None,
        );
        let card = Card::new(
            "cargo build",
            &s,
            &l,
            &["build cache off: not signed in".to_owned()],
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, 120, card.height(&t)));
        let area = buf.area;
        render_card(&mut buf, area, &card, &t);
        let rows = text(&buf);
        assert!(rows[0].contains("✗ failed in 3.0 s"));
        assert!(rows[1].contains("exit code 101"));
        assert!(rows[2].starts_with("│ ✗ src/a.rs:3:1  mismatched types"));
        assert!(rows[3].starts_with("│ ! src/a.rs:1:1  unused"));
        assert!(rows.iter().any(|r| r.contains("+1 more")));
        assert!(
            rows.iter()
                .any(|r| r.contains("build cache off: not signed in"))
        );
    }

    #[test]
    fn a_cancelled_card_says_so_and_a_spawn_failure_shows_the_reason() {
        let t = Theme::new(Depth::True);
        let l = Live::default();
        let mut s = Summary::not_started(127, "nosuch: No such file or directory".into());
        let card = Card::new("nosuch", &s, &l, &[]);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, card.height(&t)));
        let area = buf.area;
        render_card(&mut buf, area, &card, &t);
        assert!(
            text(&buf)
                .iter()
                .any(|r| r.contains("nosuch: No such file or directory"))
        );
        s.cancelled = true;
        let card = Card::new("x", &s, &l, &[]);
        let mut buf = Buffer::empty(Rect::new(0, 0, 70, card.height(&t)));
        let area = buf.area;
        render_card(&mut buf, area, &card, &t);
        assert!(text(&buf)[0].contains("cancelled"));
    }

    #[test]
    fn every_rendered_cell_is_free_of_control_characters() {
        let t = Theme::new(Depth::Mono);
        let mut l = live();
        l.unit = "bad\u{1b}[31munit".into();
        let ls = Live {
            unit: crate::run::ansi::clean(&l.unit),
            ..l
        };
        let p = Panel {
            title: "t",
            elapsed: Duration::ZERO,
            eta: None,
            live: &ls,
            ratio: Some(0.5),
            tail: Some("tail"),
            hint: "h",
            spin: 0,
            stopping: false,
            phase: 0.0,
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 6));
        let area = buf.area;
        draw_panel(&mut buf, area, &p, &t);
        for y in 0..6 {
            for x in 0..40 {
                assert!(!buf[(x, y)].symbol().chars().any(char::is_control));
            }
        }
    }
}
