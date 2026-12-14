use crate::crypto::{
    approvals::{ceiling_word, parse_ceiling},
    trust::{PublicKeys, check_private_dir},
};
use crate::proto::hs::Ceiling;
use crate::sys::ipc::{self, CtlListener, CtlStream, same_user};
use crossbeam_channel::{Receiver, Sender, bounded, select};
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

// an approve line carries a whole proj-pub3: key
pub const REQ_MAX: usize = 4_096;
// a json request or a follow-up line: argv, env and input chunks fit, base64 included
pub const JSON_REQ_MAX: usize = 256 << 10;
const SELECTOR_MAX: usize = 1_008;
pub const RESP_MAX: u64 = 1 << 20;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
// how long a stopping server lets open streams write their last line before it closes them
const SAY_GOODBYE: Duration = Duration::from_millis(500);
// how long a finished stream waits for its reader to notice the hang-up
const READER_GRACE: Duration = Duration::from_millis(500);
// going online or offline makes several cloud calls of up to 30 s each plus two waits on the host loop,
// so the client waits longer than that rather than report a failure for a host that did go online
pub const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(120);
// a json stream is cut after this long without a line either way; the server sends a keepalive well before
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const KEEPALIVE: Duration = Duration::from_secs(10);
// json connections served at once; each holds a thread while its op runs
pub const STREAMS_MAX: usize = 16;
const OUT_QUEUE: usize = 64;
const IN_QUEUE: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtlReq {
    Status,
    Forget(String),
    // a relay host approves a key without a code: `approve <proj-pub3:...> <viewer|editor> [name]`
    Approve {
        public: PublicKeys,
        ceiling: Ceiling,
        name: Option<String>,
    },
    // a lan host also becomes a relay project: `go_online`; the answer is `online project=ID host=LABEL` or an error
    GoOnline,
    // only the relay front ends: `go_offline`; the answer is `offline` or an error
    GoOffline,
}

fn selector_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= SELECTOR_MAX && !s.chars().any(char::is_control)
}

impl CtlReq {
    // how long a client waits for the answer
    pub fn wait(&self) -> Duration {
        match self {
            Self::GoOnline | Self::GoOffline => LIFECYCLE_TIMEOUT,
            _ => IO_TIMEOUT,
        }
    }

    fn encode(&self) -> io::Result<String> {
        match self {
            Self::Status => Ok("status\n".into()),
            Self::GoOnline => Ok("go_online\n".into()),
            Self::GoOffline => Ok("go_offline\n".into()),
            Self::Forget(s) if selector_ok(s) => Ok(format!("forget {s}\n")),
            Self::Forget(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid forget selector",
            )),
            Self::Approve {
                public,
                ceiling,
                name,
            } => {
                let name = match name {
                    Some(n) if selector_ok(n) => format!(" {n}"),
                    Some(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid machine name",
                        ));
                    }
                    None => String::new(),
                };
                Ok(format!(
                    "approve {} {}{name}\n",
                    public.export(),
                    ceiling_word(*ceiling)
                ))
            }
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let line = line.strip_suffix('\n')?;
        match line {
            "status" => return Some(Self::Status),
            "go_online" => return Some(Self::GoOnline),
            "go_offline" => return Some(Self::GoOffline),
            _ => {}
        }
        if let Some(rest) = line.strip_prefix("approve ") {
            let mut it = rest.splitn(3, ' ');
            let public = PublicKeys::from_export(it.next()?)?;
            let ceiling = parse_ceiling(it.next()?)?;
            let name = match it.next() {
                Some(n) if selector_ok(n) => Some(n.to_owned()),
                Some(_) => return None,
                None => None,
            };
            return Some(Self::Approve {
                public,
                ceiling,
                name,
            });
        }
        let sel = line.strip_prefix("forget ")?;
        selector_ok(sel).then(|| Self::Forget(sel.to_string()))
    }
}

// one json request as the session runs it: lines go out through `emit`, follow-up client lines come in on `input`
pub struct Io {
    out: Sender<String>,
    input: Receiver<Value>,
    gone: Receiver<()>,
}

impl Io {
    // false once the client is gone; the op should stop then
    pub fn line(&self, line: String) -> bool {
        select! {
            send(self.out, line) -> r => r.is_ok(),
            recv(self.gone) -> _ => false,
        }
    }

