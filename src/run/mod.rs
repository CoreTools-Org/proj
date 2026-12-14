// command runner: spawns a command in its own process group, parses its output into structured progress and keeps a bounded log

pub mod ansi;
pub mod cachestat;
pub mod frust;
pub mod history;
pub mod inline;
pub mod jump;
pub mod parse;
pub mod shell;
pub mod tasks;

use crate::{
    cloud::buildcache::{self, Wiring},
    config::Dirs,
    sys::{
        lock,
        proc::{Group, Sig, exit_signal},
    },
};
use crossbeam_channel::{Receiver, Sender, bounded};
use history::History;
use parse::{Ev, Parser, Sev, Stream};
use std::{
    collections::VecDeque,
    io::{self, Read},
    path::PathBuf,
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
pub use tasks::{Task, TaskId};

pub const LINES_MAX: usize = 20_000;
pub const BYTES_MAX: usize = 8 << 20;
pub const PROBLEMS_MAX: usize = 500;
pub const MAX_ACTIVE: usize = 4;
const KEEP_RUNS: usize = 40;
const ESCALATE_AFTER: Duration = Duration::from_secs(3);
// readers get this long after the command exits; a daemon it left behind may hold the pipes open forever
const READER_GRACE: Duration = Duration::from_millis(500);
const CHUNK: usize = 64 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RunId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub sev: Sev,
    pub msg: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

impl Problem {
    // `file:line:col`, as far as it is known
    pub fn location(&self) -> Option<String> {
        let file = self.file.as_ref()?;
        Some(match (self.line, self.col) {
            (Some(l), Some(c)) => format!("{file}:{l}:{c}"),
            (Some(l), None) => format!("{file}:{l}"),
            _ => file.clone(),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Live {
    pub phase: String,
    pub unit: String,
    pub done: u64,
    pub total: Option<u64>,
    pub units: u64,
    pub problems: Vec<Problem>,
    pub warnings: u32,
    pub errors: u32,
    pub tests: Option<(u64, u64, u64)>,
    pub cache: Vec<(&'static str, u64, u64)>,
}

impl Live {
    pub fn apply(&mut self, ev: Ev) {
        match ev {
            Ev::Phase(p) => self.phase = p,
            Ev::Unit(u) => {
                self.unit = u;
                self.units += 1;
            }
            Ev::Progress { done, total } => {
                self.done = done;
                if total.is_some() {
                    self.total = total;
                }
            }
            Ev::Diag {
                sev,
                msg,
                file,
                line,
                col,
            } => {
                let p = Problem {
                    sev,
                    msg,
                    file,
                    line,
                    col,
                };
                if self.problems.contains(&p) {
                    return;
                }
                match sev {
                    Sev::Error => self.errors += 1,
                    Sev::Warning => self.warnings += 1,
                }
                if self.problems.len() < PROBLEMS_MAX {
                    self.problems.push(p);
                }
            }
            Ev::Tests {
                passed,
                failed,
                skipped,
            } => self.tests = Some((passed, failed, skipped)),
            Ev::Cache { tool, hits, misses } => match self.cache.iter_mut().find(|c| c.0 == tool) {
                Some(c) => *c = (tool, hits, misses),
                None => self.cache.push((tool, hits, misses)),
            },
        }
    }

    pub fn first_error(&self) -> Option<&Problem> {
        self.problems.iter().find(|p| p.sev == Sev::Error)
    }

    pub fn cache_totals(&self) -> (u64, u64) {
        self.cache
            .iter()
            .fold((0, 0), |a, c| (a.0 + c.1, a.1 + c.2))
    }
}

#[derive(Clone, Debug)]
pub struct Line {
    pub stream: Stream,
    pub at: Instant,
    pub text: String,
}

// the shell exit code (128 + signal when killed) and the signal if there was one
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit {
    pub code: i32,
    pub signal: Option<i32>,
}

fn exit_of(st: ExitStatus) -> Exit {
    match (st.code(), exit_signal(&st)) {
        (Some(code), _) => Exit { code, signal: None },
        (None, Some(sig)) => Exit {
            code: 128 + sig,
            signal: Some(sig),
        },
        _ => Exit {
            code: 1,
            signal: None,
        },
    }
}

// shells exit 127 when the command is not found and 126 when it cannot be run
pub fn spawn_code(e: &io::Error) -> i32 {
    if e.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub ok: bool,
    pub code: i32,
    pub cancelled: bool,
    pub elapsed: Duration,
    pub warnings: u32,
    pub errors: u32,
    pub tests: Option<(u64, u64, u64)>,
    pub cache: Vec<(&'static str, u64, u64)>,
    pub units: u64,
    pub first_error: Option<Problem>,
    pub median_ms: Option<u64>,
    // set when the command never started
    pub error: Option<String>,
}

impl Summary {
    pub fn from_live(
        live: &Live,
        exit: Exit,
        elapsed: Duration,
        cancelled: bool,
        median_ms: Option<u64>,
    ) -> Self {
        Self {
            ok: exit.code == 0,
            code: exit.code,
            cancelled,
            elapsed,
            warnings: live.warnings,
            errors: live.errors,
            tests: live.tests,
            cache: live.cache.clone(),
            units: live.units.max(live.done),
            first_error: live.first_error().cloned(),
            median_ms,
            error: None,
        }
    }

    pub fn not_started(code: i32, why: String) -> Self {
        Self {
            ok: false,
            code,
            cancelled: false,
            elapsed: Duration::ZERO,
            warnings: 0,
            errors: 0,
            tests: None,
            cache: Vec::new(),
            units: 0,
            first_error: None,
            median_ms: None,
            error: Some(why),
        }
    }
}

struct Inner {
    lines: VecDeque<Line>,
    bytes: usize,
    // absolute index of lines[0]: how many lines the ring has already dropped
    base: u64,
    live_line: Option<Line>,
    live: Live,
    version: u64,
    parsers: Vec<Box<dyn Parser>>,
    exit: Option<Exit>,
    stage: u8,
}

// bounded line ring plus the structured state folded from the parsers; writers only ever take this lock briefly
pub struct RunLog {
    inner: Mutex<Inner>,
    cv: Condvar,
}

impl RunLog {
    pub fn new(parsers: Vec<Box<dyn Parser>>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                lines: VecDeque::new(),
                bytes: 0,
                base: 0,
                live_line: None,
                live: Live::default(),
                version: 0,
                parsers,
                exit: None,
                stage: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn push(&self, stream: Stream, outs: Vec<ansi::Out>) {
        if outs.is_empty() {
            return;
        }
        let mut g = lock(&self.inner);
        let Inner {
            lines,
            bytes,
            base,
            live_line,
            live,
            parsers,
            version,
            ..
        } = &mut *g;
        let at = Instant::now();
        let mut evs = Vec::new();
        for o in outs {
            for p in parsers.iter_mut() {
                p.line(stream, &o.text, &mut evs);
            }
            for ev in evs.drain(..) {
                live.apply(ev);
            }
            let line = Line {
                stream,
                at,
                text: o.text,
            };
            if o.transient {
                *live_line = Some(line);
            } else {
                *live_line = None;
                *bytes += line.text.len();
                lines.push_back(line);
            }
        }
        while lines.len() > LINES_MAX || *bytes > BYTES_MAX {
            let Some(old) = lines.pop_front() else { break };
            *bytes -= old.text.len();
            *base += 1;
        }
        *version += 1;
    }

    pub fn push_ev(&self, ev: Ev) {
        let mut g = lock(&self.inner);
        g.live.apply(ev);
        g.version += 1;
    }

    pub fn finish(&self, exit: Exit) {
        let mut g = lock(&self.inner);
        let Inner { live, parsers, .. } = &mut *g;
        let mut evs = Vec::new();
        for p in parsers.iter_mut() {
            p.finish(&mut evs);
        }
        for ev in evs {
            live.apply(ev);
        }
        g.exit = Some(exit);
        g.version += 1;
        self.cv.notify_all();
    }

    pub fn live(&self) -> Live {
        lock(&self.inner).live.clone()
    }

    pub fn version(&self) -> u64 {
        lock(&self.inner).version
    }

    // lines ever pushed, as an absolute end index
    pub fn total(&self) -> u64 {
        let g = lock(&self.inner);
        g.base + g.lines.len() as u64
    }

    // absolute index of the oldest line still kept
    pub fn first(&self) -> u64 {
        lock(&self.inner).base
    }

    pub fn window(&self, from: u64, n: usize) -> Vec<Line> {
        let g = lock(&self.inner);
        let start = usize::try_from(from.max(g.base) - g.base).unwrap_or(usize::MAX);
        g.lines.iter().skip(start).take(n).cloned().collect()
    }

    // the newest n lines, with an unfinished carriage-return line last
    pub fn tail(&self, n: usize) -> Vec<Line> {
        let g = lock(&self.inner);
        let live = g.live_line.iter().cloned();
        let keep = n.saturating_sub(usize::from(g.live_line.is_some()));
        let skip = g.lines.len().saturating_sub(keep);
        g.lines.iter().skip(skip).cloned().chain(live).collect()
    }

    // first absolute index at or after `start` (forward) or at or before it (backward) whose text holds the needle
    pub fn find(&self, needle: &str, start: u64, forward: bool) -> Option<u64> {
        let needle = needle.to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let g = lock(&self.inner);
        let hit = |l: &Line| l.text.to_lowercase().contains(&needle);
        if forward {
            let skip = usize::try_from(start.max(g.base) - g.base).unwrap_or(usize::MAX);
            g.lines
                .iter()
                .enumerate()
                .skip(skip)
                .find(|(_, l)| hit(l))
                .map(|(i, _)| g.base + i as u64)
        } else {
            let end = usize::try_from(start.saturating_sub(g.base) + 1)
                .unwrap_or(usize::MAX)
                .min(g.lines.len());
            g.lines
                .iter()
                .enumerate()
                .take(end)
                .rev()
                .find(|(_, l)| hit(l))
                .map(|(i, _)| g.base + i as u64)
        }
    }

    pub fn exit(&self) -> Option<Exit> {
        lock(&self.inner).exit
    }

    pub fn stage(&self) -> u8 {
        lock(&self.inner).stage
    }

    fn bump(&self) -> Option<u8> {
        let mut g = lock(&self.inner);
        if g.exit.is_some() {
            return None;
        }
        g.stage = (g.stage + 1).min(3);
        Some(g.stage)
    }

    // moves from one cancel stage to the next unless something already did
    fn advance(&self, from: u8) -> bool {
        let mut g = lock(&self.inner);
        if g.exit.is_none() && g.stage == from {
            g.stage = from + 1;
            true
        } else {
            false
        }
    }

    pub fn wait_finished(&self, d: Duration) -> bool {
        let g = lock(&self.inner);
        let (g, _) = self
            .cv
            .wait_timeout_while(g, d, |i| i.exit.is_none())
            .unwrap_or_else(|e| e.into_inner());
        g.exit.is_some()
    }
}

pub enum StdinMode {
    Null,
    Inherit,
}

pub struct Spawn {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub stdin: StdinMode,
    // a new process group, so cancel reaches grandchildren; without it the command shares the terminal's foreground group
    pub group: bool,
    pub wake: Option<Sender<()>>,
    pub parsers: Vec<Box<dyn Parser>>,
    pub probe: Option<cachestat::Probe>,
}

#[derive(Clone)]
pub struct RunHandle {
    proc: Group,
    pub log: Arc<RunLog>,
    pub done: Receiver<Exit>,
    pub started: Instant,
}

impl RunHandle {
    pub fn pid(&self) -> u32 {
        self.proc.pid()
    }

    pub(crate) fn signal(&self, sig: Sig) {
        let _ = self.proc.signal(sig);
    }

    // INT first; again (or after 3 s) TERM; then KILL. a second call escalates at once
    pub fn cancel(&self) {
        let Some(stage) = self.log.bump() else { return };
        self.signal(match stage {
            1 => Sig::Int,
            2 => Sig::Term,
            _ => Sig::Kill,
        });
        if stage != 1 {
            return;
        }
        let h = self.clone();
        let _ = thread::Builder::new()
            .name("proj-run-cancel".into())
            .spawn(move || {
                for (from, sig) in [(1, Sig::Term), (2, Sig::Kill)] {
                    if h.log.wait_finished(ESCALATE_AFTER) {
                        return;
                    }
                    if h.log.advance(from) {
                        h.signal(sig);
                    }
                }
            });
    }
}

fn pump<R: Read>(
    mut r: R,
    stream: Stream,
    log: &RunLog,
    wake: Option<&Sender<()>>,
    _alive: Sender<()>,
) {
    let mut buf = vec![0u8; CHUNK];
    let mut split = ansi::LineSplitter::default();
    let mut outs = Vec::new();
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => split.push(&buf[..n], &mut outs),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        log.push(stream, std::mem::take(&mut outs));
        if let Some(w) = wake {
            let _ = w.try_send(());
        }
    }
    split.finish(&mut outs);
    log.push(stream, outs);
    if let Some(w) = wake {
        let _ = w.try_send(());
    }
}

fn named<F: FnOnce() + Send + 'static>(name: &str, f: F) -> io::Result<()> {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(f)
        .map(|_| ())
}

pub struct Runner;

impl Runner {
    pub fn spawn(s: Spawn) -> io::Result<RunHandle> {
        let Some(prog) = s.argv.first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no command given",
            ));
        };
        let mut cmd = Command::new(prog);
        cmd.args(&s.argv[1..]).current_dir(&s.cwd);
        if std::env::var_os("CARGO_TERM_PROGRESS_WHEN").is_none() {
            cmd.env("CARGO_TERM_PROGRESS_WHEN", "never");
        }
        cmd.envs(s.env.iter().map(|(k, v)| (k, v)));
        if s.group {
            Group::isolate(&mut cmd);
        }
        cmd.stdin(match s.stdin {
            StdinMode::Null => Stdio::null(),
            StdinMode::Inherit => Stdio::inherit(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let started = Instant::now();
        let proc = match Group::adopt(&child, s.group) {
            Ok(p) => p,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let log = Arc::new(RunLog::new(s.parsers));
        let (rd_tx, rd_rx) = bounded::<()>(1);
        let readers = [
            (
                child
                    .stdout
                    .take()
                    .map(|p| Box::new(p) as Box<dyn Read + Send>),
                Stream::Out,
                "proj-run-out",
            ),
            (
                child
                    .stderr
                    .take()
                    .map(|p| Box::new(p) as Box<dyn Read + Send>),
                Stream::Err,
                "proj-run-err",
            ),
        ];
        for (pipe, stream, name) in readers {
            let Some(pipe) = pipe else { continue };
            let (l, w, t) = (log.clone(), s.wake.clone(), rd_tx.clone());
            if let Err(e) = named(name, move || pump(pipe, stream, &l, w.as_ref(), t)) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
        drop(rd_tx);
        let (done_tx, done) = bounded::<Exit>(1);
        let (wl, ww, probe) = (log.clone(), s.wake, s.probe);
        let waiter = named("proj-run-wait", move || {
            let exit = child.wait().map(exit_of).unwrap_or(Exit {
                code: 1,
                signal: None,
            });
            let _ = rd_rx.recv_timeout(READER_GRACE);
            if let Some(p) = probe {
                p.finish(&wl);
            }
            wl.finish(exit);
            if let Some(w) = ww {
                let _ = w.try_send(());
            }
            let _ = done_tx.send(exit);
        });
        if let Err(e) = waiter {
            // the child and its group are still running with nobody to reap them
            let _ = proc.kill();
            return Err(e);
        }
        Ok(RunHandle {
            proc,
            log,
            done,
            started,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunReq {
    Detect {
        root: PathBuf,
    },
    // finds the tasks that need a tool run: gradle tasks and bazel targets
    Discover {
        root: PathBuf,
    },
    Start {
        task: TaskId,
        argv: Vec<String>,
        cwd: PathBuf,
        env_cache: bool,
    },
    Cancel(RunId),
    Rerun(TaskId),
}

#[derive(Clone, Debug)]
pub enum RunEvent {
    Tasks(Vec<Task>),
    Started(RunId, TaskId),
    Finished(RunId, Summary),
    // the build cache notices, or why preparing it failed
    CacheEnv(Result<Vec<String>, String>),
}

#[derive(Clone, Debug)]
pub enum RunState {
    Running,
    // cancel stage: 1 interrupted, 2 terminated, 3 killed
    Stopping(u8),
    Done(Box<Summary>),
}

#[derive(Clone, Debug)]
pub struct RunView {
    pub id: RunId,
    pub task: TaskId,
    pub argv: Vec<String>,
    pub started: Instant,
    pub state: RunState,
    pub live: Live,
    pub eta: Option<Duration>,
    pub lines: u64,
}

impl RunView {
    pub fn finished(&self) -> bool {
        matches!(self.state, RunState::Done(_))
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        match &self.state {
            RunState::Done(s) => s.elapsed,
            _ => now.saturating_duration_since(self.started),
        }
    }
}

struct Entry {
    id: RunId,
    task: TaskId,
    argv: Vec<String>,
    started: Instant,
    handle: Option<RunHandle>,
    summary: Option<Summary>,
}

#[derive(Default)]
struct Shared {
    root: Option<PathBuf>,
    tasks: Vec<Task>,
    runs: Vec<Entry>,
    history: History,
    wiring: Option<Wiring>,
    notices: Vec<String>,
    cache_tools: Vec<&'static str>,
    cache_off: bool,
    prepared: bool,
}

impl Shared {
    fn active(&self) -> usize {
        self.runs.iter().filter(|e| e.summary.is_none()).count()
    }

    fn prune(&mut self) {
        while self.runs.len() > KEEP_RUNS {
            match self.runs.iter().position(|e| e.summary.is_some()) {
                Some(i) => {
                    self.runs.remove(i);
                }
                None => break,
            }
        }
    }
}

pub struct RunManager {
    dirs: Dirs,
    shared: Arc<Mutex<Shared>>,
    events: Sender<RunEvent>,
    wake: Sender<()>,
    next: AtomicU64,
}

impl RunManager {
    // `events` receives every RunEvent; `wake` (bounded 1 is best) is poked whenever a log grows or a run ends
    pub fn new(dirs: Dirs, events: Sender<RunEvent>, wake: Sender<()>) -> Self {
        Self {
            dirs,
            shared: Arc::new(Mutex::new(Shared::default())),
            events,
            wake,
            next: AtomicU64::new(1),
        }
    }

    // returns the id of a run it started or refused
    pub fn handle(&self, req: RunReq) -> Option<RunId> {
        match req {
            RunReq::Detect { root } => {
                self.detect(root);
                None
            }
            RunReq::Discover { root } => {
                self.discover(root);
                None
            }
            RunReq::Start {
                task,
                argv,
                cwd,
                env_cache,
            } => Some(self.start(task, argv, cwd, env_cache)),
            RunReq::Cancel(id) => {
                self.cancel(id);
                None
            }
            RunReq::Rerun(task) => {
                let (argv, cwd, cache) = {
                    let g = lock(&self.shared);
                    let t = g.tasks.iter().find(|t| t.id == task)?;
                    (t.argv.clone(), t.cwd.clone(), g.wiring.is_some())
                };
                Some(self.start(task, argv, cwd, cache))
            }
        }
    }

    fn detect(&self, root: PathBuf) {
        let (shared, events, wake, dirs) = (
            self.shared.clone(),
            self.events.clone(),
            self.wake.clone(),
            self.dirs.clone(),
        );
        let started = named("proj-run-detect", move || {
            {
                let mut g = lock(&shared);
                if g.root.as_ref() != Some(&root) {
                    g.history = History::load(&dirs.project_dir(&root));
                    g.root = Some(root.clone());
                }
            }
            let found = tasks::detect(&root);
            lock(&shared).tasks = found.clone();
            let _ = events.send(RunEvent::Tasks(found));
            let _ = wake.try_send(());
            if std::mem::replace(&mut lock(&shared).prepared, true) {
                return;
            }
            let prepared = crate::settings::load_default().and_then(|(central, _)| {
                let defaults = central.build_defaults();
                let off = !buildcache::effective_config(&root, &defaults)?.enabled;
                buildcache::prepare(&dirs, &root, &defaults).map(|p| (p, off))
            });
            let ev = match prepared {
                Ok((p, off)) => {
                    let mut g = lock(&shared);
                    g.cache_off = off;
                    g.cache_tools = p.tools.iter().map(|t| t.name()).collect();
                    g.wiring = p.wiring;
                    g.notices = p.notices.clone();
                    RunEvent::CacheEnv(Ok(p.notices))
                }
                Err(e) => {
                    lock(&shared).notices = vec![e.clone()];
                    RunEvent::CacheEnv(Err(e))
                }
            };
            let _ = events.send(ev);
            let _ = wake.try_send(());
        });
        if let Err(e) = started {
            let _ = self.events.send(RunEvent::CacheEnv(Err(format!(
                "cannot start task detection: {e}"
            ))));
        }
    }

    fn discover(&self, root: PathBuf) {
        let (shared, events, wake) = (self.shared.clone(), self.events.clone(), self.wake.clone());
        let started = named("proj-run-discover", move || {
            let mut all = lock(&shared).tasks.clone();
            tasks::discover(&root, &mut all);
            lock(&shared).tasks = all.clone();
            let _ = events.send(RunEvent::Tasks(all));
            let _ = wake.try_send(());
        });
        if let Err(e) = started {
            let _ = self.events.send(RunEvent::CacheEnv(Err(format!(
                "cannot start discovery: {e}"
            ))));
        }
    }

    fn refuse(&self, id: RunId, task: TaskId, argv: Vec<String>, code: i32, why: String) {
        let summary = Summary::not_started(code, why);
        {
            let mut g = lock(&self.shared);
            g.runs.push(Entry {
                id,
                task: task.clone(),
                argv,
                started: Instant::now(),
                handle: None,
                summary: Some(summary.clone()),
            });
            g.prune();
        }
        let _ = self.events.send(RunEvent::Started(id, task));
        let _ = self.events.send(RunEvent::Finished(id, summary));
        let _ = self.wake.try_send(());
    }

    fn start(&self, task: TaskId, mut argv: Vec<String>, cwd: PathBuf, env_cache: bool) -> RunId {
        let id = RunId(self.next.fetch_add(1, Ordering::Relaxed));
        let mut env = Vec::new();
        {
            let g = lock(&self.shared);
            if g.active() >= MAX_ACTIVE {
                drop(g);
                self.refuse(
                    id,
                    task,
                    argv,
                    1,
                    format!("{MAX_ACTIVE} runs are already active"),
                );
                return id;
            }
            if env_cache && let Some(w) = &g.wiring {
                buildcache::inject_args(&mut argv, w);
                env = w.env.clone();
            }
        }
        let probe = if env.is_empty() {
            None
        } else {
            cachestat::Probe::start(&env, &cwd)
        };
        let spawned = Runner::spawn(Spawn {
            argv: argv.clone(),
            cwd,
            env,
            stdin: StdinMode::Null,
            group: true,
            wake: Some(self.wake.clone()),
            parsers: parse::pick(&argv),
            probe,
        });
        let handle = match spawned {
            Ok(h) => h,
            Err(e) => {
                let why = format!("{}: {e}", argv.first().map_or("", String::as_str));
                self.refuse(id, task, argv, spawn_code(&e), why);
                return id;
            }
        };
        lock(&self.shared).runs.push(Entry {
            id,
            task: task.clone(),
            argv,
            started: handle.started,
            handle: Some(handle.clone()),
            summary: None,
        });
        let _ = self.events.send(RunEvent::Started(id, task.clone()));
        let (shared, events, wake) = (self.shared.clone(), self.events.clone(), self.wake.clone());
        let h = handle.clone();
        let waiting = named("proj-run-finish", move || {
            let exit = h.done.recv().unwrap_or(Exit {
                code: 1,
                signal: None,
            });
            let live = h.log.live();
            let cancelled = h.log.stage() > 0;
            let elapsed = h.started.elapsed();
            let summary = {
                let mut g = lock(&shared);
                let summary =
                    Summary::from_live(&live, exit, elapsed, cancelled, g.history.median_ms(&task));
                if !cancelled {
                    let (hits, misses) = live.cache_totals();
                    g.history.record(
                        &task,
                        history::Run {
                            ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                            units: summary.units,
                            ok: summary.ok,
                            cache_hits: hits,
                            cache_misses: misses,
                            ts: history::now_secs(),
                        },
                    );
                    let _ = g.history.save();
                }
                if let Some(e) = g.runs.iter_mut().find(|e| e.id == id) {
                    e.summary = Some(summary.clone());
                }
                g.prune();
                summary
            };
            let _ = events.send(RunEvent::Finished(id, summary));
            let _ = wake.try_send(());
        });
        if waiting.is_err() {
            handle.cancel();
        }
        id
    }

    pub fn cancel(&self, id: RunId) {
        let h = lock(&self.shared)
            .runs
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.handle.clone());
        if let Some(h) = h {
            h.cancel();
        }
    }

    pub fn tasks(&self) -> Vec<Task> {
        lock(&self.shared).tasks.clone()
    }

    pub fn notices(&self) -> Vec<String> {
        lock(&self.shared).notices.clone()
    }

    // true once the cache wiring is known and runs started with env_cache use it
    pub fn cache_ready(&self) -> bool {
        lock(&self.shared).wiring.is_some()
    }

    // true once the cache is known to be switched off, which is its default
    pub fn cache_off(&self) -> bool {
        lock(&self.shared).cache_off
    }

    pub fn cache_tools(&self) -> Vec<&'static str> {
        lock(&self.shared).cache_tools.clone()
    }

    pub fn active(&self) -> usize {
        lock(&self.shared).active()
    }

    pub fn active_run(&self, task: &str) -> Option<RunId> {
        lock(&self.shared)
            .runs
            .iter()
            .rev()
            .find(|e| e.task == task && e.summary.is_none())
            .map(|e| e.id)
    }

    pub fn latest(&self, task: &str) -> Option<RunId> {
        lock(&self.shared)
            .runs
            .iter()
            .rev()
            .find(|e| e.task == task)
            .map(|e| e.id)
    }

    pub fn log(&self, id: RunId) -> Option<Arc<RunLog>> {
        lock(&self.shared)
            .runs
            .iter()
            .find(|e| e.id == id)?
            .handle
            .as_ref()
            .map(|h| h.log.clone())
    }

    pub fn last(&self, task: &str) -> Option<Summary> {
        lock(&self.shared)
            .runs
            .iter()
            .rev()
            .filter(|e| e.task == task)
            .find_map(|e| e.summary.clone())
    }

    pub fn view(&self, id: RunId) -> Option<RunView> {
        self.view_at(id, Instant::now())
    }

    pub fn view_at(&self, id: RunId, now: Instant) -> Option<RunView> {
        let g = lock(&self.shared);
        let e = g.runs.iter().find(|e| e.id == id)?;
        let (live, lines) = match &e.handle {
            Some(h) => (h.log.live(), h.log.total()),
            None => (Live::default(), 0),
        };
        let state = match (&e.summary, &e.handle) {
            (Some(s), _) => RunState::Done(Box::new(s.clone())),
            (None, Some(h)) if h.log.stage() > 0 => RunState::Stopping(h.log.stage()),
            _ => RunState::Running,
        };
        let eta = match state {
            RunState::Running => g.history.eta(
                &e.task,
                now.saturating_duration_since(e.started),
                live.done,
                live.total,
            ),
            _ => None,
        };
        Some(RunView {
            id,
            task: e.task.clone(),
            argv: e.argv.clone(),
            started: e.started,
            state,
            live,
            eta,
            lines,
        })
    }

    pub fn history(&self) -> History {
        lock(&self.shared).history.clone()
    }

    pub fn with_history<R>(&self, f: impl FnOnce(&History) -> R) -> R {
        f(&lock(&self.shared).history)
    }

    fn live_handles(&self) -> Vec<RunHandle> {
        lock(&self.shared)
            .runs
            .iter()
            .filter(|e| e.summary.is_none())
            .filter_map(|e| e.handle.clone())
            .collect()
    }

    // asks every live run to stop the way `x` does: interrupt, then terminate, then kill; returns how many it asked
    pub fn stop_all(&self) -> usize {
        let live = self.live_handles();
        for h in &live {
            h.cancel();
        }
        live.len()
    }

    // terminates every live process group; used when the console exits
    pub fn shutdown(&self) {
        for h in self.live_handles() {
            h.signal(Sig::Term);
        }
    }
}

impl Drop for RunManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::fs;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn sh(script: &str, parsers: Vec<Box<dyn Parser>>) -> io::Result<RunHandle> {
        Runner::spawn(Spawn {
            argv: argv(&["sh", "-c", script]),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            stdin: StdinMode::Null,
            group: true,
            wake: None,
            parsers,
            probe: None,
        })
    }

    fn wait(h: &RunHandle) -> Exit {
        h.done
            .recv_timeout(Duration::from_secs(60))
            .expect("the command finishes")
    }

    #[test]
    fn exit_codes_are_preserved() {
        for code in [0, 1, 42, 255] {
            let h = sh(&format!("exit {code}"), Vec::new()).unwrap();
            assert_eq!(wait(&h).code, code);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_killed_command_exits_128_plus_the_signal() {
        let h = sh("kill -9 $$", Vec::new()).unwrap();
        assert_eq!(
            wait(&h),
            Exit {
                code: 137,
                signal: Some(9)
            }
        );
    }

    #[test]
    fn a_missing_command_is_not_found_and_a_data_file_is_not_executable() {
        let e = Runner::spawn(Spawn {
            argv: argv(&["/definitely/not/here"]),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            stdin: StdinMode::Null,
            group: true,
            wake: None,
            parsers: Vec::new(),
            probe: None,
        })
        .err()
        .expect("spawn fails");
        assert_eq!(spawn_code(&e), 127);
        let dir = std::env::temp_dir().join(format!("proj-run-noexec-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("data");
        fs::write(&file, "x").unwrap();
        let e = Runner::spawn(Spawn {
            argv: vec![file.display().to_string()],
            cwd: dir.clone(),
            env: Vec::new(),
            stdin: StdinMode::Null,
            group: true,
            wake: None,
            parsers: Vec::new(),
            probe: None,
        })
        .err()
        .expect("spawn fails");
        assert_eq!(spawn_code(&e), 126);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_lands_in_the_log_by_line_with_both_streams() {
        let h = sh("echo one; echo two >&2; printf 'no newline'", Vec::new()).unwrap();
        wait(&h);
        let texts: Vec<String> = h.log.window(0, 10).into_iter().map(|l| l.text).collect();
        assert_eq!(texts.len(), 3);
        assert!(texts.contains(&"one".to_owned()) && texts.contains(&"two".to_owned()));
        assert!(texts.contains(&"no newline".to_owned()));
        assert_eq!(h.log.exit().map(|e| e.code), Some(0));
    }

    #[test]
    fn carriage_return_progress_keeps_the_final_state_only() {
        let h = sh("printf '10%%\\r50%%\\r100%%\\ndone\\n'", Vec::new()).unwrap();
        wait(&h);
        let texts: Vec<String> = h.log.window(0, 10).into_iter().map(|l| l.text).collect();
        assert_eq!(texts, vec!["100%".to_owned(), "done".to_owned()]);
    }

    #[test]
    fn fifty_mebibytes_of_output_do_not_stall_the_command_and_the_ring_stays_bounded() {
        let h = sh(
            "yes 0123456789012345678901234567890123456789 | head -c 52428800",
            Vec::new(),
        )
        .unwrap();
        assert_eq!(wait(&h).code, 0);
        assert!(h.log.first() > 0, "old lines were dropped");
        assert!(h.log.window(0, usize::MAX).len() <= LINES_MAX);
        assert!(h.log.total() > LINES_MAX as u64);
    }

    #[cfg(unix)]
    #[test]
    fn cancel_reaches_grandchildren_and_both_are_gone() {
        let h = sh("sleep 100 & echo $!; wait", Vec::new()).unwrap();
        let mut grand = None;
        for _ in 0..200 {
            if let Some(l) = h.log.window(0, 1).first() {
                grand = l.text.trim().parse::<i32>().ok();
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let grand = grand.expect("the shell printed its background pid");
        let gone = |raw: i32| !Group::from_pid(raw as u32, false).unwrap().alive();
        assert!(!gone(grand));
        // non-interactive shells leave background jobs deaf to INT, so the second call goes straight to TERM
        h.cancel();
        h.cancel();
        let exit = wait(&h);
        assert!(exit.code != 0);
        for _ in 0..200 {
            if gone(grand) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("the grandchild survived the cancel");
    }

    #[test]
    fn a_daemon_holding_the_pipes_open_does_not_hold_the_run_open() {
        let h = sh("sleep 30 & exit 0", Vec::new()).unwrap();
        let t = Instant::now();
        assert_eq!(wait(&h).code, 0);
        assert!(t.elapsed() < Duration::from_secs(10));
        h.signal(Sig::Kill);
    }

    #[test]
    fn parsers_fold_into_the_live_state() {
        let script = "echo '   Compiling a v1'; echo 'warning: odd'; echo '  --> src/x.rs:3:4'; echo 'test result: ok. 4 passed; 0 failed; 1 ignored'";
        let h = sh(script, parse::pick(&argv(&["cargo", "test"]))).unwrap();
        wait(&h);
        let live = h.log.live();
        assert_eq!(live.units, 1);
        assert_eq!(live.warnings, 1);
        assert_eq!(live.problems[0].location().as_deref(), Some("src/x.rs:3:4"));
        assert_eq!(live.tests, Some((4, 0, 1)));
    }

    #[test]
    fn cargo_output_parses_the_same_under_fcargo_and_fclippy() {
        let script = "echo '   Compiling a v1'; echo 'warning: odd'; echo '  --> src/x.rs:3:4'; echo 'test result: ok. 4 passed; 0 failed; 1 ignored'";
        let fold = |tool: &str| {
            let h = sh(script, parse::pick(&argv(&[tool, "test"]))).unwrap();
            wait(&h);
            h.log.live()
        };
        let base = fold("cargo");
        for tool in ["fcargo", "fclippy"] {
            let live = fold(tool);
            assert_eq!(
                (live.units, live.warnings, live.tests),
                (base.units, base.warnings, base.tests),
                "{tool}"
            );
            assert_eq!(live.problems, base.problems, "{tool}");
        }
        assert_eq!(base.units, 1);
    }

    #[test]
    fn live_state_dedupes_repeated_diagnostics_and_replaces_totals() {
        let mut live = Live::default();
        let d = Ev::Diag {
            sev: Sev::Warning,
            msg: "m".into(),
            file: Some("f".into()),
            line: Some(1),
            col: None,
        };
        live.apply(d.clone());
        live.apply(d);
        assert_eq!(live.warnings, 1);
        live.apply(Ev::Cache {
            tool: "go",
            hits: 1,
            misses: 1,
        });
        live.apply(Ev::Cache {
            tool: "go",
            hits: 3,
            misses: 1,
        });
        assert_eq!(live.cache, vec![("go", 3, 1)]);
        live.apply(Ev::Progress {
            done: 3,
            total: Some(9),
        });
        live.apply(Ev::Progress {
            done: 4,
            total: None,
        });
        assert_eq!((live.done, live.total), (4, Some(9)));
    }

    #[test]
    fn find_searches_both_directions_in_absolute_indices() {
        let log = RunLog::new(Vec::new());
        let outs = ["alpha", "Beta", "gamma", "beta again"]
            .iter()
            .map(|t| ansi::Out {
                text: (*t).to_owned(),
                transient: false,
            })
            .collect();
        log.push(Stream::Out, outs);
        assert_eq!(log.find("beta", 0, true), Some(1));
        assert_eq!(log.find("beta", 2, true), Some(3));
        assert_eq!(log.find("beta", 2, false), Some(1));
        assert_eq!(log.find("zzz", 0, true), None);
        assert_eq!(log.find("", 0, true), None);
    }

    #[test]
    fn the_tail_ends_with_the_live_line() {
        let log = RunLog::new(Vec::new());
        let o = |t: &str, transient| ansi::Out {
            text: t.to_owned(),
            transient,
        };
        log.push(
            Stream::Out,
            vec![o("a", false), o("b", false), o("45%", true)],
        );
        let t: Vec<String> = log.tail(2).into_iter().map(|l| l.text).collect();
        assert_eq!(t, vec!["b".to_owned(), "45%".to_owned()]);
        log.push(Stream::Out, vec![o("done", false)]);
        let t: Vec<String> = log.tail(5).into_iter().map(|l| l.text).collect();
        assert_eq!(t, vec!["a".to_owned(), "b".to_owned(), "done".to_owned()]);
    }

    fn manager(name: &str) -> (RunManager, Receiver<RunEvent>, Receiver<()>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("proj-run-mgr-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (etx, erx) = unbounded();
        let (wtx, wrx) = bounded(1);
        (
            RunManager::new(Dirs::under(&dir.join("home")), etx, wtx),
            erx,
            wrx,
            dir,
        )
    }

    fn next_finished(rx: &Receiver<RunEvent>) -> (RunId, Summary) {
        loop {
            match rx
                .recv_timeout(Duration::from_secs(60))
                .expect("an event arrives")
            {
                RunEvent::Finished(id, s) => return (id, s),
                _ => continue,
            }
        }
    }

    #[test]
    fn the_manager_runs_a_task_and_records_its_history() {
        let (m, rx, _wake, dir) = manager("record");
        let id = m
            .handle(RunReq::Start {
                task: "t".into(),
                argv: argv(&["sh", "-c", "echo hi; exit 3"]),
                cwd: dir.clone(),
                env_cache: false,
            })
            .unwrap();
        let (fid, s) = next_finished(&rx);
        assert_eq!(fid, id);
        assert_eq!((s.code, s.ok), (3, false));
        assert_eq!(m.active(), 0);
        assert_eq!(m.latest("t"), Some(id));
        let v = m.view(id).unwrap();
        assert!(v.finished());
        assert_eq!(v.lines, 1);
        assert_eq!(m.history().runs("t").len(), 1);
        assert!(!m.history().runs("t")[0].ok);
        assert!(m.last("t").is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rerun_and_a_missing_command_report_through_events() {
        let (m, rx, _wake, dir) = manager("missing");
        let id = m
            .handle(RunReq::Start {
                task: "x".into(),
                argv: argv(&["/no/such/tool"]),
                cwd: dir.clone(),
                env_cache: false,
            })
            .unwrap();
        let (fid, s) = next_finished(&rx);
        assert_eq!(fid, id);
        assert_eq!(s.code, 127);
        assert!(
            s.error
                .as_deref()
                .is_some_and(|e| e.contains("/no/such/tool"))
        );
        assert!(m.handle(RunReq::Rerun("unknown".into())).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_all_stops_every_live_run_and_counts_them() {
        let (m, rx, _wake, dir) = manager("stop-all");
        assert_eq!(m.stop_all(), 0, "nothing runs, nothing to stop");
        for i in 0..2 {
            m.handle(RunReq::Start {
                task: format!("s{i}"),
                argv: argv(&["sleep", "30"]),
                cwd: dir.clone(),
                env_cache: false,
            })
            .unwrap();
        }
        assert_eq!(m.stop_all(), 2);
        for _ in 0..2 {
            let (_, s) = next_finished(&rx);
            assert!(!s.ok);
        }
        assert_eq!(m.active(), 0);
        assert_eq!(m.stop_all(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_most_four_runs_are_active() {
        let (m, rx, _wake, dir) = manager("cap");
        let mut ids = Vec::new();
        for i in 0..MAX_ACTIVE {
            ids.push(
                m.handle(RunReq::Start {
                    task: format!("s{i}"),
                    argv: argv(&["sleep", "30"]),
                    cwd: dir.clone(),
                    env_cache: false,
                })
                .unwrap(),
            );
        }
        assert_eq!(m.active(), MAX_ACTIVE);
        let extra = m
            .handle(RunReq::Start {
                task: "extra".into(),
                argv: argv(&["true"]),
                cwd: dir.clone(),
                env_cache: false,
            })
            .unwrap();
        let s = loop {
            let (id, s) = next_finished(&rx);
            if id == extra {
                break s;
            }
        };
        assert!(s.error.is_some());
        for id in ids {
            m.cancel(id);
            m.cancel(id);
        }
        for _ in 0..MAX_ACTIVE {
            next_finished(&rx);
        }
        assert_eq!(m.active(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_run_is_not_recorded_in_the_history() {
        let (m, rx, _wake, dir) = manager("cancel");
        let id = m
            .handle(RunReq::Start {
                task: "c".into(),
                argv: argv(&["sleep", "30"]),
                cwd: dir.clone(),
                env_cache: false,
            })
            .unwrap();
        m.cancel(id);
        let (_, s) = next_finished(&rx);
        assert!(s.cancelled);
        assert!(m.history().runs("c").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_problem_location_names_only_what_is_known() {
        let p = |file: Option<&str>, line, col| Problem {
            sev: Sev::Error,
            msg: String::new(),
            file: file.map(str::to_owned),
            line,
            col,
        };
        assert_eq!(
            p(Some("a.rs"), Some(3), Some(4)).location().as_deref(),
            Some("a.rs:3:4")
        );
        assert_eq!(
            p(Some("a.rs"), Some(3), None).location().as_deref(),
            Some("a.rs:3")
        );
        assert_eq!(
            p(Some("a.rs"), None, None).location().as_deref(),
            Some("a.rs")
        );
        assert_eq!(p(None, Some(1), None).location(), None);
    }
}
