use crate::crypto::{
    approvals::{ceiling_word, parse_ceiling},
    trust::{PublicKeys, check_private_dir},
};
use crate::proto::hs::Ceiling;
use crate::sys::ipc::{self, CtlListener, CtlStream, same_user};
use crossbeam_channel::{Receiver, Sender, after, bounded, select, unbounded};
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
// a session that runs answers its status at once
const REPORT_WAIT: Duration = Duration::from_secs(1);
// how long a finished stream waits for its reader to stop, and for a client to close its end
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

// what only a running host takes, bar `sync`. any other session, as an older proj, answers these as unknown
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionReq {
    // every session: deliver what is held, or report on a pass already started
    Sync { pass: Option<u64> },
    // whether the host's fronts are up: `up` or `starting`
    Up,
    // quit cleanly; `keep` lets go of a relay project instead of deleting it
    Stop { keep: bool },
    // the open pairing and approval requests, one record a line
    Pending,
    Answer { id: String, answer: Answer },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Accept {
        role: Option<Ceiling>,
        remember: bool,
    },
    Reject {
        forever: bool,
    },
}

pub const UNKNOWN_REQUEST: &str = "error: unknown request\n";

// whether a session did not know the request at all
pub fn is_unknown_request(reply: &str) -> bool {
    reply == UNKNOWN_REQUEST
}

pub fn request_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl SessionReq {
    fn encode(&self) -> io::Result<String> {
        match self {
            Self::Up => Ok("up\n".into()),
            Self::Sync { pass: None } => Ok("sync\n".into()),
            Self::Sync { pass: Some(p) } => Ok(format!("sync {p}\n")),
            Self::Stop { keep: false } => Ok("stop\n".into()),
            Self::Stop { keep: true } => Ok("stop keep\n".into()),
            Self::Pending => Ok("pending\n".into()),
            Self::Answer { id, answer } if request_id_ok(id) => Ok(match *answer {
                Answer::Accept {
                    role: Some(_),
                    remember: true,
                } => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "an answer takes a role or remember, not both",
                    ));
                }
                Answer::Accept {
                    role: Some(c),
                    remember: false,
                } => format!("accept {id} {}\n", ceiling_word(c)),
                Answer::Accept {
                    role: None,
                    remember: true,
                } => format!("accept {id} remember\n"),
                Answer::Accept {
                    role: None,
                    remember: false,
                } => format!("accept {id}\n"),
                Answer::Reject { forever: false } => format!("reject {id}\n"),
                Answer::Reject { forever: true } => format!("reject {id} forever\n"),
            }),
            Self::Answer { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid request id",
            )),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line.strip_suffix('\n')?.split(' ').collect();
        let answer = |id: &str, answer| {
            request_id_ok(id).then(|| Self::Answer {
                id: id.to_owned(),
                answer,
            })
        };
        let accept = |role, remember| Answer::Accept { role, remember };
        match words.as_slice() {
            ["up"] => Some(Self::Up),
            ["sync"] => Some(Self::Sync { pass: None }),
            ["sync", p] => Some(Self::Sync {
                pass: Some(p.parse().ok()?),
            }),
            ["stop"] => Some(Self::Stop { keep: false }),
            ["stop", "keep"] => Some(Self::Stop { keep: true }),
            ["pending"] => Some(Self::Pending),
            ["accept", id] => answer(id, accept(None, false)),
            ["accept", id, "remember"] => answer(id, accept(None, true)),
            ["accept", id, role] => answer(id, accept(Some(parse_ceiling(role)?), false)),
            ["reject", id] => answer(id, Answer::Reject { forever: false }),
            ["reject", id, "forever"] => answer(id, Answer::Reject { forever: true }),
            _ => None,
        }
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
    session: Option<Box<dyn Fn(SessionReq) -> String + Send>>,
}

impl Handler {
    pub fn text(f: impl Fn(CtlReq) -> String + Send + 'static) -> Self {
        Self {
            text: Box::new(f),
            json: None,
            lifecycle: None,
            session: None,
        }
    }