    pub fn emit<T: serde::Serialize>(&self, v: &T) -> bool {
        match serde_json::to_string(v) {
            Ok(s) => self.line(s),
            Err(_) => false,
        }
    }

    // lines the client sent after its request, until it closed its side
    pub fn input(&self) -> &Receiver<Value> {
        &self.input
    }

    // disconnects when the client is gone
    pub fn gone(&self) -> &Receiver<()> {
        &self.gone
    }

    // an io whose lines land in `out` and whose input comes from `input`, for running ops in tests
    #[cfg(all(test, unix))]
    pub(crate) fn pair(input: Receiver<Value>) -> (Self, Receiver<String>, Sender<()>) {
        let (tx, rx) = bounded(OUT_QUEUE);
        let (gone_tx, gone) = bounded(0);
        (
            Self {
                out: tx,
                input,
                gone,
            },
            rx,
            gone_tx,
        )
    }
}

pub trait JsonOps: Send + Sync {
    fn run(&self, req: Value, io: &Io);
}

// answers the requests that take long enough to run beside the others
pub type Lifecycle = Arc<dyn Fn(CtlReq) -> String + Send + Sync>;

pub struct Handler {
    text: Box<dyn Fn(CtlReq) -> String + Send>,
    json: Option<Arc<dyn JsonOps>>,
    lifecycle: Option<Lifecycle>,
}

impl Handler {
    pub fn text(f: impl Fn(CtlReq) -> String + Send + 'static) -> Self {
        Self {
            text: Box::new(f),
            json: None,
            lifecycle: None,
        }
    }

    // going online and offline run on their own thread, so a status request is not held behind a cloud call
    pub fn with_lifecycle(mut self, f: Lifecycle) -> Self {
        self.lifecycle = Some(f);
        self
    }

    pub fn with_json(mut self, ops: Arc<dyn JsonOps>) -> Self {
        self.json = Some(ops);
        self
    }
}

struct Conn {
    sock: Arc<CtlStream>,
    thread: JoinHandle<()>,
}

pub struct CtlServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    // dropped to end every json stream
    halt: Option<Sender<()>>,
    conns: Arc<Mutex<Vec<Conn>>>,
    thread: Option<JoinHandle<()>>,
}

// the first candidate that takes a socket wins; vm shared folders (virtiofs, 9p) refuse unix sockets
pub fn serve_first(paths: &[PathBuf], handler: Handler) -> io::Result<CtlServer> {
    let mut last = io::Error::new(io::ErrorKind::InvalidInput, "no control socket path");
    for path in paths {
        match listen(path) {
            Ok(l) => return spawn(path, l, handler),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::AlreadyExists
                ) =>
            {
                return Err(e);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub fn serve(path: &Path, handler: Handler) -> io::Result<CtlServer> {
    let l = listen(path)?;
    spawn(path, l, handler)
}

fn listen(path: &Path) -> io::Result<CtlListener> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "control socket path has no parent",
        )
    })?;
    check_private_dir(dir)?;
    match ipc::is_socket(path) {
        Ok(true) => {
            if ipc::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another proj host is already running",
                ));
            }
            fs::remove_file(path)?;
        }
        Ok(false) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "control socket path exists and is not a socket",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    ipc::bind(path)
}

fn spawn(path: &Path, l: CtlListener, handler: Handler) -> io::Result<CtlServer> {
    let stop = Arc::new(AtomicBool::new(false));
    let (halt, halted) = bounded::<()>(0);
    let conns: Arc<Mutex<Vec<Conn>>> = Arc::default();
    let (s, c) = (stop.clone(), conns.clone());
    let thread = thread::Builder::new()
        .name("proj-ctl".into())
        .spawn(move || serve_loop(l, handler, s, c, halted))?;
    Ok(CtlServer {
        path: path.to_path_buf(),
        stop,
        halt: Some(halt),
        conns,
        thread: Some(thread),
    })
}

