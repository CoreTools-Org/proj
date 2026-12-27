// the terminal that owns a padded base serves the others: each one hands the base a project to attach and then
// shows that project's session, run in the owner, on its own screen
use super::padded;
use crate::{
    cli::Ram,
    config::Dirs,
    ctl::{self, CtlReq, CtlServer, Handler, Io, JsonOps},
    tui::{
        ExecCmd, ExecPrompt, UiBus, UiCmd, UiSnapshot,
        diff::{DiffSource, Side, Sides},
        escape_into,
        feed::{Entry, FEED_MAX, FeedSlot},
        unescape,
        wire::{WireCmd, WireReply},
    },
};
use crossbeam_channel::{Receiver, Sender, bounded, select, tick};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    any::Any,
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::Duration,
};

pub const ROLE: &str = "base";
// how long the owner waits for the projects of its base to unmount when it closes
pub const CLOSE_WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
const QUIT_SEND: Duration = Duration::from_secs(1);
const STOP_WAIT: Duration = Duration::from_secs(30);
// a line the control socket carries stays under its response limit
const SNAP_MAX: usize = 768 << 10;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DIFF_REASON: &str = "open diffs in the terminal that owns this base; this one only shows it";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// the base is still mounting when a terminal attaches, so its session waits this long for the volume
pub const MOUNT_WAIT: Duration = Duration::from_secs(60);

// a value one thread is still making and others wait for, or the reason it will not come
pub struct Ready<T> {
    state: Mutex<Option<Result<T, String>>>,
    made: Condvar,
}

impl<T: Clone> Ready<T> {
    pub fn new() -> Arc<Self> {
        Arc::new(Ready {
            state: Mutex::new(None),
            made: Condvar::new(),
        })
    }

    // the first answer stands
    pub fn set(&self, v: Result<T, String>) {
        let mut st = lock(&self.state);
        if st.is_none() {
            *st = Some(v);
        }
        self.made.notify_all();
    }

    pub fn wait(&self, wait: Duration) -> io::Result<T> {
        let st = lock(&self.state);
        let (st, _) = self
            .made
            .wait_timeout_while(st, wait, |s| s.is_none())
            .unwrap_or_else(|e| e.into_inner());
        match st.as_ref() {
            Some(Ok(v)) => Ok(v.clone()),
            Some(Err(why)) => Err(io::Error::other(format!("the base did not mount: {why}"))),
            None => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the base is still mounting",
            )),
        }
    }
}

// what a terminal asks the owner to join: its own command line, or the host it already picked
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinSpec {
    pub connect: Option<String>,
    pub host: Option<String>,
    // the key and project of a host the attaching terminal found and paired with already
    pub host_key: Option<String>,
    pub project: Option<String>,
    pub repair: bool,
    pub allow_other: bool,
    pub cache_size: Option<u64>,
    pub name: Option<String>,
    pub all_interfaces: bool,
    pub ram: Option<Ram>,
    pub cloud: Option<String>,
}

// one project's session as the owner runs it
pub struct Launched {
    pub bus: Arc<UiBus>,
    pub cmds: Sender<UiCmd>,
    pub done: Receiver<io::Result<()>>,
    pub keep: Box<dyn Any + Send>,
}

// starts the session of a project attached to the owner's base
pub trait Launch: Send + Sync {
    fn launch(&self, spec: JoinSpec) -> io::Result<Launched>;
}

// owner to terminal
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Frame {
    Hello { version: String },
    Snap { snap: Box<UiSnapshot> },
    Feed { entries: Vec<Entry> },
    // the rows after the last one sent, that one again since it may have grown, and the oldest row still held
    Tail { first: u64, entries: Vec<Entry> },
    Closed { why: Why, message: Option<String> },
}

#[derive(Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Out<'a> {
    Snap { snap: &'a UiSnapshot },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    // the project's session ended by itself or because its terminal quit
    Done,
    Failed,
    // the owner is closing the base, so every project in it ends
    Owner,
}

// terminal to owner
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Up {
    Cmd { cmd: WireCmd },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub name: Option<String>,
    pub mount: Option<PathBuf>,
    pub mounted: bool,
    // the project of the owner's own terminal, which ends the base when it ends
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub path: PathBuf,
    pub projects: Vec<Row>,
}

struct Live {
    id: u64,
    bus: Option<Arc<UiBus>>,
}

#[derive(Default)]
struct State {
    next: u64,
    closing: bool,
    primary: Option<Arc<UiBus>>,
    live: Vec<Live>,
}

// the sessions attached to one base, so the owner can end them before the volume goes
pub struct Hub {
    state: Mutex<State>,
    idle: Condvar,
    closing_tx: Mutex<Option<Sender<()>>>,
    closing: Receiver<()>,
}

// holds a place in the hub for as long as a project's session runs
pub struct Slot {
    hub: Arc<Hub>,
    id: u64,
}

impl Hub {
    pub fn new() -> Arc<Hub> {
        let (tx, rx) = bounded(0);
        Arc::new(Hub {
            state: Mutex::default(),
            idle: Condvar::new(),
            closing_tx: Mutex::new(Some(tx)),
            closing: rx,
        })
    }

    // the owner's own project, listed first
    pub fn own(&self, bus: Arc<UiBus>) {
        lock(&self.state).primary = Some(bus);
    }

    // nothing once the base is closing
    pub fn begin(self: &Arc<Self>) -> Option<Slot> {
        let mut st = lock(&self.state);
        if st.closing {
            return None;
        }
        st.next += 1;
        let id = st.next;
        st.live.push(Live { id, bus: None });
        Some(Slot {
            hub: self.clone(),
            id,
        })
    }

    pub fn rows(&self) -> Vec<Row> {
        let st = lock(&self.state);
        let row = |bus: &UiBus, primary: bool| {
            let s = bus.read();
            Row {
                name: s.project.as_ref().map(|p| p.as_str().to_owned()),
                mount: s.mount,
                mounted: s.mounted,
                primary,
            }
        };
        st.primary
            .iter()
            .map(|b| row(b.as_ref(), true))
            .chain(
                st.live
                    .iter()
                    .filter_map(|l| l.bus.as_ref())
                    .map(|b| row(b.as_ref(), false)),
            )
            .collect()
    }