    pub fn with_session(mut self, f: impl Fn(SessionReq) -> String + Send + 'static) -> Self {
        self.session = Some(Box::new(f));
        self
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
    // open until a later stream, as windows drops what a client has yet to read when lines of its own were left unread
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
    claim: Option<ipc::Claim>,
    // the socket file this server made
    bound: Option<(u64, u64)>,
}

// how long to wait for whoever holds a socket that does not answer: it is starting up or going away
const CLAIM_WAIT: Duration = Duration::from_millis(500);

// the first candidate that takes a socket wins; vm shared folders (virtiofs, 9p) refuse unix sockets
pub fn serve_first(paths: &[PathBuf], handler: Handler) -> io::Result<CtlServer> {
    let mut last = io::Error::new(io::ErrorKind::InvalidInput, "no control socket path");
    for path in paths {
        match listen(path) {
            Ok((l, claim)) => return spawn(path, l, claim, handler),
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
    let (l, claim) = listen(path)?;
    spawn(path, l, claim, handler)
}

fn taken() -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrInUse,
        "another proj host is already running",
    )
}

// the claim is held around the check, the removal of a stale file and the bind, and then for as long as the
// server lives. a session of an older proj takes none and is found by its answering socket
fn listen(path: &Path) -> io::Result<(CtlListener, ipc::Claim)> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "control socket path has no parent",
        )
    })?;
    check_private_dir(dir)?;
    let until = std::time::Instant::now() + CLAIM_WAIT;
    let claim = loop {
        if let Some(c) = ipc::Claim::take(path)? {
            break c;
        }
        if ipc::connect(path).is_ok() || std::time::Instant::now() >= until {
            return Err(taken());
        }
        thread::sleep(Duration::from_millis(5));
    };
    match ipc::is_socket(path) {
        Ok(true) => {
            if ipc::connect(path).is_ok() {
                return Err(taken());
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
    Ok((ipc::bind(path)?, claim))
}

fn spawn(
    path: &Path,
    l: CtlListener,
    claim: ipc::Claim,
    handler: Handler,
) -> io::Result<CtlServer> {
    let bound = ipc::identity(path);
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
        claim: Some(claim),
        bound,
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
        let short = (line.len() < REQ_MAX).then(|| format!("{line}\n"));
        let parsed = short.as_deref().and_then(CtlReq::parse);
        if let (Some(req @ (CtlReq::GoOnline | CtlReq::GoOffline)), Some(f)) =
            (&parsed, &handler.lifecycle)
        {
            return answer_apart(sock, f.clone(), req.clone(), conns);
        }
        let resp = match parsed {
            Some(req) => (handler.text)(req),
            None => match (
                &handler.session,
                short.as_deref().and_then(SessionReq::parse),
            ) {
                (Some(f), Some(req)) => f(req),
                _ => UNKNOWN_REQUEST.into(),
            },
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
    ipc::finish(sock, READER_GRACE);
    Ok(())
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
    // a reader that does not stop is left to end when the client closes
    if let Ok(r) = reader {
        join_within(r, READER_GRACE, || ipc::stop_reading(&sock));
    }
    ipc::finish(&sock, READER_GRACE);
    // an op that ended is joined; one still blocked in a call finishes on its own and finds the client gone
    if let Ok(w) = worker
        && (ended || w.is_finished())
    {
        let _ = w.join();
    }
}

fn join_within(t: JoinHandle<()>, grace: Duration, stop: impl Fn()) {
    let until = std::time::Instant::now() + grace;
    while !t.is_finished() && std::time::Instant::now() < until {
        stop();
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
        // a path that is someone else's by now cannot wake our accept, so that thread is left behind
        if ipc::identity(&self.path) == self.bound {
            // nor can one that is gone, which windows does not tell apart
            if ipc::connect(&self.path).is_ok()
                && let Some(t) = self.thread.take()
            {
                let _ = t.join();
            }
            // gone with the listener and under the claim, so a successor's socket is never the one removed
            let _ = fs::remove_file(&self.path);
        }
        self.claim = None;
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
    }
}

pub fn request(path: &Path, req: &CtlReq) -> io::Result<String> {
    exchange(path, &req.encode()?, req.wait())
}

pub fn request_session(path: &Path, req: &SessionReq) -> io::Result<String> {
    exchange(path, &req.encode()?, IO_TIMEOUT)
}

// the status of every session that answers, all asked at once: one that is suspended costs the rest no time, and
// nothing is waited for once `stop` is told
pub fn reports(paths: &[PathBuf], stop: &Receiver<()>) -> Vec<(PathBuf, String)> {
    let (tx, rx) = unbounded();
    for (i, p) in paths.iter().enumerate() {
        let (tx, p) = (tx.clone(), p.clone());
        let _ = thread::Builder::new()
            .name("proj-ctl-ask".into())
            .spawn(move || {
                let line = CtlReq::Status.encode();
                let r = line.and_then(|l| talk(ipc::connect_now(&p)?, &l, REPORT_WAIT));
                let _ = tx.send((i, r));
            });
    }
    drop(tx);
    let over = after(REPORT_WAIT);
    let mut out = vec![None; paths.len()];
    loop {
        select! {
            recv(rx) -> m => match m {
                Ok((i, r)) => out[i] = r.ok(),
                Err(_) => break,
            },
            recv(stop) -> _ => return Vec::new(),
            recv(over) -> _ => break,
        }
    }
    let found = paths.iter().zip(out);
    found.filter_map(|(p, r)| Some((p.clone(), r?))).collect()
}

fn exchange(path: &Path, line: &str, wait: Duration) -> io::Result<String> {
    talk(ipc::connect(path)?, line, wait)
}

fn talk(c: CtlStream, line: &str, wait: Duration) -> io::Result<String> {
    same_user(&c)?;
    c.set_read_timeout(Some(wait))?;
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

    // no more follow-up lines, from a thread beside the one that reads the answer. windows can lose the end of what is
    // written while an answer is waited for, so an empty line says it as well
    pub fn close(&self) {
        let _ = (&*self.0).write_all(b"\n");
        let _ = self.0.shutdown(Shutdown::Write);
    }

    // ends the whole request, also for the thread that reads its lines
    pub fn hang_up(&self) {
        ipc::hang_up(&self.0);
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
    // how long the next line may take, for an op that answers at once
    pub fn within(self, wait: Duration) -> io::Result<Self> {
        match self.sock.set_read_timeout(Some(wait)) {
            // macos refuses it once the other end has closed, and the whole answer is here by then
            Err(e) if e.kind() != io::ErrorKind::InvalidInput => Err(e),
            _ => Ok(self),
        }
    }

    pub fn sender(&self) -> JsonSender {
        JsonSender(self.sock.clone())
    }

    // no more follow-up lines, said before the answer is waited for
    pub fn end_input(&mut self) {
        let _ = self.sock.shutdown(Shutdown::Write);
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
        ipc::hang_up(&self.sock);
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
    fn session_requests_round_trip_and_refuse_bad_ids_and_roles() {
        let answer = |id: &str, answer| SessionReq::Answer {
            id: id.into(),
            answer,
        };
        for req in [
            SessionReq::Stop { keep: false },
            SessionReq::Stop { keep: true },
            SessionReq::Pending,
            SessionReq::Sync { pass: None },
            SessionReq::Sync { pass: Some(4) },
            SessionReq::Up,
            answer(
                "pair-3-ab12",
                Answer::Accept {
                    role: None,
                    remember: false,
                },
            ),
            answer(
                "pair-3-ab12",
                Answer::Accept {
                    role: Some(Ceiling::Viewer),
                    remember: false,
                },
            ),
            answer(
                "exec-1-cd34",
                Answer::Accept {
                    role: None,
                    remember: true,
                },
            ),
            answer("exec-1-cd34", Answer::Reject { forever: true }),
            answer("pair-3-ab12", Answer::Reject { forever: false }),
        ] {
            assert_eq!(SessionReq::parse(&req.encode().unwrap()), Some(req));
        }
        assert!(
            answer("a b", Answer::Reject { forever: false })
                .encode()
                .is_err()
        );
        assert_eq!(SessionReq::parse("accept x-1 owner\n"), None);
        assert_eq!(SessionReq::parse("stop now\n"), None);
        assert_eq!(SessionReq::parse("status\n"), None);
    }

    #[test]
    fn a_session_without_these_requests_answers_them_as_an_older_proj_does() {
        let d = sock_dir("sess");
        let old = d.join("o.sock");
        let new = d.join("n.sock");
        let plain = serve(&old, Handler::text(|_| "ok\n".into())).unwrap();
        let host = serve(
            &new,
            Handler::text(|_| "ok\n".into()).with_session(|r| format!("{r:?}\n")),
        )
        .unwrap();
        let r = request_session(&old, &SessionReq::Pending).unwrap();
        assert!(is_unknown_request(&r), "{r}");
        assert_eq!(
            request_session(&new, &SessionReq::Pending).unwrap(),
            "Pending\n"
        );
        assert_eq!(request(&new, &CtlReq::Status).unwrap(), "ok\n");
        drop((plain, host));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn suspended_sessions_cost_one_short_wait_and_none_once_told_to_stop() {
        let d = sock_dir("mute");
        let mutes: Vec<PathBuf> = (0..4).map(|i| d.join(format!("m{i}.sock"))).collect();
        // bound and never accepting, as a process stopped by ctrl-z is
        let _held: Vec<_> = mutes.iter().map(|p| ipc::bind(p).unwrap()).collect();
        let live = d.join("a.sock");
        let _srv = serve(&live, Handler::text(|_| "session role=guest\n".into())).unwrap();
        let mut all = mutes.clone();
        all.insert(2, live.clone());
        let at = std::time::Instant::now();
        let found = reports(&all, &crossbeam_channel::never());
        assert_eq!(found, [(live, "session role=guest\n".to_owned())]);
        assert!(at.elapsed() < REPORT_WAIT * 2, "{:?}", at.elapsed());

        let (stop, stopped) = bounded::<()>(1);
        drop(stop);
        let at = std::time::Instant::now();
        assert!(reports(&mutes, &stopped).is_empty());
        assert!(at.elapsed() < REPORT_WAIT / 2, "{:?}", at.elapsed());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_server_whose_socket_is_gone_still_stops() {
        let d = sock_dir("gone");
        let srv = serve(&d.join("g.sock"), Handler::text(|_| "ok\n".into())).unwrap();
        fs::remove_dir_all(&d).unwrap();
        let (tx, rx) = bounded(1);
        thread::spawn(move || {
            drop(srv);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(20))
            .expect("the server waits for a connection that cannot come");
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
        let mut out = Vec::new();
        let read = (&c).take(RESP_MAX).read_to_end(&mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(read.is_ok(), "{read:?} after {out:?}");
        let ls: Vec<&str> = out.lines().collect();
        assert_eq!(ls.first(), Some(&"{\"t\":\"keepalive\"}"), "{out}");
        assert_eq!(ls.last(), Some(&"{\"t\":\"end\"}"));
        assert!(out.contains("\"late\""));
        drop(srv);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hang_up_ends_a_request_whose_input_has_ended() {
        let d = sock_dir("hang");
        let p = d.join("t.sock");
        let srv = serve(
            &p,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(Echo)),
        )
        .unwrap();
        let mut c = call(&p, &serde_json::json!({"op": "slow", "ms": 6000})).unwrap();
        let to = c.sender();
        c.end_input();
        let began = std::time::Instant::now();
        let reader = thread::spawn(move || c.next_line().is_err());
        thread::sleep(Duration::from_millis(200));
        to.hang_up();
        assert!(reader.join().unwrap(), "an answer came");
        assert!(began.elapsed() < Duration::from_secs(4), "not woken");
        drop(srv);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_answer_is_read_in_full_after_the_server_is_done_with_lines_it_never_read() {
        let d = sock_dir("late");
        let p = d.join("t.sock");
        let srv = serve(
            &p,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(Echo)),
        )
        .unwrap();
        let served = || {
            let end = std::time::Instant::now() + Duration::from_secs(20);
            while crate::sys::lock(&srv.conns)
                .iter()
                .any(|c| !c.thread.is_finished())
            {
                assert!(std::time::Instant::now() < end, "never done");
                thread::sleep(Duration::from_millis(5));
            }
        };
        for typed in [0, 200] {
            let mut c = call(&p, &serde_json::json!({"op": "slow", "ms": 300})).unwrap();
            let to = c.sender();
            for x in 0..typed {
                to.send(&serde_json::json!({"x": x})).unwrap();
            }
            served();
            // the next stream closes the one before
            let mut next = call(&p, &serde_json::json!({"op": "echo"})).unwrap();
            assert_eq!(lines(&mut next).len(), 1);
            c = c.within(Duration::from_secs(5)).unwrap();
            let got = lines(&mut c);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0].value["data"], "late");
        }
        drop(srv);
        // a refusal over lines nobody read is an answer as well
        let srv = serve(&p, Handler::text(|_| "ok\n".into())).unwrap();
        let mut c = call(&p, &serde_json::json!({"op": "slow", "ms": 300})).unwrap();
        let to = c.sender();
        for x in 0..200 {
            if to.send(&serde_json::json!({"x": x})).is_err() {
                break;
            }
        }
        request(&p, &CtlReq::Status).unwrap();
        c = c.within(Duration::from_secs(5)).unwrap();
        let got = lines(&mut c);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].value["code"], "unsupported");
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

    #[cfg(unix)]
    #[test]
    fn a_server_going_away_leaves_its_successor_its_socket() {
        let d = sock_dir("succ");
        let p = d.join("t.sock");
        let old = serve(
            &p,
            Handler::text(|_| "old\n".into()).with_json(Arc::new(Echo)),
        )
        .unwrap();
        // an open stream keeps the old server saying goodbye
        let call_old = call(&p, &serde_json::json!({"op": "slow", "ms": 2_000})).unwrap();
        thread::sleep(Duration::from_millis(100));
        let ending = thread::spawn(move || drop(old));
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while ipc::connect(&p).is_ok() && p.exists() {
            assert!(std::time::Instant::now() < until, "the old server stays");
            thread::sleep(Duration::from_millis(2));
        }
        let new = serve(&p, Handler::text(|_| "new\n".into())).unwrap();
        ending.join().unwrap();
        assert_eq!(request(&p, &CtlReq::Status).unwrap(), "new\n");
        drop((call_old, new));

        // a socket put at the path by someone who takes no claim is left alone
        let held = serve(&p, Handler::text(|_| "ok\n".into())).unwrap();
        fs::remove_file(&p).unwrap();
        let other = std::os::unix::net::UnixListener::bind(&p).unwrap();
        drop(held);
        assert!(p.exists(), "another's socket was removed");
        drop(other);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn two_starting_over_a_stale_socket_leave_one_and_an_older_proj_is_still_seen() {
        let d = sock_dir("race");
        let p = d.join("t.sock");
        for round in 0..10 {
            drop(std::os::unix::net::UnixListener::bind(&p).unwrap());
            // a child another test forks can briefly hold the dropped listener open
            while ipc::connect(&p).is_ok() {
                thread::sleep(Duration::from_millis(5));
            }
            let go = Arc::new(std::sync::Barrier::new(2));
            let started: Vec<_> = (0..2)
                .map(|_| {
                    let (p, go) = (p.clone(), go.clone());
                    thread::spawn(move || {
                        go.wait();
                        serve(&p, Handler::text(|_| "ok\n".into()))
                    })
                })
                .collect();
            let both: Vec<_> = started.into_iter().map(|t| t.join()).collect();
            let won = both.iter().filter(|r| matches!(r, Ok(Ok(_)))).count();
            assert_eq!(won, 1, "round {round}");
            assert_eq!(request(&p, &CtlReq::Status).unwrap(), "ok\n");
            drop(both);
            assert!(!p.exists() && !p.with_extension("lock").exists());
        }
        let older = std::os::unix::net::UnixListener::bind(&p).unwrap();
        assert!(matches!(
            serve(&p, Handler::text(|_| String::new())).map(|_| ()),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse
        ));
        drop(older);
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
