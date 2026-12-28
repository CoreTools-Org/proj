// one peer node for each project on a device: the server and a lan host know a machine once per project, so its
// sessions would push each other out. a host session of the project always runs the node; without one the first mount
// does and serves it on a control socket of its own, the others send their ops there, and one of them takes over

use super::{
    Node, SignalCfg, Signaller, Transport,
    live::{NodeHandle, NodeRun, NodeSpec},
    offers,
};
use crate::cloud::session::project_ref;
use crate::config::Dirs;
use crate::crypto::trust::hex;
use crate::ctl::{self, CtlServer, Handler, Io, JsonOps, JsonSender};
use crate::links;
use crate::output::remote::Event;
use crate::proto::hs::Role;
use crate::remote::{fleet::Fleet, ops::SessionOps};
use crate::sys::{ipc, lock};
use crate::tui::{UiBus, UiCmd, unescape};
use crossbeam_channel::{
    Receiver, RecvTimeoutError, Sender, TryRecvError, after, bounded, never, select, unbounded,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

const SOCKET_ROLE: &str = "node";
const TAKE_EVERY: Duration = Duration::from_secs(1);
// asking every session for its status costs more than looking at one socket
const OLDER_EVERY: Duration = Duration::from_secs(5);
const FLEET_WAIT: Duration = Duration::from_secs(2);
// how long a mount may take to end its jobs and its node before a host starts its own anyway
const YIELD_WAIT: Duration = Duration::from_secs(20);
const YIELD_LOOK: Duration = Duration::from_millis(50);
// what a job's caller on another machine gets to hear of its end before the connection goes
const LAST_WORDS: Duration = Duration::from_millis(300);
const PLACE_EVERY: Duration = Duration::from_secs(30);
const REGAIN_MIN: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};
const REGAIN_MAX: Duration = Duration::from_secs(600);
const ID_BYTES: usize = 6;
const NAMED_JOBS: usize = 3;
// marks an op another session passed on, which is never passed on again
const PASSED: &str = "passed";

const HOST_CAME: &str =
    "this project's host runs on this device again and has taken its peer node back";
const OLDER_CAME: &str = "a session of an older proj took this project's peer node over";
const REJOINED: &str = "an older host listens to one session of a machine only, so this one joined it again to keep its peer node reachable; update proj on the host";

static SEATS: Mutex<Vec<Arc<Seat>>> = Mutex::new(Vec::new());

// a session's place at its project's one node: it runs the node, or knows where it runs
pub struct Seat {
    root: PathBuf,
    hosts: bool,
    // served by a host session of the project for as long as it lives
    host: Vec<PathBuf>,
    // served by the mount that runs the node
    sockets: Vec<PathBuf>,
    run: Mutex<Option<NodeRun>>,
    served: Mutex<Option<CtlServer>>,
    // the control socket of a session of an older proj, which always runs a node itself
    older: Mutex<Option<PathBuf>>,
}

// the same for every session of a project on this device; one temp folder serves the sockets of every home whose own
// path is too long, so the home is part of it
fn room_id(state: &Path, room: &str) -> String {
    let name = format!("{}\0{room}", state.display());
    hex(&blake3::hash(name.as_bytes()).as_bytes()[..ID_BYTES])
}

fn host_sockets(dirs: &Dirs, id: &str) -> io::Result<Vec<PathBuf>> {
    dirs.ctl_socket_candidates(SOCKET_ROLE, &format!("{id}-host"))
}

// when the host session of the relay project `project_ref` names started on this device, if one runs; a host that
// replaced another at once is told from it by this
pub fn host_since(dirs: &Dirs, project: &str) -> Option<SystemTime> {
    let sockets = host_sockets(dirs, &room_id(&dirs.state, project)).ok()?;
    let at = sockets.iter().find(|p| ipc::is_held(p))?;
    let made = std::fs::symlink_metadata(at).and_then(|m| m.modified());
    Some(made.unwrap_or(SystemTime::UNIX_EPOCH))
}

#[cfg(all(test, unix))]
pub(crate) fn host_socket(dirs: &Dirs, project: &str) -> PathBuf {
    host_sockets(dirs, &room_id(&dirs.state, project))
        .unwrap()
        .remove(0)
}

fn any_held(sockets: &[PathBuf]) -> bool {
    sockets.iter().any(|p| ipc::is_held(p))
}

impl Seat {
    pub fn node(&self) -> Option<Arc<Node>> {
        self.handle().map(|h| h.node().clone())
    }

    fn handle(&self) -> Option<Arc<NodeHandle>> {
        lock(&self.run).as_ref().map(|n| n.handle().clone())
    }

    fn runs(&self) -> bool {
        lock(&self.run).is_some()
    }

    fn runner(&self) -> Option<PathBuf> {
        if self.hosts {
            return None;
        }
        let older = lock(&self.older).clone();
        older.or_else(|| {
            let all = self.host.iter().chain(&self.sockets);
            all.into_iter().find(|p| ipc::is_held(p)).cloned()
        })
    }

    // the node stops before its socket is let go of
    fn stop(&self) {
        let run = lock(&self.run).take();
        if let Some(n) = run {
            n.stop();
        }
        let served = lock(&self.served).take();
        drop(served);
    }
}

pub struct NodeSeat {
    seat: Arc<Seat>,
    bus: Arc<UiBus>,
    stop: Option<Sender<()>>,
    waiter: Option<JoinHandle<()>>,
}

// what names a project for every session of this device: its server and id, or its lan host's key and port
fn room_of(spec: &NodeSpec) -> String {
    match (spec.transport, spec.host_addr, &spec.account) {
        (Transport::Lan, Some(at), _) => format!("{}:{}", lan_host(&spec.project_id), at.port()),
        (Transport::Relay | Transport::Cloud, _, Some(a)) => project_ref(&a.url, &spec.project_id),
        _ => spec.project_id.clone(),
    }
}

// a lan project id is its host's and a tail for the folder it has here
fn lan_host(project_id: &str) -> &str {
    project_id
        .rsplit_once('-')
        .map_or(project_id, |(host, _)| host)
}

fn dirs_of(spec: &NodeSpec) -> Dirs {
    Dirs {
        config: spec.config.clone(),
        state: spec.state.clone(),
        cache: spec.state.clone(),
    }
}

// a lan host's own node lives in the host, so a mount of the project beside it only ever uses that one
fn hosted_here(spec: &NodeSpec) -> bool {
    spec.transport == Transport::Lan
        && spec.bus.read().role == Role::Guest
        && lan_host(&spec.project_id) == format!("lan-{}", spec.identity.id().fpr_hex())
}