fn serve_loop(
    l: CtlListener,
    handler: Handler,
    stop: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<Conn>>>,
    halted: Receiver<()>,
) {
    for conn in l.incoming() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match conn {
            Ok(c) => {
                let _ = handle(c, &handler, &conns, &halted);
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

// reads through a shared socket, so the json reader thread and the writer can hold it at once
struct SharedRead(Arc<CtlStream>);

impl Read for SharedRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

// one line without its newline; None at a clean end, an error past `max` bytes
fn read_line_max(r: &mut impl BufRead, max: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let avail = r.fill_buf()?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        match avail.iter().position(|&b| b == b'\n') {
            Some(i) => {
                buf.extend_from_slice(&avail[..i]);
                r.consume(i + 1);
                break;
            }
            None => {
                let n = avail.len();
                buf.extend_from_slice(avail);
                r.consume(n);
            }
        }
        if buf.len() > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
    }
    if buf.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "line is not utf-8"))
}

fn handle(
    c: CtlStream,
    handler: &Handler,
    conns: &Arc<Mutex<Vec<Conn>>>,
    halted: &Receiver<()>,
) -> io::Result<()> {
    same_user(&c)?;
    c.set_read_timeout(Some(IO_TIMEOUT))?;
    c.set_write_timeout(Some(IO_TIMEOUT))?;
    let sock = Arc::new(c);
    let mut r = BufReader::new(SharedRead(sock.clone()));
    let first = read_line_max(&mut r, JSON_REQ_MAX);
    let line = match first {
        Ok(Some(l)) => l,
        Ok(None) | Err(_) => {
            (&*sock).write_all(b"error: unknown request\n")?;
            return sock.shutdown(Shutdown::Write);
        }
    };
    if !line.starts_with('{') {
        let parsed = (line.len() < REQ_MAX)
            .then(|| CtlReq::parse(&format!("{line}\n")))
            .flatten();
        if let (Some(req @ (CtlReq::GoOnline | CtlReq::GoOffline)), Some(f)) =
            (&parsed, &handler.lifecycle)
        {
            return answer_apart(sock, f.clone(), req.clone(), conns);
        }
        let resp = match parsed {
            Some(req) => (handler.text)(req),
            None => "error: unknown request\n".into(),
        };
        (&*sock).write_all(resp.as_bytes())?;
        return sock.shutdown(Shutdown::Write);
    }
    let Some(ops) = handler.json.clone() else {
        refuse(&sock, "unsupported", "this session takes no json requests")?;
        return Ok(());
    };
    let req = match serde_json::from_str::<Value>(&line) {
        Ok(v) if v.get("op").and_then(Value::as_str).is_some() => v,
        _ => {
            refuse(
                &sock,
                "usage",
                "a json request is one object with an \"op\"",
            )?;
            return Ok(());
        }
    };
    let mut live = crate::sys::lock(conns);
    live.retain(|c| !c.thread.is_finished());
    if live.len() >= STREAMS_MAX {
        drop(live);
        refuse(&sock, "busy", "too many control requests at once")?;
        return Ok(());
    }
    let s = sock.clone();
    let halted = halted.clone();
    let thread = thread::Builder::new()
        .name("proj-ctl-json".into())
        .spawn(move || serve_json(s, r, req, ops, halted))?;
    live.push(Conn { sock, thread });
    Ok(())
}

fn answer_apart(
    sock: Arc<CtlStream>,
    f: Lifecycle,
    req: CtlReq,
    conns: &Arc<Mutex<Vec<Conn>>>,
) -> io::Result<()> {
    let mut live = crate::sys::lock(conns);
    live.retain(|c| !c.thread.is_finished());
    if live.len() >= STREAMS_MAX {
        drop(live);
        (&*sock).write_all(b"error: too many control requests at once\n")?;
        return sock.shutdown(Shutdown::Write);
    }
    let s = sock.clone();
    let thread = thread::Builder::new()
        .name("proj-ctl-life".into())
        .spawn(move || {
            let resp = f(req);
            let _ = (&*s).write_all(resp.as_bytes());
            let _ = s.shutdown(Shutdown::Write);
        })?;
    live.push(Conn { sock, thread });
    Ok(())
}

fn error_line(code: &str, message: &str) -> String {
    serde_json::json!({"t": "error", "code": code, "message": message}).to_string()
}

const END: &str = "{\"t\":\"end\"}\n";
const ALIVE: &str = "{\"t\":\"keepalive\"}\n";