    // tells every attached terminal and session that the base is going, and waits for the sessions to unmount;
    // false when some are still running after `wait`
    pub fn close(&self, wait: Duration) -> bool {
        lock(&self.state).closing = true;
        drop(lock(&self.closing_tx).take());
        let st = lock(&self.state);
        let (st, _) = self
            .idle
            .wait_timeout_while(st, wait, |s| !s.live.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        st.live.is_empty()
    }
}

impl Slot {
    pub fn set(&self, bus: Arc<UiBus>) {
        if let Some(l) = lock(&self.hub.state)
            .live
            .iter_mut()
            .find(|l| l.id == self.id)
        {
            l.bus = Some(bus);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.hub.state).live.retain(|l| l.id != self.id);
        self.hub.idle.notify_all();
    }
}

pub fn report(at: &Path, rows: &[Row]) -> String {
    let mut out = String::from("base path=");
    escape_into(&mut out, &at.to_string_lossy());
    out.push('\n');
    for r in rows {
        out.push_str("project");
        if let Some(n) = &r.name {
            out.push_str(" name=");
            escape_into(&mut out, n);
        }
        if let Some(m) = &r.mount {
            out.push_str(" mount=");
            escape_into(&mut out, &m.to_string_lossy());
        }
        out.push_str(&format!(" mounted={} primary={}\n", r.mounted, r.primary));
    }
    out
}

fn fields(line: &str) -> (&str, HashMap<&str, String>) {
    let mut it = line.split_whitespace();
    let kind = it.next().unwrap_or("");
    (
        kind,
        it.filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k, unescape(v)))
            .collect(),
    )
}

// the inverse of `report`; nothing for any other status reply
pub fn parse_report(text: &str) -> Option<Info> {
    let mut info: Option<Info> = None;
    for line in text.lines() {
        let (kind, m) = fields(line);
        match (kind, info.as_mut()) {
            ("base", None) => {
                info = Some(Info {
                    path: PathBuf::from(m.get("path")?),
                    projects: Vec::new(),
                });
            }
            ("project", Some(i)) => i.projects.push(Row {
                name: m.get("name").cloned(),
                mount: m.get("mount").map(PathBuf::from),
                mounted: m.get("mounted").is_some_and(|v| v == "true"),
                primary: m.get("primary").is_some_and(|v| v == "true"),
            }),
            _ => {}
        }
    }
    info
}

// serves the base's control socket; the first process to bind it is the owner
pub fn serve(
    dirs: &Dirs,
    at: &Path,
    launch: Arc<dyn Launch>,
    hub: Arc<Hub>,
) -> io::Result<CtlServer> {
    let paths = dirs.ctl_socket_candidates(ROLE, &padded::base_id(at))?;
    let (path, h) = (at.to_path_buf(), hub.clone());
    let handler = Handler::text(move |req| match req {
        CtlReq::Status => report(&path, &h.rows()),
        CtlReq::Forget(_) => "forgot 0\n".into(),
        CtlReq::Approve { .. } | CtlReq::GoOnline | CtlReq::GoOffline => {
            "error a base is not a host: its projects are\n".into()
        }
    })
    .with_json(Arc::new(BaseOps { launch, hub }));
    ctl::serve_first(&paths, handler)
}

fn info_at(socket: &Path) -> Option<Info> {
    parse_report(&ctl::request(socket, &CtlReq::Status).ok()?)
}

// the socket of the process that owns the base at `at`, if one answers
pub fn find_owner(dirs: &Dirs, at: &Path) -> Option<PathBuf> {
    let paths = dirs
        .ctl_socket_candidates(ROLE, &padded::base_id(at))
        .ok()?;
    paths
        .into_iter()
        .find(|p| info_at(p).is_some_and(|i| padded::same_base(&i.path, at)))
}

// every base some process of this user owns
pub fn running(dirs: &Dirs) -> Vec<Info> {
    dirs.ctl_sockets()
        .iter()
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("base-"))
        })
        .filter_map(|p| info_at(p))
        .collect()
}

struct BaseOps {
    launch: Arc<dyn Launch>,
    hub: Arc<Hub>,
}

impl JsonOps for BaseOps {
    fn run(&self, req: Value, wire: &Io) {
        match req.get("op").and_then(Value::as_str) {
            Some("attach") => self.attach(&req, wire),
            _ => {
                wire.emit(&json!({"t": "error", "code": "usage", "message": "a base takes the attach op only"}));
            }
        }
    }
}

fn closed(wire: &Io, why: Why, message: Option<String>) {
    let message = message.map(|m| clip(&m, ALERT_CLIP));
    wire.emit(&Frame::Closed { why, message });
}

impl BaseOps {
    fn attach(&self, req: &Value, wire: &Io) {
        let theirs = req.get("version").and_then(Value::as_str).unwrap_or("");
        if theirs != VERSION {
            let why = format!(
                "this base is owned by proj {VERSION} and the terminal runs {theirs:?}: quit the owner or run the same version"
            );
            return closed(wire, Why::Failed, Some(why));
        }
        let spec = match serde_json::from_value::<JoinSpec>(
            req.get("spec").cloned().unwrap_or_default(),
        ) {
            Ok(s) => s,
            Err(e) => {
                return closed(
                    wire,
                    Why::Failed,
                    Some(format!("unreadable join request: {e}")),
                );
            }
        };
        let Some(slot) = self.hub.begin() else {
            return closed(wire, Why::Owner, None);
        };
        let launched = match self.launch.launch(spec) {
            Ok(l) => l,
            Err(e) => return closed(wire, Why::Failed, Some(e.to_string())),
        };
        slot.set(launched.bus.clone());
        // a prompt of this project has someone to answer it for as long as the terminal is attached
        let _front = launched.bus.front();
        launched.bus.feed().enable();
        if wire.emit(&Frame::Hello {
            version: VERSION.into(),
        }) {
            self.stream(&launched, wire);
        } else {
            stop(&launched);
        }
        drop(slot);
    }

    fn stream(&self, l: &Launched, wire: &Io) {
        let beat = tick(POLL);
        let mut sent = Sent::default();
        loop {
            select! {
                recv(l.done) -> r => {
                    push(&l.bus, wire, &mut sent);
                    let r = r.unwrap_or_else(|_| Err(io::Error::other("the session stopped unexpectedly")));
                    return match r {
                        Ok(()) => closed(wire, Why::Done, None),
                        Err(e) => closed(wire, Why::Failed, Some(e.to_string())),
                    };
                }
                recv(wire.input()) -> v => match v {
                    Ok(v) => forward(&l.cmds, &v, &sent),
                    Err(_) => return stop(l),
                },
                recv(wire.gone()) -> _ => return stop(l),
                recv(self.hub.closing) -> _ => {
                    closed(wire, Why::Owner, None);
                    return stop(l);
                }
                recv(beat) -> _ => {
                    if !push(&l.bus, wire, &mut sent) {
                        return stop(l);
                    }
                }
            }
        }
    }
}