// whether a status report is of a session of this project from before sessions shared a node; those say no version
fn is_older(report: &str, spec: &NodeSpec, linked: &[links::LinkInfo]) -> bool {
    let mut lines = report.lines();
    let Some(session) = lines.next().filter(|l| l.starts_with("session ")) else {
        return false;
    };
    let field = |line: &str, key: &str| {
        line.split(' ')
            .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
            .map(unescape)
    };
    if field(session, "version").is_some() {
        return false;
    }
    let port = |v: Option<String>| {
        v.and_then(|a| a.parse::<SocketAddr>().ok())
            .map(|a| a.port())
    };
    match (spec.transport, field(session, "role").as_deref()) {
        (Transport::Lan, Some("host")) => {
            hosted_here(spec) && port(field(session, "listen")) == port_of(spec)
        }
        (Transport::Lan, _) => {
            port(field(session, "host")) == port_of(spec)
                && lines.any(|l| {
                    l.starts_with("peer ")
                        && field(l, "fpr").is_some_and(|f| {
                            lan_host(&spec.project_id) == format!("lan-{}", f.replace(' ', ""))
                        })
                })
        }
        _ => {
            // a link says what a folder belongs to in the cloud, not that the session in it goes there: a lan host
            // listens, and a lan mount's host is an address
            let through_server = field(session, "listen").is_none()
                && field(session, "host").is_some_and(|h| h.parse::<SocketAddr>().is_err());
            let at = field(session, "root").or_else(|| field(session, "mount"));
            through_server
                && at
                    .and_then(|p| links::normalize(Path::new(&p)).ok())
                    .is_some_and(|p| {
                        linked
                            .iter()
                            .any(|l| l.path == p && l.project_id == spec.project_id)
                    })
        }
    }
}

fn port_of(spec: &NodeSpec) -> Option<u16> {
    spec.host_addr.map(|a| a.port())
}

fn older_session(dirs: &Dirs, spec: &NodeSpec, stop: &Receiver<()>) -> Option<PathBuf> {
    let linked = links::list(dirs).unwrap_or_default();
    let mut sessions = dirs.ctl_sockets();
    sessions.retain(|p| {
        p.file_name()
            .is_some_and(|n| !n.to_string_lossy().starts_with(SOCKET_ROLE))
    });
    ctl::reports(&sessions, stop)
        .into_iter()
        .find(|(_, report)| is_older(report, spec, &linked))
        .map(|(p, _)| p)
}

fn handler(ops: Arc<dyn JsonOps>) -> Handler {
    Handler::text(|_| "error this socket serves a project's peer node, not a session\n".into())
        .with_json(ops)
}

// what other sessions tell the mount that runs the node
enum Told {
    // a host of the project is here and waits for the node
    Yield,
    // a session by its root, and how often it joined the lan host so far
    Joined(String, u64),
}

struct NodeOps {
    ops: SessionOps,
    tell: Sender<Told>,
}

impl JsonOps for NodeOps {
    fn run(&self, req: Value, io: &Io) {
        match req["op"].as_str() {
            Some("node.yield") => {
                let _ = self.tell.send(Told::Yield);
                io.emit(&json!({"t": "result", "data": null}));
                return;
            }
            Some("fleet") => {
                if let (Some(who), Some(n)) = (req["who"].as_str(), req["joins"].as_u64()) {
                    let _ = self.tell.send(Told::Joined(who.into(), n));
                }
            }
            _ => {}
        }
        self.ops.run(req, io);
    }
}

// runs `f` aside, so that a session told to stop does not wait for it; None once it is
fn unless_stopped<T: Send + 'static>(
    stop: &Receiver<()>,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = bounded(1);
    thread::Builder::new()
        .name("proj-node-ask".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .ok()?;
    select! {
        recv(rx) -> v => v.ok(),
        recv(stop) -> _ => None,
    }
}

fn jobs_text(jobs: &[String]) -> String {
    if jobs.is_empty() {
        return String::new();
    }
    let named: Vec<String> = jobs
        .iter()
        .take(NAMED_JOBS)
        .map(|c| format!("`{c}`"))
        .collect();
    let more = match jobs.len().saturating_sub(NAMED_JOBS) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!(
        "; what ran in this mount was ended (node-quit) and is to be started again: {}{more}",
        named.join(", ")
    )
}

// looks after a mount's place at the node until the session stops
struct Tender {
    seat: Arc<Seat>,
    dirs: Dirs,
    spec: NodeSpec,
    signal: SignalCfg,
    bus: Arc<UiBus>,
    tell: Sender<Told>,
    told: Receiver<Told>,
    stop: Receiver<()>,
    // how often each other session joined the host, and when its place there is looked at next
    joins: HashMap<String, u64>,
    look_at: Instant,
    regain_at: Instant,
    regain_wait: Duration,
    // this session's own store of shared files is known to the others
    entered: bool,
}

impl Tender {
    fn run(mut self) {
        loop {
            if self.seat.runs() {
                self.mind();
            } else if let Err(e) = self.wait_turn() {
                self.alert(format!("the peer node did not start: {e}"));
                return;
            }
            if !self.pause() {
                return;
            }
        }
    }

    // false once the session stops
    fn pause(&mut self) -> bool {
        let waits = !self.seat.runs() && lock(&self.seat.older).is_some();
        let due = after(if waits { OLDER_EVERY } else { TAKE_EVERY });
        loop {
            select! {
                recv(self.stop) -> _ => return false,
                recv(self.told) -> t => match t {
                    Ok(Told::Joined(who, n)) => {
                        if self.joins.insert(who, n) != Some(n) {
                            self.look_at = Instant::now();
                            return true;
                        }
                    }
                    Ok(Told::Yield) | Err(_) => return true,
                },
                recv(due) -> _ => return true,
            }
        }
    }

    fn alert(&self, text: String) {
        self.bus.update(|s| s.alert(text));
    }

    fn signaller(&self) -> Option<Arc<dyn Signaller>> {
        match (&self.signal, self.spec.transport) {
            (SignalCfg::With(s), Transport::Lan) => Some(s.clone()),
            _ => None,
        }
    }

    fn wait_turn(&mut self) -> io::Result<()> {
        if hosted_here(&self.spec) {
            let older = (!any_held(&self.seat.host))
                .then(|| older_session(&self.dirs, &self.spec, &self.stop))
                .flatten();
            *lock(&self.seat.older) = older;
        } else {
            self.take()?;
        }
        self.share_stores();
        if !self.seat.runs() {
            self.show_fleet();
        }
        Ok(())
    }

    // starts the node when no other session of the project runs one; an error is the node's own and is not tried again
    fn take(&mut self) -> io::Result<()> {
        let older = self.try_take()?;
        *lock(&self.seat.older) = older;
        Ok(())
    }