fn refuse(sock: &CtlStream, code: &str, message: &str) -> io::Result<()> {
    let mut text = error_line(code, message);
    text.push('\n');
    text.push_str(END);
    (&*sock).write_all(text.as_bytes())?;
    sock.shutdown(Shutdown::Both)
}

// the connection's writer: op lines as they come, a keepalive after each quiet spell, then the end line
fn serve_json(
    sock: Arc<CtlStream>,
    mut r: BufReader<SharedRead>,
    req: Value,
    ops: Arc<dyn JsonOps>,
    halted: Receiver<()>,
) {
    let _ = sock.set_write_timeout(Some(IDLE_TIMEOUT));
    let _ = sock.set_read_timeout(None);
    let (in_tx, in_rx) = bounded::<Value>(IN_QUEUE);
    let reader = thread::Builder::new()
        .name("proj-ctl-in".into())
        .spawn(move || {
            while let Ok(Some(l)) = read_line_max(&mut r, JSON_REQ_MAX) {
                let Ok(v) = serde_json::from_str::<Value>(&l) else {
                    return;
                };
                if in_tx.send(v).is_err() {
                    return;
                }
            }
        });
    let (out_tx, out_rx) = bounded::<String>(OUT_QUEUE);
    let (gone_tx, gone_rx) = bounded::<()>(0);
    let io = Io {
        out: out_tx,
        input: in_rx,
        gone: gone_rx,
    };
    let worker = thread::Builder::new()
        .name("proj-ctl-op".into())
        .spawn(move || ops.run(req, &io));
    let ended = match &worker {
        Ok(_) => pump(&sock, &out_rx, &halted),
        Err(e) => {
            let _ = write_line(&sock, &error_line("io", &e.to_string()));
            true
        }
    };
    if ended {
        let _ = (&*sock).write_all(END.as_bytes());
    }
    drop(gone_tx);
    drop(out_rx);
    ipc::hang_up(&sock);
    // a reader still blocked after the hang-up is left to end when the client closes
    if let Ok(r) = reader {
        join_within(r, READER_GRACE);
    }
    // an op that ended is joined; one still blocked in a call finishes on its own and finds the client gone
    if let Ok(w) = worker
        && (ended || w.is_finished())
    {
        let _ = w.join();
    }
}

fn join_within(t: JoinHandle<()>, grace: Duration) {
    let until = std::time::Instant::now() + grace;
    while !t.is_finished() && std::time::Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
    if t.is_finished() {
        let _ = t.join();
    }
}

fn write_line(sock: &CtlStream, line: &str) -> io::Result<()> {
    let mut w = io::BufWriter::new(sock);
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
}

// true when the op finished and every line went out
fn pump(sock: &CtlStream, out: &Receiver<String>, halted: &Receiver<()>) -> bool {
    loop {
        select! {
            recv(out) -> m => match m {
                Ok(line) => {
                    if line.len() as u64 >= RESP_MAX || line.contains('\n') {
                        let _ = write_line(sock, &error_line("protocol", "an answer line was too long"));
                        return false;
                    }
                    if write_line(sock, &line).is_err() {
                        return false;
                    }
                }
                Err(_) => return true,
            },
            recv(halted) -> _ => {
                let _ = write_line(sock, &error_line("offline", "the session is stopping"));
                return false;
            }
            default(KEEPALIVE) => {
                if (&*sock).write_all(ALIVE.as_bytes()).is_err() {
                    return false;
                }
            }
        }
    }
}

impl Drop for CtlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.halt = None;
        let _ = ipc::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let live: Vec<Conn> = std::mem::take(&mut *crate::sys::lock(&self.conns));
        // every stream is told the session is stopping before its socket is closed on it
        let until = std::time::Instant::now() + SAY_GOODBYE;
        for c in &live {
            while !c.thread.is_finished() && std::time::Instant::now() < until {
                thread::sleep(Duration::from_millis(5));
            }
        }
        for c in live {
            ipc::hang_up(&c.sock);
            let _ = c.thread.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

pub fn request(path: &Path, req: &CtlReq) -> io::Result<String> {
    let line = req.encode()?;
    let c = ipc::connect(path)?;
    same_user(&c)?;
    c.set_read_timeout(Some(req.wait()))?;
    c.set_write_timeout(Some(IO_TIMEOUT))?;
    (&c).write_all(line.as_bytes())?;
    // a server that answered and hung up first makes the half-close fail, with its reply still readable
    match c.shutdown(Shutdown::Write) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotConnected => {}
        Err(e) => return Err(e),
    }
    let mut out = String::new();
    (&c).take(RESP_MAX).read_to_string(&mut out)?;
    Ok(out)
}