// asks the session to quit and waits for it to unmount
fn stop(l: &Launched) {
    let _ = l.cmds.send_timeout(UiCmd::Quit, QUIT_SEND);
    let _ = l.done.recv_timeout(STOP_WAIT);
}

// a command the terminal answered from a cut request is never remembered: what it saw is not what was asked
fn forward(cmds: &Sender<UiCmd>, line: &Value, sent: &Sent) {
    let Ok(Up::Cmd { cmd }) = serde_json::from_value::<Up>(line.clone()) else {
        return;
    };
    if let WireCmd::Exec {
        id,
        reply: WireReply::AllowRemember,
    } = cmd
        && sent.cut.contains(&id)
    {
        return;
    }
    let _ = cmds.send_timeout(cmd.into(), QUIT_SEND);
}

#[derive(Default)]
struct Sent {
    ver: Option<u64>,
    snap: Option<UiSnapshot>,
    // exec requests the terminal was shown cut
    cut: Vec<u64>,
    feed: Option<u64>,
    // the newest feed row the terminal holds
    last: Option<u64>,
}

fn encode(snap: &UiSnapshot) -> String {
    serde_json::to_string(&Out::Snap { snap }).unwrap_or_default()
}

// what a mirror shows of text and lists a peer controls: enough to read, never enough to outgrow a control line
const SHELL_CLIP: usize = 8 << 10;
const ARG_CLIP: usize = 1 << 10;
const ARGS_MAX: usize = 64;
const WORD_CLIP: usize = 256;
const ASKS_MAX: usize = 8;
const LIST_MAX: usize = 256;
const ALERT_CLIP: usize = 4 << 10;

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[+{} bytes]", &s[..end], s.len() - end)
}

fn clip_exec(a: &mut ExecPrompt) {
    let whole = a.clone();
    a.cmd = match &a.cmd {
        ExecCmd::Shell(c) => ExecCmd::Shell(clip(c, SHELL_CLIP)),
        ExecCmd::Argv(v) => {
            let mut out: Vec<String> = v.iter().take(ARGS_MAX).map(|w| clip(w, ARG_CLIP)).collect();
            if v.len() > ARGS_MAX {
                out.push(format!("...[+{} more words]", v.len() - ARGS_MAX));
            }
            ExecCmd::Argv(out)
        }
    };
    a.cwd = clip(&a.cwd, ARG_CLIP);
    a.limits = clip(&a.limits, ARG_CLIP);
    a.env.truncate(ARGS_MAX);
    for e in &mut a.env {
        *e = clip(e, WORD_CLIP);
    }
    a.truncated |= *a != whole;
}

fn bound(snap: &UiSnapshot) -> UiSnapshot {
    let mut cut = snap.clone();
    cut.exec_asks.truncate(ASKS_MAX);
    cut.exec_asks.iter_mut().for_each(clip_exec);
    cut.peer_asks.truncate(ASKS_MAX);
    cut.hosts.truncate(LIST_MAX);
    cut.peers.truncate(LIST_MAX);
    cut.paths.truncate(LIST_MAX);
    cut.io.truncate(LIST_MAX);
    for a in &mut cut.alerts {
        *a = clip(a, ALERT_CLIP);
    }
    cut
}

// the oldest notices go first when a snapshot would outgrow a control line, then alerts, then half of every list;
// a line that cannot be made to fit is replaced by the bare state, because one too long ends the session
fn snap_line(snap: &UiSnapshot) -> String {
    let mut cut = bound(snap);
    loop {
        let line = encode(&cut);
        if line.len() < SNAP_MAX {
            return line;
        }
        if !cut.notices.is_empty() {
            let n = cut.notices.len();
            cut.notices.drain(..n.div_ceil(2));
        } else if !cut.alerts.is_empty() {
            cut.alerts.clear();
        } else if !halve(&mut cut) {
            let mut bare = UiSnapshot::new(snap.role);
            bare.project = snap.project.clone();
            bare.mount = snap.mount.clone();
            bare.mounted = snap.mounted;
            return encode(&bare);
        }
    }
}

// false when every list is already empty
fn halve(s: &mut UiSnapshot) -> bool {
    fn half<T>(v: &mut Vec<T>) -> bool {
        let n = v.len();
        v.truncate(n / 2);
        n > 0
    }
    let mut any = false;
    any |= half(&mut s.exec_asks);
    any |= half(&mut s.peer_asks);
    any |= half(&mut s.hosts);
    any |= half(&mut s.peers);
    any |= half(&mut s.paths);
    any |= half(&mut s.io);
    any
}

fn cut_asks(snap: &UiSnapshot) -> Vec<u64> {
    bound(snap)
        .exec_asks
        .iter()
        .filter(|a| a.truncated)
        .map(|a| a.id)
        .collect()
}

// the rows newer than `last` and that row itself, oldest first, fetched a few at a time from the newest
fn rows_from(feed: &FeedSlot, last: u64) -> Vec<Entry> {
    let mut want = 8;
    let mut rows = loop {
        let rows = feed.window(None, want);
        if rows.len() < want || rows.last().is_none_or(|e| e.id <= last) || want >= FEED_MAX {
            break rows;
        }
        want = (want * 4).min(FEED_MAX);
    };
    rows.retain(|e| e.id >= last);
    rows.reverse();
    rows
}

// the oldest row the feed holds; 0 for an empty one
fn oldest(feed: &FeedSlot) -> u64 {
    feed.window(Some(0), 1).first().map_or(0, |e| e.id)
}

// a terminal that holds rows gets only what changed after them
fn feed_frame(feed: &FeedSlot, last: Option<u64>) -> Frame {
    match last {
        Some(last) => Frame::Tail {
            first: oldest(feed),
            entries: rows_from(feed, last),
        },
        None => {
            let mut entries = feed.window(None, FEED_MAX);
            entries.reverse();
            Frame::Feed { entries }
        }
    }
}

// the mirror's rows after a tail: older rows the owner dropped go, a resent row replaces its copy
fn merge_tail(rows: &mut Vec<Entry>, first: u64, entries: Vec<Entry>) {
    rows.retain(|e| e.id >= first);
    for e in entries {
        match rows.last_mut() {
            Some(l) if l.id == e.id => *l = e,
            Some(l) if l.id > e.id => {}
            _ => rows.push(e),
        }
    }
    if rows.len() > FEED_MAX {
        rows.drain(..rows.len() - FEED_MAX);
    }
}