    // the older session that runs the node instead, if that is why it was not started
    fn try_take(&mut self) -> io::Result<Option<PathBuf>> {
        if any_held(&self.seat.host) || any_held(&self.seat.sockets) {
            return Ok(None);
        }
        let ops = NodeOps {
            ops: SessionOps::new(self.bus.clone()),
            tell: self.tell.clone(),
        };
        let served = match ctl::serve_first(&self.seat.sockets, handler(Arc::new(ops))) {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(None),
            Err(e) => return Err(e),
        };
        // a host takes its own socket before it looks at this one, so at least one of the two sees the other
        if any_held(&self.seat.host) {
            return Ok(None);
        }
        let older = older_session(&self.dirs, &self.spec, &self.stop);
        let stopped = self.stop.try_recv() != Err(TryRecvError::Empty);
        if stopped || (older.is_some() && !self.replaced_older()) {
            return Ok(older);
        }
        let node = NodeRun::start(self.spec.clone(), self.signal.clone())?;
        *lock(&self.seat.run) = Some(node);
        *lock(&self.seat.served) = Some(served);
        self.entered = false;
        self.look_at = Instant::now();
        Ok(None)
    }

    // an older lan host dropped the older session's node when this one joined, and would never hear of it again
    fn replaced_older(&self) -> bool {
        self.signaller()
            .and_then(|s| unless_stopped(&self.stop, move || s.holds_place()))
            .flatten()
            == Some(true)
    }

    fn mind(&mut self) {
        if any_held(&self.seat.host) {
            return self.give_up(HOST_CAME);
        }
        self.share_stores();
        if Instant::now() < self.look_at {
            return;
        }
        let place = self.signaller();
        if place.is_none() && self.seat.handle().is_some_and(|h| !h.ended()) {
            return;
        }
        self.look_at = Instant::now() + PLACE_EVERY;
        if let Some(s) = place {
            return self.keep_place(s);
        }
        if let Some(p) = older_session(&self.dirs, &self.spec, &self.stop) {
            *lock(&self.seat.older) = Some(p);
            self.give_up(OLDER_CAME);
        }
    }

    // only the session that runs the node ever joins again, so two never take the place from each other in turn, and
    // it waits longer each time that was of no use
    fn keep_place(&mut self, s: Arc<dyn Signaller>) {
        let asked = s.clone();
        match unless_stopped(&self.stop, move || asked.holds_place()).flatten() {
            Some(false) => {}
            Some(true) => {
                self.regain_wait = REGAIN_MIN;
                return;
            }
            None => return,
        }
        if Instant::now() < self.regain_at {
            self.look_at = self.regain_at;
            return;
        }
        if unless_stopped(&self.stop, move || s.regain()) == Some(true) {
            self.alert(REJOINED.into());
            self.regain_at = Instant::now() + self.regain_wait;
            self.regain_wait = (self.regain_wait * 2).min(REGAIN_MAX);
        }
    }

    fn give_up(&mut self, why: &str) {
        let run = self.seat.handle();
        let jobs = run.map(|h| h.services().end_jobs()).unwrap_or_default();
        if !jobs.is_empty() {
            let _ = self.stop.recv_timeout(LAST_WORDS);
        }
        self.seat.stop();
        self.alert(format!("{why}{}", jobs_text(&jobs)));
    }

    // a mount offers what it shared under its own id, and so does whichever session of the project runs the node
    fn share_stores(&mut self) {
        let name = self.bus.read().project.clone();
        let (Transport::Lan, Some(name)) = (self.spec.transport, name) else {
            return;
        };
        let room = format!("{}/{}", lan_host(&self.spec.project_id), name.as_str());
        if !self.entered {
            self.entered =
                offers::enter_room(&self.spec.state, &room, &self.spec.project_id).is_ok();
        }
        if let Some(h) = self.seat.handle() {
            h.services()
                .offer_from(&offers::room_stores(&self.spec.state, &room));
        }
    }

    // the machines and jobs the running node sees, for this session's own console
    fn show_fleet(&self) {
        let joins = self.signaller().map_or(0, |s| s.joins());
        let who = self.seat.root.display().to_string();
        let seen = self.seat.runner().and_then(|sock| {
            unless_stopped(&self.stop, move || {
                fleet_at(&sock, &who, joins).ok().flatten()
            })?
        });
        let seen = seen.unwrap_or_default();
        if self.bus.read().fleet != seen {
            self.bus.update(|s| s.fleet = seen);
        }
    }
}

fn fleet_at(sock: &Path, who: &str, joins: u64) -> io::Result<Option<Fleet>> {
    let req = json!({"op": "fleet", "who": who, "joins": joins, PASSED: true});
    let mut call = ctl::call(sock, &req)?.within(FLEET_WAIT)?;
    let line = call.next_line()?.filter(|l| l.kind() == "result");
    Ok(line.and_then(|l| serde_json::from_value(l.value["data"].clone()).ok()))
}

// a host's side: it takes its own socket for good, then the node, from the mount that runs it if one does
struct Owner {
    seat: Arc<Seat>,
    spec: NodeSpec,
    signal: SignalCfg,
}

