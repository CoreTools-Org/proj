// what the console asks of its own session: the json ops `proj jobs` sends, over the session's control socket, so a
// key pressed in the console and the same command on the command line run the same code in the session
use crate::config::Dirs;
use crate::ctl;
use crate::output::remote::{Event, Sanitizer, out_bytes};
use crate::project_ctx;
use base64::{Engine, engine::general_purpose::STANDARD};
use crossbeam_channel::{Receiver, Sender, unbounded};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fmt, io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    thread,
};

// the bytes of a job's output a tail starts from
pub const TAIL_FIRST: u64 = 16 << 10;
// the lines a tail keeps
pub const TAIL_LINES: usize = 500;
// the bytes a line may grow to before it is cut there; a job that never ends its line is read in pieces
pub const TAIL_LINE: usize = 4096;

// a refused or failed op: the `code` of the session's error line, and its words
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

// where an op request goes: one request with its follow-up lines, answered by every line up to the end line
pub trait Wire: Send + Sync {
    fn ask(&self, req: &Value, follow: &[Value]) -> io::Result<Vec<Value>>;
}

// the control socket of a running session
pub struct Socket {
    path: PathBuf,
}

impl Socket {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    // the session of this user whose root or mount holds `root`
    pub fn of(dirs: &Dirs, root: &Path) -> Result<Self, Failure> {
        let ctx =
            project_ctx::detect(dirs, root, None).map_err(|e| Failure::new(e.code, e.message))?;
        let s = ctx
            .need_session()
            .map_err(|e| Failure::new(e.code, e.message))?;
        Ok(Self::at(s.socket.clone()))
    }
}

impl Wire for Socket {
    fn ask(&self, req: &Value, follow: &[Value]) -> io::Result<Vec<Value>> {
        let mut call = ctl::call(&self.path, req)?;
        let up = call.sender();
        for v in follow {
            up.send(v)?;
        }
        call.end_input();
        let mut lines = Vec::new();
        while let Some(l) = call.next_line()? {
            lines.push(l.value);
        }
        Ok(lines)
    }
}

// the control socket of the session that runs at `root`, found when first needed and again after a failure
pub struct Session {
    root: PathBuf,
    socket: Mutex<Option<PathBuf>>,
}

impl Session {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            socket: Mutex::new(None),
        }
    }

    fn forget(&self) {
        *lock(&self.socket) = None;
    }

    fn path(&self) -> io::Result<PathBuf> {
        if let Some(p) = lock(&self.socket).clone() {
            return Ok(p);
        }
        let dirs = Dirs::discover()?;
        let found = Socket::of(&dirs, &self.root)
            .map_err(|f| io::Error::new(io::ErrorKind::NotConnected, f.message))?;
        *lock(&self.socket) = Some(found.path.clone());
        Ok(found.path)
    }
}