// false once the terminal is gone
fn push(bus: &UiBus, wire: &Io, sent: &mut Sent) -> bool {
    let ver = bus.version();
    if sent.ver != Some(ver) {
        let snap = bus.read();
        if sent.snap.as_ref() != Some(&snap) {
            let cut = cut_asks(&snap);
            if !wire.line(snap_line(&snap)) {
                return false;
            }
            sent.cut = cut;
            sent.snap = Some(snap);
        }
        sent.ver = Some(ver);
    }
    let feed = bus.feed();
    let version = feed.version();
    if sent.feed != Some(version) {
        let frame = feed_frame(feed, sent.last);
        let newest = match &frame {
            Frame::Feed { entries } | Frame::Tail { entries, .. } => entries.last().map(|e| e.id),
            _ => None,
        };
        if !wire.emit(&frame) {
            return false;
        }
        sent.feed = Some(version);
        sent.last = newest.or(sent.last);
    }
    true
}

// the owner holds the files a diff reads, so a mirror shows why it has none
struct OwnerDiffs;

impl DiffSource for OwnerDiffs {
    fn sides(&self, _: &Entry) -> Sides {
        Sides {
            label: "owner",
            old: Side::Gone(DIFF_REASON),
            new: Side::Gone(DIFF_REASON),
            note: None,
        }
    }
}

fn owner_gone(at: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        format!(
            "the terminal that owns {} exited, so the base was unmounted and every project in it ended",
            at.display()
        ),
    )
}

// shows the project the owner attached for this terminal: its snapshots fill `bus`, and what the user answers
// on `cmds` goes back. ends when the project ends, or with an error when the owner went away first
pub fn attach(
    socket: &Path,
    at: &Path,
    spec: &JoinSpec,
    bus: &Arc<UiBus>,
    cmds: &Receiver<UiCmd>,
) -> io::Result<()> {
    let mut call = ctl::call(
        socket,
        &json!({"op": "attach", "version": VERSION, "spec": spec}),
    )
    .map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot reach the owner of {}: {e}", at.display()),
        )
    })?;
    bus.feed().enable();
    bus.feed().set_source(Arc::new(OwnerDiffs));
    let sender = call.sender();
    let (stop_tx, stop_rx) = bounded::<()>(0);
    let cmds = cmds.clone();
    let tx = sender.clone();
    let forwarder = thread::Builder::new()
        .name("proj-attach-cmds".into())
        .spawn(move || {
            loop {
                select! {
                    recv(cmds) -> c => match c {
                        Ok(c) => {
                            let line = json!(Up::Cmd { cmd: c.into() });
                            if tx.send(&line).is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    },
                    recv(stop_rx) -> _ => return,
                }
            }
        })?;
    let out = mirror(&mut call, at, bus);
    drop(stop_tx);
    sender.hang_up();
    let _ = forwarder.join();
    out
}