impl Owner {
    // false while another host session of the project has the socket
    fn serve(&self) -> io::Result<bool> {
        let ops = Arc::new(SessionOps::new(self.spec.bus.clone()));
        match ctl::serve_first(&self.seat.host, handler(ops)) {
            Ok(c) => {
                *lock(&self.seat.served) = Some(c);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn start(self) -> io::Result<()> {
        let node = NodeRun::start(self.spec, self.signal)?;
        *lock(&self.seat.run) = Some(node);
        Ok(())
    }

    fn reclaim(self, mut served: bool, stop: &Receiver<()>) -> io::Result<()> {
        let waits = |d| stop.recv_timeout(d) == Err(RecvTimeoutError::Timeout);
        while !served {
            if !waits(TAKE_EVERY) {
                return Ok(());
            }
            served = self.serve()?;
        }
        let until = Instant::now() + YIELD_WAIT;
        if let Some(sock) = self.seat.sockets.iter().find(|p| ipc::is_held(p)).cloned() {
            let asked = move || {
                let call = ctl::call(&sock, &json!({"op": "node.yield"}));
                call.and_then(|c| c.within(FLEET_WAIT)?.next_line())
            };
            if unless_stopped(stop, asked).is_none() {
                return Ok(());
            }
        }
        // a mount that is suspended lets go later, and the server drops its node for the one that comes now
        while any_held(&self.seat.sockets) && Instant::now() < until {
            if !waits(YIELD_LOOK) {
                return Ok(());
            }
        }
        self.start()
    }
}

impl NodeSeat {
    // a host has its node once this returns, or soon after when a mount had it; a guest's starts beside its mount
    pub fn start(spec: NodeSpec, signal: SignalCfg) -> io::Result<NodeSeat> {
        let dirs = dirs_of(&spec);
        let id = room_id(&spec.state, &room_of(&spec));
        let bus = spec.bus.clone();
        let hosts = bus.read().role == Role::Host;
        let seat = Arc::new(Seat {
            root: spec.root.clone(),
            hosts,
            host: host_sockets(&dirs, &id)?,
            sockets: dirs.ctl_socket_candidates(SOCKET_ROLE, &id)?,
            run: Mutex::new(None),
            served: Mutex::new(None),
            older: Mutex::new(None),
        });
        bus.update(|s| s.room = Some(id));
        let (stop, stopped) = bounded(1);
        let aside = |f: Box<dyn FnOnce() + Send>| {
            thread::Builder::new()
                .name("proj-node-seat".into())
                .spawn(f)
                .map(Some)
        };
        let waiter = if hosts {
            let own = Owner {
                seat: seat.clone(),
                spec,
                signal,
            };
            let served = own.serve()?;
            if served && !any_held(&seat.sockets) {
                own.start()?;
                None
            } else {
                let bus = bus.clone();
                aside(Box::new(move || {
                    if let Err(e) = own.reclaim(served, &stopped) {
                        bus.update(|s| s.alert(format!("the peer node did not start: {e}")));
                    }
                }))?
            }
        } else {
            let (tell, told) = unbounded();
            let now = Instant::now();
            let tender = Tender {
                seat: seat.clone(),
                dirs,
                spec,
                signal,
                bus: bus.clone(),
                tell,
                told,
                stop: stopped,
                joins: HashMap::new(),
                look_at: now,
                regain_at: now,
                regain_wait: REGAIN_MIN,
                entered: false,
            };
            aside(Box::new(move || tender.run()))?
        };
        lock(&SEATS).push(seat.clone());
        Ok(NodeSeat {
            seat,
            bus,
            stop: Some(stop),
            waiter,
        })
    }

    pub fn seat(&self) -> &Arc<Seat> {
        &self.seat
    }

    // true when the command answered one of the node's prompts
    pub fn answer(&self, c: &UiCmd) -> bool {
        lock(&self.seat.run).as_ref().is_some_and(|n| n.answer(c))
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        if self.stop.take().is_none() {
            return;
        }
        if let Some(w) = self.waiter.take() {
            let _ = w.join();
        }
        lock(&SEATS).retain(|s| !Arc::ptr_eq(s, &self.seat));
        self.seat.stop();
        self.bus.update(|s| s.fleet = Fleet::default());
    }
}

impl Drop for NodeSeat {
    fn drop(&mut self) {
        self.halt();
    }
}

// where the node of the session at one of `roots` runs, when another session of the project runs it
pub fn runner(roots: &[PathBuf]) -> Option<PathBuf> {
    let seat = lock(&SEATS)
        .iter()
        .find(|s| roots.contains(&s.root))
        .cloned()?;
    seat.runner()
}

pub fn is_passed(req: &Value) -> bool {
    req.get(PASSED).is_some()
}

// runs an op on the session behind `sock`: its lines come back as they are and the client's go on to it
pub fn pass(sock: &Path, mut req: Value, io: &Io) {
    let offline = |e: &io::Error| {
        Event::error(
            "offline",
            format!("the session that runs this project's peer node did not answer: {e}"),
        )
    };
    if let Some(o) = req.as_object_mut() {
        o.insert(PASSED.into(), json!(true));
    }
    let mut call = match ctl::call(sock, &req) {
        Ok(c) => c,
        Err(e) => {
            io.emit(&offline(&e));
            return;
        }
    };
    let up = call.sender();
    let (over_tx, over) = bounded::<()>(0);
    thread::scope(|sc| {
        sc.spawn(|| pass_input(&up, io, &over));
        loop {
            match call.next_line() {
                Ok(Some(l)) if io.line(l.raw.clone()) => {}
                Ok(_) => break,
                Err(e) => {
                    io.emit(&offline(&e));
                    break;
                }
            }
        }
        // macos does not wake a line still on its way to a session that reads no more
        up.hang_up();
        drop(over_tx);
    });
}

fn pass_input(up: &JsonSender, io: &Io, over: &Receiver<()>) {
    let mut input = io.input().clone();
    loop {
        select! {
            recv(input) -> v => match v {
                Ok(v) => {
                    if up.send(&v).is_err() {
                        input = never();
                    }
                }
                Err(_) => {
                    up.close();
                    input = never();
                }
            },
            recv(io.gone()) -> _ => return up.hang_up(),
            recv(over) -> _ => return,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cloud::path::PathRole;
    use crate::crypto::{
        approvals::Approvals,
        trust::{Identity, PeerKey},
    };
    use crate::exec::policy::Mode;
    use crate::net::conn::{self, In, Link, tests::pair_between};
    use crate::peer::{
        NodeSeen, PeerError, SessionOffer, SigEvent, SigLimits, Signaller,
        lan::{LanSig, own_view},
        live::{
            handles, lan_project_in,
            tests::{Dir, dir, eventually, policy},
        },
    };
    use crate::proto::{
        Msg, Name,
        peer::{Beacon, Scope, Signal},
    };
    use crate::sys::ipc::PairStream;
    use std::{
        fs,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    // the server's room for one machine: how many nodes are in it now, and how many ever came
    struct Room {
        me: PeerKey,
        now: AtomicUsize,
        most: AtomicUsize,
        came: AtomicUsize,
        events: Mutex<Option<Sender<SigEvent>>>,
    }

    impl Signaller for Room {
        fn start(&self, events: Sender<SigEvent>) -> io::Result<()> {
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            self.came.fetch_add(1, Ordering::SeqCst);
            *lock(&self.events) = Some(events.clone());
            let _ = events.send(SigEvent::Online(true));
            let _ = events.send(SigEvent::Hello {
                machine: "me".into(),
                limits: SigLimits::default(),
            });
            let _ = events.send(SigEvent::Presence(vec![NodeSeen {
                machine: "me".into(),
                view: own_view(&self.me, &Name::new("box").unwrap(), None),
                age: None,
            }]));
            Ok(())
        }
        fn open(&self, _: &PeerKey, _: Duration) -> Result<SessionOffer, PeerError> {
            Err(PeerError::Offline("nobody here".into()))
        }
        fn stream(&self, _: &SessionOffer, _: PathRole) -> io::Result<PairStream> {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
        fn close(&self, _: &str) {}
        fn beacon(&self, _: &Beacon) {}
        fn stop(&self) {
            self.now.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct Home {
        d: Dir,
        // the state folder, short enough for sockets, or the sessions of other homes would be in sight
        socks: PathBuf,
        id: Arc<Identity>,
        room: Arc<Room>,
    }

    struct Session {
        seat: Option<NodeSeat>,
        root: PathBuf,
        bus: Arc<UiBus>,
        sock: PathBuf,
        _ctl: CtlServer,
    }

    impl Home {
        fn new(tag: &str) -> Self {
            let d = dir(tag);
            policy(&d.0.join("config"), Mode::AllowAll);
            let mut r = [0u8; 4];
            getrandom::fill(&mut r).unwrap();
            let socks = std::env::temp_dir().join(format!("ps{}", hex(&r)));
            crate::sys::private::create_new_dir(&socks).unwrap();
            let id = Arc::new(Identity::generate().unwrap());
            Self {
                d,
                socks,
                room: Arc::new(Room {
                    me: id.id(),
                    now: AtomicUsize::new(0),
                    most: AtomicUsize::new(0),
                    came: AtomicUsize::new(0),
                    events: Mutex::new(None),
                }),
                id,
            }
        }

        fn spec(&self, name: &str, role: Role, transport: Transport) -> NodeSpec {
            let root = self.d.0.join(name);
            fs::create_dir_all(&root).unwrap();
            let (bus, _wake) = UiBus::new(role);
            bus.update(|s| match role {
                Role::Host => s.root = Some(root.clone()),
                _ => s.mount = Some(root.clone()),
            });
            NodeSpec {
                project_id: "p-1".into(),
                transport,
                name: Name::new("box").unwrap(),
                identity: self.id.clone(),
                approvals: Arc::new(Approvals::load(&self.d.0).unwrap()),
                root,
                state: self.socks.clone(),
                config: self.d.0.join("config"),
                bus,
                account: None,
                keeper: false,
                host_addr: None,
                relay_host: None,
            }
        }

        fn start(&self, spec: NodeSpec) -> Session {
            self.start_with(spec, self.room.clone())
        }

        fn start_with(&self, spec: NodeSpec, signal: Arc<dyn Signaller>) -> Session {
            let (root, bus) = (spec.root.clone(), spec.bus.clone());
            let sock = self
                .socks
                .join(format!("{}.sock", root.file_name().unwrap().display()));
            let ctl = ctl::serve(&sock, handler(Arc::new(SessionOps::new(bus.clone())))).unwrap();
            let seat = NodeSeat::start(spec, SignalCfg::With(signal)).unwrap();
            Session {
                seat: Some(seat),
                root,
                bus,
                sock,
                _ctl: ctl,
            }
        }

        fn guest(&self, name: &str) -> Session {
            self.start(self.spec(name, Role::Guest, Transport::Relay))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.socks);
        }
    }

    impl Session {
        fn runs(&self) -> bool {
            handles().iter().any(|h| h.root() == self.root)
        }

        // the lines an op sent to this session's own control socket answers with
        fn ask(&self, req: &Value) -> Vec<Value> {
            let mut call = ctl::call(&self.sock, req).unwrap();
            call.end_input();
            let mut lines = Vec::new();
            while let Some(l) = call.next_line().unwrap() {
                lines.push(l.value);
            }
            lines
        }
    }

    #[test]
    fn two_sessions_of_a_project_run_one_node_which_both_reach_and_one_takes_over() {
        let h = Home::new("seat-two");
        let mut a = h.guest("a");
        eventually("the first session's node", || a.runs());
        let b = h.guest("b");
        assert_eq!(a.bus.read().room, b.bus.read().room);
        eventually("the second one's way to it", || {
            b.ask(&json!({"op": "machines.live"}))[0]["t"] == "result"
        });
        thread::sleep(TAKE_EVERY * 2);
        assert!(a.runs() && !b.runs());
        assert_eq!(
            h.room.came.load(Ordering::SeqCst),
            1,
            "nobody was pushed out"
        );
        eventually("the second one's console to show the machines", || {
            let fleet = b.bus.read().fleet.clone();
            fleet.live && fleet.machines.iter().any(|m| m.machine_id == "me")
        });

        let runs = json!({"op": "exec.spawn", "on": "me", "shell": "echo once >> ran; cat ran"});
        let lines = b.ask(&runs);
        let kinds: Vec<&str> = lines.iter().filter_map(|l| l["t"].as_str()).collect();
        assert_eq!(kinds, ["job", "out", "exit"], "{lines:?}");
        assert_eq!(lines[1]["text"], "once\n");
        assert_eq!(fs::read_to_string(a.root.join("ran")).unwrap(), "once\n");
        assert!(!b.root.join("ran").exists(), "a job lands once");
        let jobs = |s: &Session| s.ask(&json!({"op": "jobs.list"}))[0]["data"].clone();
        assert_eq!(jobs(&a), jobs(&b));

        a.seat.take().unwrap().stop();
        eventually("the takeover", || b.runs());
        assert_eq!(h.room.came.load(Ordering::SeqCst), 2);
        assert_eq!(h.room.most.load(Ordering::SeqCst), 1, "never two at once");
        assert_eq!(b.ask(&json!({"op": "machines.live"}))[0]["t"], "result");
    }

    #[test]
    fn a_host_that_comes_back_takes_the_node_from_the_mount_that_ran_it_meanwhile() {
        let h = Home::new("seat-back");
        let host = || h.start(h.spec("host", Role::Host, Transport::Relay));
        let came = || h.room.came.load(Ordering::SeqCst);
        // `host --cloud`, then `join` of the same project on the same device
        let mut first = host();
        assert!(first.runs());
        let mount = h.guest("mount");
        eventually("the mount's way to the host's node", || {
            mount.ask(&json!({"op": "machines.live"}))[0]["t"] == "result"
        });
        thread::sleep(TAKE_EVERY * 2);
        assert!(!mount.runs() && came() == 1);

        // `proj stop --keep`: the mount has the node while no host runs
        first.seat.take().unwrap().stop();
        drop(first);
        eventually("the mount to take over", || mount.runs());
        eventually("the server to name the mount's node", || {
            let live = mount.ask(&json!({"op": "machines.live"}));
            live[0].to_string().contains(r#""me""#)
        });
        let runs = |shell: &str| json!({"op": "exec.spawn", "on": "me", "shell": shell});
        let sock = mount.sock.clone();
        let long = runs("echo up; exec sleep 600");
        let caller = thread::spawn(move || {
            let mut call = ctl::call(&sock, &long).unwrap();
            let mut last = Value::Null;
            while let Some(l) = call.next_line().unwrap() {
                last = l.value;
            }
            last
        });
        let jobs = || {
            let h = handles().into_iter().find(|h| h.root() == mount.root);
            h.map_or(0, |h| h.services().local_jobs().len())
        };
        eventually("the job to run in the mount", || {
            jobs() == 1 || caller.is_finished()
        });
        assert!(!caller.is_finished(), "{:?}", caller.join());

        // the host comes back, is not kept waiting, and gets the node
        let dirs = dirs_of(&h.spec("mount", Role::Guest, Transport::Relay));
        assert!(host_since(&dirs, "p-1").is_none());
        let at = Instant::now();
        let again = host();
        assert!(host_since(&dirs, "p-1").is_some() && host_since(&dirs, "p-2").is_none());
        assert!(at.elapsed() < Duration::from_secs(1), "{:?}", at.elapsed());
        eventually("the host's node", || again.runs());
        assert!(!mount.runs());
        assert_eq!(h.room.most.load(Ordering::SeqCst), 1, "never two at once");
        let end = caller.join().unwrap();
        assert_eq!(
            (&end["t"], &end["reason"]),
            (&json!("exit"), &json!("node-quit"))
        );
        eventually("the mount to say so", || {
            let said = mount.bus.read().alerts.clone();
            said.iter()
                .any(|a| a.starts_with(HOST_CAME) && a.contains("sleep 600"))
        });

        // from now on jobs land in the host, and nothing goes back and forth
        eventually("the server to name the host's node", || {
            let live = again.ask(&json!({"op": "machines.live"}));
            live[0].to_string().contains(r#""me""#)
        });
        let lines = mount.ask(&runs("echo here > at"));
        assert_eq!(lines.last().unwrap()["code"], 0, "{lines:?}");
        assert!(again.root.join("at").exists() && !mount.root.join("at").exists());
        thread::sleep(TAKE_EVERY * 3);
        assert!(again.runs() && !mount.runs());
        assert_eq!(came(), 3);
    }

    #[test]
    fn a_mount_whose_node_an_older_session_replaced_leaves_it_to_that_one() {
        let h = Home::new("seat-replaced");
        let a = h.guest("a");
        eventually("the node", || a.runs());
        let fatal = |why: &str| {
            let tx = lock(&h.room.events).clone().unwrap();
            tx.send(SigEvent::Fatal(why.into())).unwrap();
        };
        let old = h.d.0.join("old");
        fs::create_dir_all(&old).unwrap();
        let dirs = dirs_of(&h.spec("a", Role::Guest, Transport::Relay));
        links::record(&dirs, &old, "p-1", "web", "https://proj.sh").unwrap();
        let report = format!(
            "session role=host pid=1 project=web root={} host=proj.sh/web online=false\n",
            old.display()
        );
        let sock = dirs.ctl_socket("host", "old").unwrap();
        let older = ctl::serve(&sock, Handler::text(move |_| report.clone())).unwrap();
        thread::sleep(TAKE_EVERY * 2);
        assert!(a.runs(), "it only leaves a node the server ended");
        fatal("replaced");
        eventually("the node to be left to the older host", || !a.runs());
        assert_eq!(a.seat.as_ref().unwrap().seat().runner(), Some(sock));
        assert_eq!(h.room.came.load(Ordering::SeqCst), 1);
        drop(older);
        eventually("the node once the older host ended", || a.runs());
    }

    #[test]
    fn a_suspended_session_keeps_no_session_from_ending() {
        let h = Home::new("seat-mute");
        let dirs = dirs_of(&h.spec("a", Role::Guest, Transport::Relay));
        let mutes: Vec<_> = (0..3)
            .map(|i| ipc::bind(&dirs.ctl_socket("guest", &format!("mute{i}")).unwrap()).unwrap())
            .collect();
        let mut a = h.guest("a");
        thread::sleep(Duration::from_millis(100));
        let at = Instant::now();
        a.seat.take().unwrap().stop();
        assert!(
            at.elapsed() < Duration::from_millis(700),
            "{:?}",
            at.elapsed()
        );
        let b = h.guest("b");
        eventually("the node beside them", || b.runs());
        drop(mutes);
    }

    // a lan host of v0.4.4: its hub hears only the session of a machine that joined last, whatever that one runs
    struct OldHost {
        id: Identity,
        last: Mutex<u64>,
        // the session whose node the other machines can reach
        node: Mutex<Option<u64>>,
    }

    impl OldHost {
        fn joined(self: &Arc<Self>, guest: &Identity) -> (conn::Session, u64) {
            let (g, hosted) = pair_between(&self.id, guest);
            hosted.link.accept_signals();
            let gid = {
                let mut last = lock(&self.last);
                *last += 1;
                *lock(&self.node) = None;
                *last
            };
            let me = self.clone();
            thread::spawn(move || {
                for m in hosted.inbox.iter() {
                    let In::Msg(Msg::Signal(s)) = m else { continue };
                    if *lock(&me.last) != gid {
                        continue;
                    }
                    let answer = match s {
                        Signal::Open { session, .. } => Signal::Close { session },
                        Signal::Presence(v) => {
                            *lock(&me.node) = (!v.is_empty()).then_some(gid);
                            Signal::Presence(v)
                        }
                        _ => continue,
                    };
                    let _ = hosted.link.send(Msg::Signal(answer));
                }
            });
            (g, gid)
        }

        fn hears(&self, m: &LanMount) -> bool {
            *lock(&self.node) == Some(m.gid.load(Ordering::SeqCst) as u64)
        }
    }

    // a mount's side of the connection, made again whenever it ends, as the guest's event loop does
    struct LanMount {
        s: Session,
        gid: Arc<AtomicUsize>,
        joins: Arc<AtomicUsize>,
        link: Arc<Mutex<Link>>,
        up: Arc<AtomicBool>,
        pump: Option<JoinHandle<()>>,
    }

    impl LanMount {
        fn join(h: &Home, host: &Arc<OldHost>, name: &str) -> Self {
            let lan = LanSig::new(h.id.id(), Name::new(name).unwrap(), None, false);
            let mut spec = h.spec(name, Role::Guest, Transport::Lan);
            spec.project_id = lan_project_in(&host.id.id(), name);
            spec.host_addr = Some("192.0.2.7:7420".parse().unwrap());
            spec.bus.update(|s| s.project = Name::new("web").ok());
            let (mut g, first) = host.joined(&h.id);
            let s = h.start_with(spec, Arc::new(lan.clone()));
            lan.attach(g.link.clone());
            let gid = Arc::new(AtomicUsize::new(first as usize));
            let joins = Arc::new(AtomicUsize::new(1));
            let link = Arc::new(Mutex::new(g.link.clone()));
            let up = Arc::new(AtomicBool::new(true));
            let (o, id) = (host.clone(), h.id.clone());
            let (gid2, joins2, link2, up2) = (gid.clone(), joins.clone(), link.clone(), up.clone());
            let pump = thread::spawn(move || {
                loop {
                    for m in g.inbox.iter() {
                        match m {
                            In::Msg(Msg::Signal(s)) => lan.deliver(s),
                            In::Closed(_) => break,
                            _ => {}
                        }
                    }
                    lan.detach();
                    if !up2.load(Ordering::SeqCst) {
                        return;
                    }
                    let (next, n) = o.joined(&id);
                    gid2.store(n as usize, Ordering::SeqCst);
                    joins2.fetch_add(1, Ordering::SeqCst);
                    *lock(&link2) = next.link.clone();
                    lan.attach(next.link.clone());
                    g = next;
                }
            });
            Self {
                s,
                gid,
                joins,
                link,
                up,
                pump: Some(pump),
            }
        }

        fn drop_link(&self) {
            lock(&self.link).close(conn::CloseReason::Local);
        }

        fn joins(&self) -> usize {
            self.joins.load(Ordering::SeqCst)
        }
    }

    impl Drop for LanMount {
        fn drop(&mut self) {
            if let Some(seat) = self.s.seat.take() {
                seat.stop();
            }
            self.up.store(false, Ordering::SeqCst);
            self.drop_link();
            if let Some(p) = self.pump.take() {
                let _ = p.join();
            }
        }
    }

    fn old_host() -> Arc<OldHost> {
        Arc::new(OldHost {
            id: Identity::generate().unwrap(),
            last: Mutex::new(0),
            node: Mutex::new(None),
        })
    }

    #[test]
    fn the_node_stays_reachable_through_an_older_lan_host_when_a_second_session_joins() {
        let h = Home::new("seat-oldhub");
        let host = old_host();
        let a = LanMount::join(&h, &host, "a");
        eventually("the host to hear of the first one's node", || {
            a.s.runs() && host.hears(&a)
        });
        assert_eq!(a.joins(), 1, "alone it has nothing to win back");

        // the second one's connection is the only one the host listens to, until the first one joins again
        let b = LanMount::join(&h, &host, "b");
        assert!(!host.hears(&a));
        eventually("the first one's node to be heard again", || host.hears(&a));
        assert_eq!((a.joins(), b.joins()), (2, 1));
        assert!(a.s.runs() && !b.s.runs(), "the node and its jobs stay");
        assert!(a.s.bus.read().alerts.iter().any(|x| x == REJOINED));
        thread::sleep(TAKE_EVERY * 4);
        assert_eq!(
            (a.joins(), b.joins()),
            (2, 1),
            "nothing goes back and forth"
        );

        // the second one's connection drops and comes back
        b.drop_link();
        eventually("the second one to be back", || b.joins() == 2);
        eventually("the node to be heard once more", || host.hears(&a));
        thread::sleep(TAKE_EVERY * 4);
        assert_eq!((a.joins(), b.joins()), (3, 2));

        // the first one ends: the host forgot the second one, which joins again to be heard
        drop(a);
        eventually("the second one's node to be heard", || {
            b.s.runs() && host.hears(&b)
        });
        assert_eq!(b.joins(), 3);
    }

    #[test]
    fn a_session_beside_an_older_one_runs_the_node_where_the_host_hears_only_the_newest() {
        let h = Home::new("seat-oldboth");
        let host = old_host();
        let dirs = dirs_of(&h.spec("b", Role::Guest, Transport::Lan));
        let report = format!(
            "session role=guest pid=1 mount=/m host=192.0.2.7:7420\npeer id=1 name=h fpr={}\n",
            host.id.id().fpr_hex()
        );
        let sock = dirs.ctl_socket("guest", "old").unwrap();
        let _older = ctl::serve(&sock, Handler::text(move |_| report.clone())).unwrap();
        // the older session joined first and its node was heard, until this one joined
        let (_old, _) = host.joined(&h.id);
        let b = LanMount::join(&h, &host, "b");
        eventually("this machine's node to be heard", || {
            b.s.runs() && host.hears(&b)
        });
        // the older one joins again and is the newest: the deaf session waits, and does not take turns with it
        let (_again, _) = host.joined(&h.id);
        eventually("the node to be heard again", || host.hears(&b));
        let joins = b.joins();
        thread::sleep(TAKE_EVERY * 4);
        assert_eq!(b.joins(), joins);
    }

    #[test]
    fn files_shared_through_one_lan_session_are_offered_by_whichever_runs_the_node() {
        let h = Home::new("seat-files");
        let host = old_host();
        let names = |s: &Session| -> Vec<String> {
            let h = handles().into_iter().find(|h| h.root() == s.root);
            let mut v: Vec<String> = h
                .iter()
                .flat_map(|h| h.services().offers())
                .map(|o| o.name.as_str().to_owned())
                .collect();
            v.sort();
            v
        };
        let share = |s: &Session, name: &str| {
            let at = h.d.0.join(name);
            fs::write(&at, name).unwrap();
            let h = handles().into_iter().find(|h| h.root() == s.root).unwrap();
            let name = Name::new(name).unwrap();
            h.services()
                .publish(&at, name, Scope::Project, None)
                .unwrap();
        };
        // b's own store holds a file from an earlier time
        let b = LanMount::join(&h, &host, "b");
        eventually("b's node", || b.s.runs());
        share(&b.s, "earlier");
        drop(b);

        let a = LanMount::join(&h, &host, "a");
        eventually("a's node", || a.s.runs());
        share(&a.s, "through-a");
        eventually("b's file beside a's", || {
            names(&a.s) == ["earlier", "through-a"]
        });
        let b = LanMount::join(&h, &host, "b");
        drop(a);
        eventually("b's node", || b.s.runs());
        eventually("both files after the takeover", || {
            names(&b.s) == ["earlier", "through-a"]
        });

        // another project of the same host has files of its own
        let c = LanMount::join(&h, &host, "c");
        c.s.bus.update(|s| s.project = Name::new("api").ok());
        drop(b);
        eventually("c's node", || c.s.runs());
        thread::sleep(TAKE_EVERY * 2);
        assert!(names(&c.s).is_empty(), "{:?}", names(&c.s));
    }

    #[test]
    fn a_job_run_through_another_session_takes_its_input_from_the_caller() {
        let h = Home::new("seat-in");
        let a = h.guest("a");
        eventually("the node", || a.runs());
        let b = h.guest("b");
        eventually("the second one's way to it", || {
            b.ask(&json!({"op": "machines.live"}))[0]["t"] == "result"
        });
        let mut call = ctl::call(
            &b.sock,
            &json!({"op": "exec.spawn", "on": "me", "argv": ["cat"], "stdin": true}),
        )
        .unwrap();
        let up = call.sender();
        up.send(&json!({"input": "aGkK"})).unwrap();
        up.send(&json!({"eof": true})).unwrap();
        up.close();
        let mut out = String::new();
        while let Some(l) = call.next_line().unwrap() {
            out.push_str(l.value["text"].as_str().unwrap_or(""));
        }
        assert_eq!(out, "hi\n");
    }

    struct Deaf;

    impl ctl::JsonOps for Deaf {
        fn run(&self, _: Value, io: &Io) {
            thread::sleep(Duration::from_millis(500));
            io.emit(&json!({"t": "result"}));
        }
    }

    #[test]
    fn a_passed_command_ends_while_input_still_pours_in() {
        let d = dir("deaf");
        let p = d.0.join("t.sock");
        let srv = ctl::serve(
            &p,
            ctl::Handler::text(|_| String::new()).with_json(Arc::new(Deaf)),
        )
        .unwrap();
        let (tx, input) = bounded(1);
        let (io, out, _gone) = Io::pair(input);
        let flood = thread::spawn(move || {
            let line = json!({"input": "x".repeat(60_000)});
            while tx.send(line.clone()).is_ok() {}
        });
        let began = Instant::now();
        pass(&p, json!({"op": "any"}), &io);
        assert!(began.elapsed() < Duration::from_secs(20), "it hung");
        drop(io);
        flood.join().unwrap();
        let got: Vec<String> = out.iter().collect();
        assert_eq!(got, ["{\"t\":\"result\"}"]);
        drop(srv);
    }

    #[test]
    fn another_project_has_a_node_of_its_own() {
        let h = Home::new("seat-other");
        let a = h.guest("a");
        let mut spec = h.spec("b", Role::Guest, Transport::Relay);
        spec.project_id = "p-2".into();
        let b = h.start(spec);
        eventually("both nodes", || a.runs() && b.runs());
        assert_ne!(a.bus.read().room, b.bus.read().room);
    }

    #[test]
    fn a_mount_beside_its_lan_host_uses_the_hosts_node_and_never_runs_one() {
        let h = Home::new("seat-host");
        let at = "127.0.0.1:47480".parse().unwrap();
        let lan = |name: &str, role| {
            let mut s = h.spec(name, role, Transport::Lan);
            s.project_id = lan_project_in(&h.id.id(), name);
            s.host_addr = Some(at);
            s
        };
        let mut host = h.start(lan("host", Role::Host));
        assert!(host.runs(), "a host has its node at once");
        assert!(host.seat.as_ref().unwrap().seat().node().is_some());
        let mount = h.start(lan("mount", Role::Guest));
        assert_eq!(mount.ask(&json!({"op": "machines.live"}))[0]["t"], "result");
        host.seat.take().unwrap().stop();
        thread::sleep(TAKE_EVERY * 2);
        assert!(!mount.runs(), "a lan project is offline without its host");
        assert_eq!(
            mount.ask(&json!({"op": "machines.live"}))[0]["code"],
            "offline"
        );
    }

    #[test]
    fn a_session_of_an_older_proj_keeps_its_node_and_answers_for_the_others() {
        let h = Home::new("seat-older");
        let old = h.d.0.join("old");
        fs::create_dir_all(&old).unwrap();
        let dirs = dirs_of(&h.spec("a", Role::Guest, Transport::Relay));
        links::record(&dirs, &old, "p-1", "web", "https://proj.sh").unwrap();
        // what v0.4.4 reports: a session record without a version
        let report = format!(
            "session role=guest pid=1 project=web host=proj.sh/web mount={} mounted=true\n",
            old.display()
        );
        struct Says;
        impl ctl::JsonOps for Says {
            fn run(&self, _: Value, io: &Io) {
                io.emit(&json!({"t": "result", "data": "older"}));
            }
        }
        let sock = dirs.ctl_socket("guest", "old").unwrap();
        let text = report.clone();
        let older = ctl::serve(
            &sock,
            Handler::text(move |_| text.clone()).with_json(Arc::new(Says)),
        )
        .unwrap();
        let a = h.guest("a");
        eventually("ops to reach the older session", || {
            a.ask(&json!({"op": "machines.live"}))[0]["data"] == "older"
        });
        assert!(!a.runs());
        assert_eq!(h.room.came.load(Ordering::SeqCst), 0);
        drop(older);
        eventually("the node once the older one ended", || a.runs());

        let spec = h.spec("x", Role::Guest, Transport::Relay);
        let linked = links::list(&dirs).unwrap();
        assert!(is_older(&report, &spec, &linked));
        let newer = report.replace("pid=1", "pid=1 version=0.4.5");
        assert!(!is_older(&newer, &spec, &linked));
        let elsewhere = report.replace("/old", "/another");
        assert!(!is_older(&elsewhere, &spec, &linked));
        // a lan session in the linked folder is no session of the cloud project
        let lan = report.replace("host=proj.sh/web", "host=192.0.2.7:7420");
        assert!(!is_older(&lan, &spec, &linked));
        let hosts = |more: &str| {
            let at = old.display();
            format!("session role=host pid=1 project=web root={at} {more}online=false\n")
        };
        assert!(is_older(&hosts("host=proj.sh/web "), &spec, &linked));
        for lan in [
            "listen=0.0.0.0:7420 ",
            "listen=0.0.0.0:7420 host=proj.sh/web ",
        ] {
            assert!(!is_older(&hosts(lan), &spec, &linked), "{lan}");
        }
    }

    #[test]
    fn an_older_lan_session_is_told_by_its_hosts_key_and_port() {
        let h = Home::new("seat-lan");
        let host = Identity::generate().unwrap();
        let mut spec = h.spec("a", Role::Guest, Transport::Lan);
        spec.project_id = lan_project_in(&host.id(), "a");
        spec.host_addr = Some("192.0.2.7:7420".parse().unwrap());
        let report = |port: u16, fpr: &str| {
            format!(
                "session role=guest pid=1 mount=/m host=192.0.2.7:{port}\npeer id=1 name=h fpr={fpr}\n"
            )
        };
        let fpr = host.id().fpr_hex();
        assert!(is_older(&report(7420, &fpr), &spec, &[]));
        assert!(!is_older(&report(7421, &fpr), &spec, &[]));
        assert!(!is_older(&report(7420, "00112233aabbccdd"), &spec, &[]));
        let hosting = "session role=host pid=1 root=/r listen=0.0.0.0:7420\n";
        assert!(
            !is_older(hosting, &spec, &[]),
            "another machine hosts this one"
        );
        spec.project_id = lan_project_in(&h.id.id(), "a");
        assert!(is_older(hosting, &spec, &[]));
    }
}