// one line the session sent: the raw text, which --json passes on as it is, and its parse
#[derive(Clone, Debug)]
pub struct Line {
    pub raw: String,
    pub value: Value,
}

impl Line {
    pub fn kind(&self) -> &str {
        self.value.get("t").and_then(Value::as_str).unwrap_or("")
    }
}

// the client side of one json request; lines are read until the end line, keepalives are skipped
pub struct JsonCall {
    sock: Arc<CtlStream>,
    r: BufReader<SharedRead>,
    done: bool,
}

// writes follow-up lines from another thread, as stdin forwarding does
#[derive(Clone)]
pub struct JsonSender(Arc<CtlStream>);

impl JsonSender {
    pub fn send(&self, v: &Value) -> io::Result<()> {
        let line = v.to_string();
        if line.len() > JSON_REQ_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "line too long"));
        }
        write_line(&self.0, &line)
    }

    // no more follow-up lines
    pub fn close(&self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

pub fn call(path: &Path, req: &Value) -> io::Result<JsonCall> {
    let line = req.to_string();
    if !line.starts_with('{') || line.len() > JSON_REQ_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a json request is one object of at most 256 KiB",
        ));
    }
    let c = ipc::connect(path)?;
    same_user(&c)?;
    c.set_read_timeout(Some(IDLE_TIMEOUT))?;
    c.set_write_timeout(Some(IDLE_TIMEOUT))?;
    let sock = Arc::new(c);
    write_line(&sock, &line)?;
    Ok(JsonCall {
        r: BufReader::new(SharedRead(sock.clone())),
        sock,
        done: false,
    })
}

impl JsonCall {
    pub fn sender(&self) -> JsonSender {
        JsonSender(self.sock.clone())
    }

    // the next line, None after the end line; a session that goes away without one is an error
    pub fn next_line(&mut self) -> io::Result<Option<Line>> {
        if self.done {
            return Ok(None);
        }
        loop {
            let raw = match read_line_max(&mut self.r, RESP_MAX as usize) {
                Ok(Some(l)) => l,
                Ok(None) => {
                    self.done = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the session closed the request before it finished",
                    ));
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    self.done = true;
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the session went quiet for 60 s",
                    ));
                }
                Err(e) => {
                    self.done = true;
                    return Err(e);
                }
            };
            let value: Value = serde_json::from_str(&raw).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the session sent a malformed line",
                )
            })?;
            let line = Line { raw, value };
            match line.kind() {
                "keepalive" => continue,
                "end" => {
                    self.done = true;
                    return Ok(None);
                }
                _ => return Ok(Some(line)),
            }
        }
    }
}

impl Drop for JsonCall {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(Shutdown::Both);
    }
}

// the answer to go_online, which a client reads back with `parse_online`
pub fn online_reply(project_id: &str, host: &str) -> String {
    let mut out = String::from("online");
    for (k, v) in [("project", project_id), ("host", host)] {
        out.push(' ');
        out.push_str(k);
        out.push('=');
        crate::tui::escape_into(&mut out, v);
    }
    out.push('\n');
    out
}

// the project id and the label a guest joins by, from a go_online answer
pub fn parse_online(text: &str) -> Option<(String, String)> {
    let mut it = text.trim_end().strip_prefix("online ")?.split(' ');
    let project = it.next()?.strip_prefix("project=")?;
    let host = it.next()?.strip_prefix("host=")?;
    it.next()
        .is_none()
        .then(|| (crate::tui::unescape(project), crate::tui::unescape(host)))
}