fn mirror(call: &mut ctl::JsonCall, at: &Path, bus: &UiBus) -> io::Result<()> {
    loop {
        let line = match call.next_line() {
            Ok(Some(l)) => l,
            Ok(None) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(owner_gone(at)),
            Err(e) => return Err(e),
        };
        if line.kind() == "error" {
            let msg = line
                .value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("");
            return Err(match line.value.get("code").and_then(Value::as_str) {
                Some("offline") => owner_gone(at),
                _ => io::Error::other(msg.to_owned()),
            });
        }
        let frame = serde_json::from_value::<Frame>(line.value).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the owner sent a frame this proj cannot read: {e}"),
            )
        })?;
        match frame {
            Frame::Hello { version } if version != VERSION => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the owner of {} runs proj {version}, this is {VERSION}",
                        at.display()
                    ),
                ));
            }
            Frame::Hello { .. } => {}
            Frame::Snap { snap } => bus.update(|s| *s = *snap),
            Frame::Feed { entries } => bus.feed().replace(entries),
            Frame::Tail { first, entries } => {
                let mut rows = bus.feed().window(None, FEED_MAX);
                rows.reverse();
                merge_tail(&mut rows, first, entries);
                bus.feed().replace(rows);
            }
            Frame::Closed { why, message } => {
                return match why {
                    Why::Done => Ok(()),
                    Why::Owner => Err(owner_gone(at)),
                    Why::Failed => {
                        Err(io::Error::other(message.unwrap_or_else(|| {
                            "the owner could not run the project".into()
                        })))
                    }
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Name, Notice, NoticeKind, RelPath, hs::Role};
    use crate::tui::feed::{By, What};
    use std::{
        sync::atomic::{AtomicU32, Ordering},
        time::Instant,
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("proj-hub-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn dirs(&self) -> Dirs {
            Dirs::under(&self.0)
        }

        fn base(&self) -> PathBuf {
            self.0.join("base")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // a session that runs until it is told to quit, records what it is sent and shows a project
    struct Fake {
        got: Arc<Mutex<Vec<String>>>,
        fail: Option<&'static str>,
        end: Option<Result<(), &'static str>>,
        started: Arc<Mutex<Vec<JoinSpec>>>,
        buses: Arc<Mutex<Vec<Arc<UiBus>>>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                got: Arc::default(),
                fail: None,
                end: None,
                started: Arc::default(),
                buses: Arc::default(),
            }
        }
    }

    impl Launch for Fake {
        fn launch(&self, spec: JoinSpec) -> io::Result<Launched> {
            if let Some(why) = self.fail {
                return Err(io::Error::other(why));
            }
            lock(&self.started).push(spec);
            let (bus, _wake) = UiBus::new(Role::Guest);
            bus.update(|s| {
                s.project = Name::new("site").ok();
                s.mount = Some(PathBuf::from(r"C:\base\site"));
                s.mounted = true;
                s.stats.files = 7;
            });
            lock(&self.buses).push(bus.clone());
            bus.feed().enable();
            bus.feed().push_batch([Entry {
                id: 0,
                ts_ms: 1,
                what: What::Added,
                by: By::Remote,
                path: RelPath::new("src/main.rs").unwrap(),
                from: None,
                size: 3,
                old: None,
                new: None,
                ver: 1,
                merged: false,
            }]);
            let (cmds, rx) = bounded::<UiCmd>(8);
            let (done_tx, done) = bounded(1);
            let (got, end, b) = (self.got.clone(), self.end, bus.clone());
            thread::spawn(move || {
                let r = loop {
                    if let Some(r) = end {
                        break r.map_err(io::Error::other);
                    }
                    match rx.recv() {
                        Ok(UiCmd::Quit) | Err(_) => break Ok(()),
                        Ok(UiCmd::Confirm(yes)) => {
                            lock(&got).push(format!("confirm {yes}"));
                            b.update(|s| s.stats.files += 1);
                        }
                        Ok(other) => lock(&got).push(format!("{other:?}")),
                    }
                };
                let _ = done_tx.send(r);
            });
            Ok(Launched {
                bus,
                cmds,
                done,
                keep: Box::new(()),
            })
        }
    }

    fn owner(s: &Scratch, fake: Fake) -> (CtlServer, Arc<Hub>, Arc<Fake>) {
        let fake = Arc::new(fake);
        let hub = Hub::new();
        let mut srv = None;
        wait_until("the control socket to bind", || {
            srv = serve(&s.dirs(), &s.base(), fake.clone(), hub.clone()).ok();
            srv.is_some()
        });
        let srv = srv.unwrap();
        (srv, hub, fake)
    }

    // the run directory is shared with every other test of this process, so a lookup may need another try
    fn owner_socket(s: &Scratch) -> PathBuf {
        let mut found = None;
        wait_until("the owner's socket", || {
            found = find_owner(&s.dirs(), &s.base());
            found.is_some()
        });
        found.unwrap()
    }

    fn mirror_bus() -> (Arc<UiBus>, Receiver<()>) {
        UiBus::new(Role::Guest)
    }

    fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_report_lists_the_base_and_its_projects_and_reads_back() {
        let rows = vec![
            Row {
                name: Some("site".into()),
                mount: Some(PathBuf::from(r"C:\My Base\site")),
                mounted: true,
                primary: true,
            },
            Row {
                name: None,
                mount: None,
                mounted: false,
                primary: false,
            },
        ];
        let text = report(Path::new(r"C:\My Base"), &rows);
        assert!(text.starts_with("base path="), "{text}");
        let info = parse_report(&text).unwrap();
        assert_eq!(info.path, PathBuf::from(r"C:\My Base"));
        assert_eq!(info.projects, rows);
        assert_eq!(parse_report("session role=guest\n"), None);
        assert_eq!(parse_report("project name=x\n"), None);
    }

    #[test]
    fn a_waiter_gets_the_value_when_it_is_made_or_why_it_never_is() {
        let r = Ready::<u32>::new();
        let e = r.wait(Duration::from_millis(20)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let (r2, t) = (
            r.clone(),
            thread::spawn({
                let r = r.clone();
                move || r.wait(Duration::from_secs(10))
            }),
        );
        thread::sleep(Duration::from_millis(30));
        r2.set(Ok(7));
        assert_eq!(t.join().unwrap().unwrap(), 7);
        r.set(Err("late".into()));
        assert_eq!(
            r.wait(Duration::ZERO).unwrap(),
            7,
            "the first answer stands"
        );
        let failed = Ready::<u32>::new();
        failed.set(Err("not empty".into()));
        let e = failed.wait(Duration::from_secs(1)).unwrap_err();
        assert!(e.to_string().contains("did not mount: not empty"), "{e}");
    }

    #[test]
    fn a_hub_lists_its_projects_and_refuses_new_ones_once_closing() {
        let hub = Hub::new();
        let (own, _w) = UiBus::new(Role::Guest);
        own.update(|s| s.project = Name::new("first").ok());
        hub.own(own);
        let (other, _w2) = UiBus::new(Role::Guest);
        other.update(|s| {
            s.project = Name::new("second").ok();
            s.mounted = true;
        });
        let slot = hub.begin().unwrap();
        assert_eq!(hub.rows().len(), 1, "a slot with no session is not listed");
        slot.set(other);
        let rows = hub.rows();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].primary && rows[0].name.as_deref() == Some("first"));
        assert!(!rows[1].primary && rows[1].mounted);
        assert!(
            !hub.close(Duration::from_millis(50)),
            "a live session keeps it open"
        );
        assert!(hub.begin().is_none());
        drop(slot);
        assert!(hub.close(Duration::from_secs(5)));
        assert_eq!(hub.rows().len(), 1);
    }

    #[test]
    fn closing_waits_for_the_sessions_that_are_running() {
        let hub = Hub::new();
        let slot = hub.begin().unwrap();
        let h = hub.clone();
        let waiter = thread::spawn(move || h.close(Duration::from_secs(10)));
        thread::sleep(Duration::from_millis(50));
        drop(slot);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn a_terminal_attaches_mirrors_the_project_answers_it_and_quits_it() {
        let s = Scratch::new();
        let (_srv, hub, fake) = owner(&s, Fake::new());
        let sock = owner_socket(&s);
        let (bus, _wake) = mirror_bus();
        let (cmd_tx, cmd_rx) = bounded(8);
        let spec = JoinSpec {
            connect: Some("10.0.0.2:7777".into()),
            allow_other: true,
            ram: Some(Ram::Size(1 << 30)),
            ..JoinSpec::default()
        };
        let (b, at) = (bus.clone(), s.base());
        let t = thread::spawn(move || attach(&sock, &at, &spec, &b, &cmd_rx));
        wait_until("the mirrored project", || bus.read().stats.files == 7);
        let snap = bus.read();
        assert_eq!(snap.project.as_ref().map(|p| p.as_str()), Some("site"));
        assert!(snap.mounted);
        assert_eq!(
            lock(&fake.started).as_slice(),
            &[JoinSpec {
                connect: Some("10.0.0.2:7777".into()),
                allow_other: true,
                ram: Some(Ram::Size(1 << 30)),
                ..JoinSpec::default()
            }]
        );
        wait_until("the mirrored feed", || bus.feed().len() == 1);
        assert_eq!(bus.feed().window(None, 5)[0].path.as_str(), "src/main.rs");
        assert_eq!(hub.rows().len(), 1);
        assert!(hub.rows()[0].mounted);
        cmd_tx.send(UiCmd::Confirm(true)).unwrap();
        wait_until("the answer to reach the session", || {
            lock(&fake.got).as_slice() == ["confirm true"]
        });
        wait_until("the session's reply to be mirrored", || {
            bus.read().stats.files == 8
        });
        cmd_tx.send(UiCmd::Quit).unwrap();
        t.join().unwrap().unwrap();
        wait_until("the slot to be released", || hub.rows().is_empty());
    }

    #[test]
    fn a_session_that_ends_by_itself_ends_the_terminal_with_its_result() {
        let s = Scratch::new();
        let mut f = Fake::new();
        f.end = Some(Ok(()));
        let (_srv, _hub, _fake) = owner(&s, f);
        let sock = owner_socket(&s);
        let (bus, _wake) = mirror_bus();
        let (_tx, rx) = bounded(1);
        attach(&sock, &s.base(), &JoinSpec::default(), &bus, &rx).unwrap();
        assert_eq!(
            bus.read().stats.files,
            7,
            "the last state is delivered before the end"
        );

        let s = Scratch::new();
        let mut f = Fake::new();
        f.end = Some(Err("the host went away"));
        let (_srv, _hub, _fake) = owner(&s, f);
        let sock = owner_socket(&s);
        let e = attach(&sock, &s.base(), &JoinSpec::default(), &bus, &rx).unwrap_err();
        assert!(e.to_string().contains("the host went away"), "{e}");
    }

    struct After {
        ready: Arc<Ready<()>>,
        inner: Fake,
    }

    impl Launch for After {
        fn launch(&self, spec: JoinSpec) -> io::Result<Launched> {
            self.ready.wait(Duration::from_secs(10))?;
            self.inner.launch(spec)
        }
    }

    fn mounting_owner(s: &Scratch) -> (CtlServer, Arc<Ready<()>>) {
        let ready = Ready::new();
        let launch = Arc::new(After {
            ready: ready.clone(),
            inner: Fake::new(),
        });
        let mut srv = None;
        wait_until("the control socket to bind", || {
            srv = serve(&s.dirs(), &s.base(), launch.clone(), Hub::new()).ok();
            srv.is_some()
        });
        (srv.unwrap(), ready)
    }

    #[test]
    fn a_terminal_that_attaches_while_the_base_mounts_waits_for_it() {
        let s = Scratch::new();
        let (_srv, ready) = mounting_owner(&s);
        let sock = owner_socket(&s);
        let (bus, _wake) = mirror_bus();
        let (cmd_tx, cmd_rx) = bounded(2);
        let (b, at) = (bus.clone(), s.base());
        let t = thread::spawn(move || attach(&sock, &at, &JoinSpec::default(), &b, &cmd_rx));
        thread::sleep(Duration::from_millis(150));
        assert!(
            bus.read().project.is_none(),
            "nothing runs before the volume is there"
        );
        ready.set(Ok(()));
        wait_until("the project after the mount", || {
            bus.read().stats.files == 7
        });
        cmd_tx.send(UiCmd::Quit).unwrap();
        t.join().unwrap().unwrap();
    }

    #[test]
    fn a_terminal_that_attaches_to_a_base_that_failed_to_mount_hears_why() {
        let s = Scratch::new();
        let (_srv, ready) = mounting_owner(&s);
        let sock = owner_socket(&s);
        ready.set(Err("base is not empty".into()));
        let (bus, _wake) = mirror_bus();
        let (_tx, rx) = bounded(1);
        let e = attach(&sock, &s.base(), &JoinSpec::default(), &bus, &rx).unwrap_err();
        assert!(
            e.to_string().contains("did not mount: base is not empty"),
            "{e}"
        );
    }

    #[test]
    fn a_session_the_owner_cannot_start_is_an_error_naming_why() {
        let s = Scratch::new();
        let mut f = Fake::new();
        f.fail = Some("no host answers");
        let (_srv, hub, _fake) = owner(&s, f);
        let sock = owner_socket(&s);
        let (bus, _wake) = mirror_bus();
        let (_tx, rx) = bounded(1);
        let e = attach(&sock, &s.base(), &JoinSpec::default(), &bus, &rx).unwrap_err();
        assert!(e.to_string().contains("no host answers"), "{e}");
        assert!(hub.rows().is_empty());
    }

    #[test]
    fn the_owner_closing_ends_every_attached_terminal_with_a_clear_message() {
        let s = Scratch::new();
        let (_srv, hub, fake) = owner(&s, Fake::new());
        let sock = owner_socket(&s);
        let mut attached = Vec::new();
        for _ in 0..2 {
            let (bus, _wake) = mirror_bus();
            let (tx, rx) = bounded(1);
            let (sock, at, b) = (sock.clone(), s.base(), bus.clone());
            let t = thread::spawn(move || attach(&sock, &at, &JoinSpec::default(), &b, &rx));
            attached.push((bus, tx, t));
        }
        for (bus, _, _) in &attached {
            wait_until("both projects", || bus.read().stats.files == 7);
        }
        assert_eq!(hub.rows().len(), 2);
        assert!(hub.close(CLOSE_WAIT), "both sessions unmount");
        for (_, _tx, t) in attached {
            let e = t.join().unwrap().unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
            assert!(e.to_string().contains("exited"), "{e}");
        }
        assert!(lock(&fake.got).is_empty());
        let (bus, _wake) = mirror_bus();
        let (_tx, rx) = bounded(1);
        let e = attach(&sock, &s.base(), &JoinSpec::default(), &bus, &rx).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted, "{e}");
    }

    #[test]
    fn an_owner_that_vanishes_without_closing_does_not_hang_the_terminal() {
        let s = Scratch::new();
        let (srv, _hub, _fake) = owner(&s, Fake::new());
        let sock = owner_socket(&s);
        let (bus, _wake) = mirror_bus();
        let (_tx, rx) = bounded(1);
        let (b, at) = (bus.clone(), s.base());
        let t = thread::spawn(move || attach(&sock, &at, &JoinSpec::default(), &b, &rx));
        wait_until("the mirrored project", || bus.read().stats.files == 7);
        drop(srv);
        let e = t.join().unwrap().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted, "{e}");
        assert!(e.to_string().contains("unmounted"), "{e}");
        assert!(find_owner(&s.dirs(), &s.base()).is_none());
    }

    #[test]
    fn a_terminal_of_another_version_is_refused() {
        let s = Scratch::new();
        let (_srv, hub, _fake) = owner(&s, Fake::new());
        let sock = owner_socket(&s);
        let mut call = ctl::call(
            &sock,
            &json!({"op": "attach", "version": "0.0.0-other", "spec": JoinSpec::default()}),
        )
        .unwrap();
        let line = call.next_line().unwrap().unwrap();
        match serde_json::from_value::<Frame>(line.value).unwrap() {
            Frame::Closed { why, message } => {
                assert_eq!(why, Why::Failed);
                assert!(message.unwrap().contains("0.0.0-other"));
            }
            other => panic!("{other:?}"),
        }
        assert!(hub.rows().is_empty());
    }

    #[test]
    fn a_base_answers_one_owner_and_other_paths_find_none() {
        let s = Scratch::new();
        let (srv, _hub, _fake) = owner(&s, Fake::new());
        let dirs = s.dirs();
        owner_socket(&s);
        assert!(find_owner(&dirs, &s.0.join("elsewhere")).is_none());
        wait_until("a second owner to be refused", || {
            matches!(
                serve(&dirs, &s.base(), Arc::new(Fake::new()), Hub::new()),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse
            )
        });
        let mine = |dirs: &Dirs| {
            running(dirs)
                .into_iter()
                .filter(|i| padded::same_base(&i.path, &s.base()))
                .count()
        };
        assert_eq!(mine(&dirs), 1);
        drop(srv);
        assert!(find_owner(&dirs, &s.base()).is_none());
        assert_eq!(mine(&dirs), 0);
    }

    #[test]
    fn a_base_socket_does_not_pass_for_a_session() {
        let s = Scratch::new();
        let (_srv, _hub, _fake) = owner(&s, Fake::new());
        let sock = owner_socket(&s);
        let text = ctl::request(&sock, &CtlReq::Status).unwrap();
        assert!(!text.starts_with("session "), "{text}");
        assert_eq!(
            ctl::request(&sock, &CtlReq::Forget("anyone".into())).unwrap(),
            "forgot 0\n"
        );
    }

    #[test]
    fn a_snapshot_that_would_outgrow_a_control_line_drops_its_oldest_notices() {
        let (bus, _w) = UiBus::new(Role::Guest);
        let long = vec!["a".repeat(255); 16].join("/");
        for i in 0..200 {
            bus.update(|s| {
                s.push_notice(
                    i,
                    Notice {
                        kind: NoticeKind::Merged,
                        path: RelPath::new(&long).unwrap(),
                    },
                )
            });
        }
        bus.update(|s| s.project = Name::new("site").ok());
        let snap = bus.read();
        assert!(
            encode(&snap).len() >= SNAP_MAX,
            "the fixture must be too big"
        );
        let line = snap_line(&snap);
        assert!(line.len() < SNAP_MAX);
        let Frame::Snap { snap: cut } = serde_json::from_str::<Frame>(&line).unwrap() else {
            panic!("a snap frame");
        };
        assert!(!cut.notices.is_empty() && cut.notices.len() < snap.notices.len());
        assert_eq!(cut.notices.back(), snap.notices.back());
        assert_eq!(cut.project, snap.project);
    }

    fn ask(id: u64, cmd: ExecCmd) -> ExecPrompt {
        ExecPrompt {
            id,
            caller: Name::new("laptop").unwrap(),
            fpr: [1; 8],
            role: crate::proto::hs::Ceiling::Editor,
            cmd,
            cwd: "w".repeat(64 << 10),
            env: vec!["E".repeat(2 << 10); 500],
            pty: false,
            stdin: false,
            limits: "l".repeat(64 << 10),
            expires_ms: 9,
            truncated: false,
        }
    }

    fn huge_asks(bus: &UiBus) {
        bus.update(|s| {
            s.exec_asks
                .push(ask(1, ExecCmd::Shell("x".repeat(3 << 20))));
            s.exec_asks
                .push(ask(2, ExecCmd::Argv(vec!["a".repeat(8 << 10); 400])));
            for i in 3..30 {
                s.exec_asks
                    .push(ask(i, ExecCmd::Shell("y".repeat(100 << 10))));
            }
            s.alerts.push("z".repeat(4 << 20));
        });
    }

    #[test]
    fn a_huge_exec_ask_is_clipped_and_every_list_capped_so_the_line_fits() {
        let (bus, _w) = UiBus::new(Role::Guest);
        bus.update(|s| s.project = Name::new("site").ok());
        huge_asks(&bus);
        let snap = bus.read();
        assert!(
            encode(&snap).len() > crate::ctl::RESP_MAX as usize,
            "the fixture must be too big"
        );
        let line = snap_line(&snap);
        assert!(line.len() < SNAP_MAX && (line.len() as u64) < crate::ctl::RESP_MAX);
        let Frame::Snap { snap: cut } = serde_json::from_str::<Frame>(&line).unwrap() else {
            panic!("a snap frame");
        };
        assert_eq!(cut.project, snap.project);
        assert!(!cut.exec_asks.is_empty() && cut.exec_asks.len() <= ASKS_MAX);
        match &cut.exec_asks[0].cmd {
            ExecCmd::Shell(c) => {
                assert!(
                    c.len() < SHELL_CLIP + 64 && c.contains("...[+"),
                    "{}",
                    &c[c.len() - 40..]
                );
                assert!(c.starts_with("xxxx"));
            }
            other => panic!("{other:?}"),
        }
        match &cut.exec_asks[1].cmd {
            ExecCmd::Argv(v) => {
                assert_eq!(v.len(), ARGS_MAX + 1);
                assert!(v[0].len() < ARG_CLIP + 64);
                assert!(v[ARGS_MAX].contains("more words"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            cut.exec_asks[0].id, 1,
            "what is kept keeps its id, so an answer still names it"
        );
        assert!(
            cut.exec_asks.iter().all(|a| a.truncated),
            "a clipped ask says so, so it is never remembered"
        );
    }

    #[test]
    fn a_snapshot_nothing_can_shrink_falls_back_to_the_bare_state() {
        let (bus, _w) = UiBus::new(Role::Guest);
        bus.update(|s| {
            s.project = Name::new("site").ok();
            s.mounted = true;
            s.host_addr = Some("h".repeat(SNAP_MAX));
        });
        let line = snap_line(&bus.read());
        assert!(line.len() < SNAP_MAX);
        let Frame::Snap { snap: cut } = serde_json::from_str::<Frame>(&line).unwrap() else {
            panic!("a snap frame");
        };
        assert!(cut.mounted && cut.host_addr.is_none());
    }

    #[test]
    fn clipping_keeps_whole_characters_and_marks_the_cut() {
        assert_eq!(clip("short", 10), "short");
        let s = "é".repeat(10);
        let c = clip(&s, 5);
        assert!(c.starts_with("éé") && c.ends_with("...[+16 bytes]"), "{c}");
    }

    #[test]
    fn an_oversized_ask_does_not_end_the_session_or_the_mirror() {
        let s = Scratch::new();
        let (_srv, hub, fake) = owner(&s, Fake::new());
        let sock = owner_socket(&s);
        let (bus, _wake) = mirror_bus();
        let (cmd_tx, cmd_rx) = bounded(8);
        let (b, at) = (bus.clone(), s.base());
        let t = thread::spawn(move || attach(&sock, &at, &JoinSpec::default(), &b, &cmd_rx));
        wait_until("the mirrored project", || bus.read().stats.files == 7);
        let session = lock(&fake.buses)[0].clone();
        huge_asks(&session);
        wait_until("the clipped ask", || !bus.read().exec_asks.is_empty());
        session.update(|s| s.stats.files = 99);
        wait_until("a later change after the ask", || {
            bus.read().stats.files == 99
        });
        assert_eq!(hub.rows().len(), 1, "the session is still attached");
        cmd_tx.send(UiCmd::Quit).unwrap();
        t.join().unwrap().unwrap();
    }

    #[test]
    fn a_full_snapshot_round_trips_through_the_frame() {
        use crate::tui::{ConnState, GitUi, LoadProgress, PeerView, Via};
        let (bus, _w) = UiBus::new(Role::Guest);
        bus.update(|s| {
            s.project = Name::new("site").ok();
            s.mounted = true;
            s.hints.push("viewer access: this mount is read-only");
            s.load = Some(LoadProgress {
                step: "reading the index",
                done: 3,
                total: 9,
                bytes: 12,
            });
            s.git = GitUi::Busy("pat".into());
            s.guest.backend = "native";
            s.peers.push(PeerView {
                id: 2,
                name: Name::new("laptop").unwrap(),
                fpr: [1, 2, 3, 4, 5, 6, 7, 8],
                state: ConnState::Disconnected {
                    since_ms: 5,
                    reason: Some("gone".into()),
                },
                rtt_us: 40,
            });
            s.paths.push(crate::tui::PeerPath {
                id: 1,
                peer: None,
                via: Some(Via::Direct),
                rtt_us: 9,
                relay_up: true,
                direct_up: true,
                upgradable: true,
                since_ms: 4,
            });
            s.push_notice(
                3,
                Notice {
                    kind: NoticeKind::Refused,
                    path: RelPath::new("a/b").unwrap(),
                },
            );
            s.alert("trust changed".into());
        });
        let snap = bus.read();
        let line = snap_line(&snap);
        let Frame::Snap { snap: back } = serde_json::from_str::<Frame>(&line).unwrap() else {
            panic!("a snap frame");
        };
        assert_eq!(*back, snap);
    }

    #[test]
    fn a_mirror_explains_why_it_has_no_diff() {
        let e = Entry {
            id: 1,
            ts_ms: 0,
            what: What::Modified,
            by: By::Local,
            path: RelPath::new("x").unwrap(),
            from: None,
            size: 1,
            old: None,
            new: None,
            ver: 0,
            merged: false,
        };
        let sides = OwnerDiffs.sides(&e);
        assert!(matches!(sides.old, Side::Gone(w) if w.contains("owns this base")));
    }

    fn row(path: &str, ts_ms: u64, what: What) -> Entry {
        Entry {
            id: 0,
            ts_ms,
            what,
            by: By::Local,
            path: RelPath::new(path).unwrap(),
            from: None,
            size: ts_ms,
            old: None,
            new: None,
            ver: 0,
            merged: false,
        }
    }

    fn rows_of(f: &FeedSlot) -> Vec<Entry> {
        let mut r = f.window(None, FEED_MAX);
        r.reverse();
        r
    }

    // the owner's side of push and the mirror's side of a frame, without the socket between them
    fn step(owner: &FeedSlot, mirror: &mut Vec<Entry>, last: &mut Option<u64>) -> usize {
        let frame = feed_frame(owner, *last);
        let line = serde_json::to_string(&frame).unwrap();
        let sent = match serde_json::from_str::<Frame>(&line).unwrap() {
            Frame::Feed { entries } => {
                *mirror = entries;
                mirror.len()
            }
            Frame::Tail { first, entries } => {
                let n = entries.len();
                merge_tail(mirror, first, entries);
                n
            }
            _ => panic!("a feed frame"),
        };
        *last = mirror.last().map(|e| e.id).or(*last);
        sent
    }

    #[test]
    fn a_feed_change_sends_only_the_rows_after_the_last_one_and_the_mirror_stays_in_step() {
        let owner = FeedSlot::default();
        owner.enable();
        owner.push_batch((0..200).map(|i| row(&format!("f{i}"), i * 10_000, What::Added)));
        let mut mirror = Vec::new();
        let mut last = None;
        assert_eq!(
            step(&owner, &mut mirror, &mut last),
            200,
            "the first frame is whole"
        );
        assert_eq!(mirror, rows_of(&owner));

        owner.push_batch([row("new", 3_000_000, What::Added)]);
        assert_eq!(
            step(&owner, &mut mirror, &mut last),
            2,
            "one new row and the last one sent"
        );
        assert_eq!(mirror, rows_of(&owner));

        // a modification within the coalescing window grows the newest row without a new id
        owner.push_batch([row("grow", 4_000_000, What::Modified)]);
        step(&owner, &mut mirror, &mut last);
        owner.push_batch([row("grow", 4_000_001, What::Modified)]);
        assert_eq!(
            step(&owner, &mut mirror, &mut last),
            1,
            "the grown row alone"
        );
        assert_eq!(mirror, rows_of(&owner));
        assert_eq!(mirror.last().unwrap().size, 4_000_001);

        // the owner drops its oldest rows past FEED_MAX and the mirror drops the same ones
        owner.push_batch(
            (0..100).map(|i| row(&format!("g{i}"), 5_000_000 + i * 10_000, What::Added)),
        );
        assert_eq!(step(&owner, &mut mirror, &mut last), 101);
        assert_eq!(mirror.len(), FEED_MAX);
        assert_eq!(mirror, rows_of(&owner));
    }

    #[test]
    fn rows_after_an_evicted_last_row_are_every_row_held() {
        let owner = FeedSlot::default();
        owner.enable();
        owner.push_batch((0..10).map(|i| row(&format!("f{i}"), i * 10_000, What::Added)));
        let mut mirror = Vec::new();
        let mut last = None;
        step(&owner, &mut mirror, &mut last);
        owner.push_batch(
            (0..FEED_MAX as u64)
                .map(|i| row(&format!("h{i}"), 1_000_000 + i * 10_000, What::Added)),
        );
        assert_eq!(step(&owner, &mut mirror, &mut last), FEED_MAX);
        assert_eq!(mirror, rows_of(&owner));
    }

    #[test]
    fn a_cut_exec_request_is_allowed_from_a_mirror_but_never_remembered() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let sent = Sent {
            cut: vec![7],
            ..Sent::default()
        };
        let up = |id, reply| {
            json!(Up::Cmd {
                cmd: WireCmd::Exec { id, reply }
            })
        };
        forward(&tx, &up(7, WireReply::AllowRemember), &sent);
        assert!(
            rx.try_recv().is_err(),
            "remember on a cut request is dropped"
        );
        forward(&tx, &up(7, WireReply::Allow), &sent);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCmd::Exec(7, crate::exec::policy::Reply::Allow))
        ));
        forward(&tx, &up(8, WireReply::AllowRemember), &sent);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCmd::Exec(8, crate::exec::policy::Reply::AllowRemember))
        ));
    }

    #[test]
    fn the_asks_a_mirror_is_shown_cut_are_known_to_the_owner() {
        let (bus, _wake) = UiBus::new(Role::Host);
        huge_asks(&bus);
        let snap = bus.read();
        let cut = cut_asks(&snap);
        assert!(!cut.is_empty());
        assert!(
            cut.iter()
                .all(|id| snap.exec_asks.iter().any(|a| a.id == *id))
        );
    }
}