impl Wire for Session {
    fn ask(&self, req: &Value, follow: &[Value]) -> io::Result<Vec<Value>> {
        Socket::at(self.path()?)
            .ask(req, follow)
            .inspect_err(|_| self.forget())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn kind(v: &Value) -> &str {
    v.get("t").and_then(Value::as_str).unwrap_or("")
}

// the lines of an answer, unless one of them is an error
fn answer(lines: Vec<Value>) -> Result<Vec<Value>, Failure> {
    for v in &lines {
        if kind(v) == "error" {
            return Err(Failure::new(
                v["code"].as_str().unwrap_or("protocol"),
                v["message"]
                    .as_str()
                    .unwrap_or("the session refused the request"),
            ));
        }
    }
    Ok(lines)
}

fn ask(w: &dyn Wire, req: &Value, follow: &[Value]) -> Result<Vec<Value>, Failure> {
    answer(
        w.ask(req, follow)
            .map_err(|e| Failure::new("offline", format!("the session did not answer: {e}")))?,
    )
}

// a job as `proj jobs` names it: the machine and the job's id
pub fn job_spec(machine: &str, job: &str) -> String {
    format!("{machine}:{job}")
}

pub fn signal(w: &dyn Wire, job: &str, sig: &str) -> Result<(), Failure> {
    ask(
        w,
        &json!({"op": "jobs.signal", "job": job, "signal": sig}),
        &[],
    )
    .map(|_| ())
}

pub fn forget(w: &dyn Wire, job: &str) -> Result<(), Failure> {
    ask(w, &json!({"op": "jobs.forget", "job": job}), &[]).map(|_| ())
}

// term, then kill after a grace; how the job ended
pub fn kill(w: &dyn Wire, job: &str) -> Result<TailExit, Failure> {
    let lines = ask(w, &json!({"op": "jobs.kill", "job": job}), &[])?;
    lines
        .iter()
        .filter_map(|v| serde_json::from_value::<Event>(v.clone()).ok())
        .find_map(|e| TailExit::of(&e))
        .ok_or_else(|| Failure::new("protocol", "the session sent no exit for the job"))
}

// bytes to the job's stdin, then its end of input when `eof`
pub fn input(w: &dyn Wire, job: &str, data: &[u8], eof: bool) -> Result<(), Failure> {
    let follow = [json!({"input": STANDARD.encode(data)})];
    ask(
        w,
        &json!({"op": "jobs.input", "job": job, "eof": eof}),
        &follow,
    )
    .map(|_| ())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: String,
    pub elapsed_ms: u64,
}

impl TailExit {
    fn of(e: &Event) -> Option<Self> {
        match e {
            Event::Exit {
                code,
                signal,
                reason,
                elapsed_ms,
            } => Some(Self {
                code: *code,
                signal: *signal,
                reason: reason.clone(),
                elapsed_ms: *elapsed_ms,
            }),
            _ => None,
        }
    }
}

// a job's output read a poll at a time: each request asks for what came after the last byte shown
pub struct Tail {
    pub spec: String,
    next: Option<u64>,
    clean: Sanitizer,
    lines: VecDeque<String>,
    open: String,
    // the last line was cut at its cap, not ended
    cut: bool,
    pub dropped: u64,
    pub state: Option<String>,
    pub exit: Option<TailExit>,
    pub error: Option<Failure>,
}

impl Tail {
    pub fn new(spec: String) -> Self {
        Self {
            spec,
            next: None,
            clean: Sanitizer::new(),
            lines: VecDeque::new(),
            open: String::new(),
            cut: false,
            dropped: 0,
            state: None,
            exit: None,
            error: None,
        }
    }

    pub fn request(&self) -> Value {
        match self.next {
            None => json!({"op": "jobs.logs", "job": self.spec, "tail": TAIL_FIRST}),
            Some(from) => json!({"op": "jobs.logs", "job": self.spec, "from": from}),
        }
    }

    // nothing more will come: the job ended and its output was read, or it is gone
    pub fn done(&self) -> bool {
        self.exit.is_some() || self.error.is_some()
    }

    // the lines held, the unfinished last one included
    pub fn rows(&self) -> impl Iterator<Item = &str> {
        self.lines
            .iter()
            .map(String::as_str)
            .chain((!self.open.is_empty()).then_some(self.open.as_str()))
    }

    pub fn failed(&mut self, f: Failure) -> bool {
        let changed = self.error.as_ref() != Some(&f);
        self.error = Some(f);
        changed
    }

    // takes the lines one request answered; true when something shown changed
    pub fn apply(&mut self, lines: &[Value]) -> bool {
        let mut changed = false;
        for v in lines {
            if kind(v) == "error" {
                changed |= self.failed(Failure::new(
                    v["code"].as_str().unwrap_or("protocol"),
                    v["message"].as_str().unwrap_or(""),
                ));
                continue;
            }
            let Ok(e) = serde_json::from_value::<Event>(v.clone()) else {
                continue;
            };
            match e {
                Event::Job { state, .. } => {
                    changed |= self.state.as_deref() != Some(state.as_str());
                    self.state = Some(state);
                }
                Event::Out { off, text, b64, .. } => {
                    let data = out_bytes(text.as_deref(), b64.as_deref());
                    self.next = Some(off + data.len() as u64);
                    changed |= self.push(&data);
                }
                Event::Dropped { bytes } => {
                    self.dropped += bytes;
                    changed = true;
                }
                Event::Exit { .. } => {
                    changed |= self.exit.is_none();
                    self.exit = TailExit::of(&e);
                }
                Event::Error { code, message } => {
                    changed |= self.failed(Failure::new(&code, message))
                }
            }
        }
        changed
    }

    fn push(&mut self, data: &[u8]) -> bool {
        let text = self.clean.push(data);
        if text.is_empty() {
            return false;
        }
        for c in text.chars() {
            // the newline that follows a line cut at its cap ends nothing more
            if c == '\n' && self.cut {
                self.cut = false;
                continue;
            }
            self.cut = false;
            if c != '\n' {
                self.open.push(c);
            }
            if c == '\n' || self.open.len() >= TAIL_LINE {
                self.cut = c != '\n';
                self.lines.push_back(std::mem::take(&mut self.open));
                if self.lines.len() > TAIL_LINES {
                    self.lines.pop_front();
                }
            }
        }
        true
    }
}

// work that blocks on the session runs on its own thread, and its answer comes back here for the view to take
pub struct Runner<T> {
    tx: Sender<T>,
    rx: Receiver<T>,
}

impl<T: Send + 'static> Runner<T> {
    pub fn new() -> Self {
        let (tx, rx) = unbounded();
        Self { tx, rx }
    }

    pub fn spawn(&self, work: impl FnOnce() -> T + Send + 'static) -> io::Result<()> {
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("proj-console-op".into())
            .spawn(move || {
                let _ = tx.send(work());
            })
            .map(|_| ())
    }

    pub fn take(&self) -> Vec<T> {
        self.rx.try_iter().collect()
    }
}

impl<T: Send + 'static> Default for Runner<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // answers every request with the lines it was given and remembers what it was asked
    struct Canned {
        reply: Mutex<Vec<Value>>,
        asked: Mutex<Vec<(Value, Vec<Value>)>>,
    }