// waits on `rx` and the client going away together; used by ops that block on their own channel
pub fn recv_or_gone<T>(rx: &Receiver<T>, io: &Io) -> Option<T> {
    select! {
        recv(rx) -> m => m.ok(),
        recv(io.gone) -> _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approve_requests_round_trip_and_refuse_bad_keys_or_roles() {
        let public = crate::crypto::trust::test_keys(4);
        let req = CtlReq::Approve {
            public: public.clone(),
            ceiling: Ceiling::Editor,
            name: Some("proj web".into()),
        };
        let line = req.encode().unwrap();
        assert!(line.len() <= REQ_MAX, "{}", line.len());
        assert_eq!(CtlReq::parse(&line), Some(req));
        let bare = CtlReq::Approve {
            public: public.clone(),
            ceiling: Ceiling::Viewer,
            name: None,
        };
        assert_eq!(CtlReq::parse(&bare.encode().unwrap()), Some(bare));
        let export = public.export();
        assert_eq!(CtlReq::parse(&format!("approve {export} owner\n")), None);
        assert_eq!(CtlReq::parse("approve proj-pub3:AAAA editor\n"), None);
        assert_eq!(CtlReq::parse(&format!("approve {export}\n")), None);
        assert_eq!(
            CtlReq::parse("forget laptop\n"),
            Some(CtlReq::Forget("laptop".into()))
        );
    }

    #[test]
    fn serve_first_skips_a_dir_that_cannot_hold_the_socket() {
        let base = std::env::temp_dir().join(format!("proj-ctl-{}", std::process::id()));
        let good = base.join("run");
        crate::sys::private::create_dir(&good).unwrap();
        let bad = base.join("missing").join("t.sock");
        let ok = good.join("t.sock");
        let srv = serve_first(
            &[bad.clone(), ok.clone()],
            Handler::text(|_| "pong\n".into()),
        )
        .unwrap();
        assert_eq!(request(&ok, &CtlReq::Status).unwrap(), "pong\n");
        assert!(!bad.exists());
        assert!(matches!(
            serve_first(std::slice::from_ref(&ok), Handler::text(|_| String::new())).map(|_| ()),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse
        ));
        drop(srv);
        assert!(!ok.exists());
        let _ = fs::remove_dir_all(&base);
    }

    fn sock_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let d =
            std::env::temp_dir().join(format!("proj-ctlj-{tag}-{}", crate::crypto::trust::hex(&r)));
        crate::sys::private::create_dir(&d).unwrap();
        d
    }

    // echoes the request, streams `n` lines, waits on input when asked, then ends
    struct Echo;

    impl JsonOps for Echo {
        fn run(&self, req: Value, io: &Io) {
            match req["op"].as_str() {
                Some("echo") => {
                    io.emit(&serde_json::json!({"t": "result", "data": req}));
                }
                Some("stream") => {
                    for i in 0..req["n"].as_u64().unwrap_or(0) {
                        if !io.emit(&serde_json::json!({"t": "out", "i": i})) {
                            return;
                        }
                    }
                }
                Some("input") => {
                    let mut got = Vec::new();
                    while let Some(v) = recv_or_gone(io.input(), io) {
                        got.push(v["x"].clone());
                    }
                    io.emit(&serde_json::json!({"t": "result", "data": got}));
                }
                Some("slow") => {
                    thread::sleep(Duration::from_millis(req["ms"].as_u64().unwrap_or(0)));
                    io.emit(&serde_json::json!({"t": "result", "data": "late"}));
                }
                Some("big") => {
                    io.line("x".repeat(RESP_MAX as usize));
                }
                _ => {
                    io.emit(&serde_json::json!({"t": "error", "code": "usage", "message": "unknown op"}));
                }
            }
        }
    }

    fn lines(call: &mut JsonCall) -> Vec<Line> {
        let mut v = Vec::new();
        while let Some(l) = call.next_line().unwrap() {
            v.push(l);
        }
        v
    }

    #[test]
    fn json_requests_round_trip_beside_the_text_ones() {
        let d = sock_dir("rt");
        let p = d.join("t.sock");
        let srv = serve(
            &p,
            Handler::text(|r| format!("{r:?}\n")).with_json(Arc::new(Echo)),
        )
        .unwrap();
        assert_eq!(request(&p, &CtlReq::Status).unwrap(), "Status\n");

        let req = serde_json::json!({"op": "echo", "argv": ["echo", "hi"]});
        let mut c = call(&p, &req).unwrap();
        let got = lines(&mut c);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind(), "result");
        assert_eq!(got[0].value["data"], req);
        assert!(
            c.next_line().unwrap().is_none(),
            "nothing after the end line"
        );

        let mut c = call(&p, &serde_json::json!({"op": "stream", "n": 300})).unwrap();
        let got = lines(&mut c);
        assert_eq!(got.len(), 300, "every streamed line arrives, in order");
        assert!(
            got.iter()
                .enumerate()
                .all(|(i, l)| l.value["i"] == i as u64)
        );

        let mut c = call(&p, &serde_json::json!({"op": "input"})).unwrap();
        let s = c.sender();
        for x in 0..3 {
            s.send(&serde_json::json!({"x": x})).unwrap();
        }
        s.close();
        let got = lines(&mut c);
        assert_eq!(got[0].value["data"], serde_json::json!([0, 1, 2]));

        let mut c = call(&p, &serde_json::json!({"op": "nope"})).unwrap();
        assert_eq!(lines(&mut c)[0].value["code"], "usage");
        drop(srv);
        let _ = fs::remove_dir_all(&d);
    }

    fn raw(p: &Path, line: &[u8]) -> String {
        let c = ipc::connect(p).unwrap();
        c.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let _ = (&c).write_all(line);
        let _ = c.shutdown(Shutdown::Write);
        let mut out = String::new();
        let _ = (&c).take(RESP_MAX).read_to_string(&mut out);
        out
    }

    #[test]
    fn json_requests_are_bounded_and_refused_without_an_op() {
        let d = sock_dir("bounds");
        let p = d.join("t.sock");
        let srv = serve(
            &p,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(Echo)),
        )
        .unwrap();
        let mut long = vec![b'{'; JSON_REQ_MAX + 10];
        long.push(b'\n');
        assert_eq!(raw(&p, &long), "error: unknown request\n");
        let mut text = vec![b's'; REQ_MAX + 10];
        text.push(b'\n');
        assert_eq!(raw(&p, &text), "error: unknown request\n");
        let r = raw(&p, b"{\"argv\":[]}\n");
        assert_eq!(
            r,
            "{\"code\":\"usage\",\"message\":\"a json request is one object with an \\\"op\\\"\",\"t\":\"error\"}\n{\"t\":\"end\"}\n"
        );
        assert!(raw(&p, b"{not json\n").contains("\"code\":\"usage\""));
        let r = raw(&p, b"{\"op\":\"big\"}\n");
        assert!(
            r.contains("\"code\":\"protocol\""),
            "{}",
            &r[..r.len().min(200)]
        );
        assert!(
            !r.contains("{\"t\":\"end\"}"),
            "a cut stream has no end line"
        );
        assert!(call(&p, &serde_json::json!({"op": "x".repeat(JSON_REQ_MAX)})).is_err());

        let text_only = d.join("u.sock");
        let srv2 = serve(&text_only, Handler::text(|_| "ok\n".into())).unwrap();
        assert!(raw(&text_only, b"{\"op\":\"echo\"}\n").contains("\"code\":\"unsupported\""));
        assert_eq!(raw(&text_only, b"status\n"), "ok\n");
        drop((srv, srv2));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_quiet_op_is_kept_alive_and_its_end_still_arrives() {
        let d = sock_dir("alive");
        let p = d.join("t.sock");
        let srv = serve(
            &p,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(Echo)),
        )
        .unwrap();
        let ms = KEEPALIVE.as_millis() as u64 + 1500;
        let c = ipc::connect(&p).unwrap();
        c.set_read_timeout(Some(IDLE_TIMEOUT)).unwrap();
        write_line(&c, &serde_json::json!({"op": "slow", "ms": ms}).to_string()).unwrap();
        let mut out = String::new();
        (&c).take(RESP_MAX).read_to_string(&mut out).unwrap();
        let ls: Vec<&str> = out.lines().collect();
        assert_eq!(ls.first(), Some(&"{\"t\":\"keepalive\"}"), "{out}");
        assert_eq!(ls.last(), Some(&"{\"t\":\"end\"}"));
        assert!(out.contains("\"late\""));
        drop(srv);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn dropping_the_server_ends_open_streams() {
        let d = sock_dir("halt");
        let p = d.join("t.sock");
        let srv = serve(
            &p,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(Echo)),
        )
        .unwrap();
        let mut c = call(&p, &serde_json::json!({"op": "input"})).unwrap();
        thread::sleep(Duration::from_millis(100));
        drop(srv);
        match c.next_line() {
            Ok(Some(l)) => assert_eq!(l.value["code"], "offline"),
            other => panic!("{other:?}"),
        }
        assert!(c.next_line().is_err(), "a halted stream has no end line");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_online_and_offline_requests_round_trip_and_wait_longer_than_the_rest() {
        for req in [CtlReq::GoOnline, CtlReq::GoOffline] {
            let line = req.encode().unwrap();
            assert!(line.ends_with('\n') && line.len() < 32, "{line:?}");
            assert_eq!(CtlReq::parse(&line), Some(req.clone()));
            assert_eq!(req.wait(), LIFECYCLE_TIMEOUT);
        }
        assert_eq!(CtlReq::GoOnline.encode().unwrap(), "go_online\n");
        assert_eq!(CtlReq::GoOffline.encode().unwrap(), "go_offline\n");
        assert_eq!(CtlReq::Status.wait(), IO_TIMEOUT);
        assert_eq!(CtlReq::parse("go_online now\n"), None);
        assert_eq!(CtlReq::parse("go_online"), None);
        assert_eq!(CtlReq::parse("GO_ONLINE\n"), None);
    }

    #[test]
    fn an_online_answer_round_trips_with_awkward_text() {
        let line = online_reply("p_1", "proj.sh/my web");
        assert_eq!(line, "online project=p_1 host=proj.sh/my%20web\n");
        assert_eq!(
            parse_online(&line),
            Some(("p_1".into(), "proj.sh/my web".into()))
        );
        assert_eq!(parse_online("error not signed in\n"), None);
        assert_eq!(parse_online("online project=a\n"), None);
        assert_eq!(parse_online("online project=a host=b extra=c\n"), None);
        assert_eq!(parse_online("online host=b project=a\n"), None);
    }

    #[test]
    fn going_online_runs_apart_so_a_status_request_is_answered_meanwhile() {
        let d = sock_dir("life");
        let p = d.join("t.sock");
        let (started_tx, started) = bounded::<()>(1);
        let (release_tx, release) = bounded::<()>(0);
        let life: Lifecycle = Arc::new(move |req| match req {
            CtlReq::GoOnline => {
                let _ = started_tx.send(());
                let _ = release.recv_timeout(Duration::from_secs(10));
                online_reply("p1", "proj.sh/web")
            }
            _ => "offline\n".into(),
        });
        let srv = serve(
            &p,
            Handler::text(|req| match req {
                CtlReq::Status => "session role=host\n".into(),
                _ => "error sync path\n".into(),
            })
            .with_lifecycle(life),
        )
        .unwrap();
        let pc = p.clone();
        let online = thread::spawn(move || request(&pc, &CtlReq::GoOnline).unwrap());
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(request(&p, &CtlReq::Status).unwrap(), "session role=host\n");
        release_tx.send(()).unwrap();
        assert_eq!(
            parse_online(&online.join().unwrap()),
            Some(("p1".into(), "proj.sh/web".into()))
        );
        assert_eq!(request(&p, &CtlReq::GoOffline).unwrap(), "offline\n");
        drop(srv);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_lifecycle_the_text_handler_answers_online_and_offline() {
        let d = sock_dir("nolife");
        let p = d.join("t.sock");
        let srv = serve(&p, Handler::text(|req| format!("{req:?}\n"))).unwrap();
        assert_eq!(request(&p, &CtlReq::GoOnline).unwrap(), "GoOnline\n");
        assert_eq!(request(&p, &CtlReq::GoOffline).unwrap(), "GoOffline\n");
        drop(srv);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_line_reader_stops_at_its_bound() {
        let mut r = io::Cursor::new(b"abc\ndef".to_vec());
        assert_eq!(read_line_max(&mut r, 10).unwrap().as_deref(), Some("abc"));
        assert_eq!(read_line_max(&mut r, 10).unwrap().as_deref(), Some("def"));
        assert_eq!(read_line_max(&mut r, 10).unwrap(), None);
        let mut r = BufReader::with_capacity(4, io::Cursor::new(b"0123456789abc\n".to_vec()));
        assert!(read_line_max(&mut r, 8).is_err());
    }
}