    impl Canned {
        fn new(reply: Vec<Value>) -> Self {
            Self {
                reply: Mutex::new(reply),
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    impl Wire for Canned {
        fn ask(&self, req: &Value, follow: &[Value]) -> io::Result<Vec<Value>> {
            self.asked
                .lock()
                .unwrap()
                .push((req.clone(), follow.to_vec()));
            Ok(self.reply.lock().unwrap().clone())
        }
    }

    fn out(off: u64, text: &str) -> Value {
        json!({"t": "out", "stream": "out", "off": off, "text": text})
    }

    #[test]
    fn signal_and_forget_send_the_ops_the_command_line_sends() {
        let w = Canned::new(vec![
            json!({"t": "result", "data": {}}),
            json!({"t": "end"}),
        ]);
        signal(&w, "m1:00ab", "USR1").unwrap();
        forget(&w, "m1:00ab").unwrap();
        let asked = w.asked.lock().unwrap();
        assert_eq!(
            asked[0].0,
            json!({"op": "jobs.signal", "job": "m1:00ab", "signal": "USR1"})
        );
        assert_eq!(asked[1].0, json!({"op": "jobs.forget", "job": "m1:00ab"}));
    }

    #[test]
    fn input_carries_the_bytes_as_a_follow_up_line_and_the_eof_in_the_request() {
        let w = Canned::new(vec![json!({"t": "result", "data": {}})]);
        input(&w, "m:1", b"hi\n", true).unwrap();
        let asked = w.asked.lock().unwrap();
        assert_eq!(
            asked[0].0,
            json!({"op": "jobs.input", "job": "m:1", "eof": true})
        );
        assert_eq!(asked[0].1, vec![json!({"input": STANDARD.encode(b"hi\n")})]);
    }

    #[test]
    fn an_error_line_becomes_a_failure_with_its_code() {
        let w = Canned::new(vec![
            json!({"t": "error", "code": "not_found", "message": "no job"}),
        ]);
        let e = signal(&w, "m:1", "TERM").unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("not_found", "no job")
        );
    }

    #[test]
    fn kill_reports_how_the_job_ended() {
        let w = Canned::new(vec![
            json!({"t": "job", "machine": "m", "job": "1", "state": "running"}),
            json!({"t": "exit", "code": null, "signal": 15, "reason": "killed", "elapsed_ms": 40}),
        ]);
        let x = kill(&w, "m:1").unwrap();
        assert_eq!(
            (x.signal, x.reason.as_str(), x.elapsed_ms),
            (Some(15), "killed", 40)
        );
        let none = Canned::new(vec![
            json!({"t": "job", "machine": "m", "job": "1", "state": "running"}),
        ]);
        assert_eq!(kill(&none, "m:1").unwrap_err().code, "protocol");
    }

    #[test]
    fn a_wire_that_fails_is_offline() {
        struct Down;
        impl Wire for Down {
            fn ask(&self, _: &Value, _: &[Value]) -> io::Result<Vec<Value>> {
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
            }
        }
        let e = forget(&Down, "m:1").unwrap_err();
        assert_eq!(e.code, "offline");
        assert!(e.message.contains("refused"));
    }

    #[test]
    fn a_tail_starts_from_the_last_bytes_and_then_asks_for_what_came_after() {
        let mut t = Tail::new("m:1".into());
        assert_eq!(
            t.request(),
            json!({"op": "jobs.logs", "job": "m:1", "tail": TAIL_FIRST})
        );
        let changed = t.apply(&[
            json!({"t": "job", "machine": "m", "job": "1", "state": "running"}),
            out(100, "one\ntw"),
            out(106, "o\nthr"),
        ]);
        assert!(changed);
        assert_eq!(t.state.as_deref(), Some("running"));
        assert_eq!(
            t.rows().collect::<Vec<_>>(),
            ["one", "two", "thr"],
            "an unfinished line is shown"
        );
        assert_eq!(
            t.request(),
            json!({"op": "jobs.logs", "job": "m:1", "from": 111})
        );
        assert!(!t.apply(&[json!({"t": "job", "machine": "m", "job": "1", "state": "running"})]));
        assert!(t.apply(&[out(111, "ee\n")]));
        assert_eq!(t.rows().collect::<Vec<_>>(), ["one", "two", "three"]);
        assert!(!t.done());
    }

    #[test]
    fn a_tail_ends_with_the_exit_and_keeps_a_gone_job_as_an_error() {
        let mut t = Tail::new("m:1".into());
        t.apply(&[
            out(0, "bye\n"),
            json!({"t": "exit", "code": 3, "signal": null, "reason": "normal", "elapsed_ms": 9}),
        ]);
        assert!(t.done());
        assert_eq!(t.exit.as_ref().map(|x| x.code), Some(Some(3)));
        let mut gone = Tail::new("m:2".into());
        assert!(
            gone.apply(&[json!({"t": "error", "code": "not_found", "message": "no job matches"})])
        );
        assert!(gone.done());
        assert_eq!(gone.error.unwrap().code, "not_found");
    }

    #[test]
    fn a_tail_shows_no_escape_sequences_and_counts_what_the_job_dropped() {
        let mut t = Tail::new("m:1".into());
        t.apply(&[
            json!({"t": "dropped", "bytes": 300}),
            out(300, "\u{1b}[31mred\u{1b}[0m\u{1b}]0;title\u{7}\n"),
        ]);
        assert_eq!(t.dropped, 300);
        assert_eq!(t.rows().collect::<Vec<_>>(), ["red"]);
    }

    #[test]
    fn a_tail_keeps_only_the_newest_lines() {
        let mut t = Tail::new("m:1".into());
        let text: String = (0..TAIL_LINES + 20)
            .map(|i| format!("line {i}\n"))
            .collect();
        t.apply(&[out(0, &text)]);
        let rows: Vec<&str> = t.rows().collect();
        assert_eq!(rows.len(), TAIL_LINES);
        assert_eq!(rows[0], "line 20");
        assert_eq!(rows[TAIL_LINES - 1], format!("line {}", TAIL_LINES + 19));
    }

    #[test]
    fn a_line_that_never_ends_is_cut_at_its_cap_so_memory_stays_bounded() {
        let mut t = Tail::new("m:1".into());
        let mut off = 0;
        for _ in 0..(TAIL_LINES + 50) {
            let chunk = "#".repeat(TAIL_LINE);
            t.apply(&[out(off, &chunk)]);
            off += chunk.len() as u64;
        }
        t.apply(&[out(off, &"=".repeat(10))]);
        let rows: Vec<&str> = t.rows().collect();
        assert_eq!(
            rows.len(),
            TAIL_LINES + 1,
            "the newest lines and the one still open"
        );
        assert!(rows.iter().all(|r| r.len() <= TAIL_LINE));
        assert_eq!(rows.last().copied(), Some("=========="));
        let held: usize = rows.iter().map(|r| r.len()).sum();
        assert!(held <= TAIL_LINE * (TAIL_LINES + 1), "{held}");
        let mut t = Tail::new("m:2".into());
        t.apply(&[out(0, &format!("{}\nrest", "a".repeat(TAIL_LINE - 1)))]);
        assert_eq!(
            t.rows().count(),
            2,
            "a line that ends at the cap is one line, not two"
        );
        let mut t = Tail::new("m:3".into());
        t.apply(&[out(0, &format!("{}\nrest", "a".repeat(TAIL_LINE)))]);
        assert_eq!(
            t.rows().collect::<Vec<_>>(),
            ["a".repeat(TAIL_LINE).as_str(), "rest"],
            "the newline right after a cut makes no empty line"
        );
    }

    #[test]
    fn a_runner_hands_back_what_its_threads_finished() {
        let r: Runner<u32> = Runner::new();
        r.spawn(|| 7).unwrap();
        r.spawn(|| 8).unwrap();
        let mut got = Vec::new();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while got.len() < 2 && std::time::Instant::now() < end {
            got.extend(r.take());
            thread::sleep(std::time::Duration::from_millis(5));
        }
        got.sort_unstable();
        assert_eq!(got, [7, 8]);
    }
}
