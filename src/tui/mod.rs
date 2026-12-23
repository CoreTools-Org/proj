use crate::exec::policy::Reply;
use crate::proto::{
    Name, Notice, NoticeKind,
    hs::{Ceiling, Role},
};
use crate::settle::{Outbox, Settler};
use crossbeam_channel::Sender;
use std::{collections::VecDeque, net::SocketAddr, path::PathBuf, sync::Mutex};

pub mod anim;
pub mod app;
pub mod compose;
pub mod dash;
pub mod diff;
pub mod dither;
pub mod ds;
pub mod feed;
pub mod pending;
pub mod theme;
pub mod view;
pub mod views;
pub mod widgets;
pub mod wire;

pub const NOTICES_MAX: usize = 200;
pub const ALERTS_MAX: usize = 8;

// a long start-up step with real counts, shown as a loading card until it ends
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoadProgress {
    #[serde(deserialize_with = "wire::interned")]
    pub step: wire::Label,
    pub done: u64,
    // 0 when the size of the work is not known yet
    pub total: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConnState {
    Waiting,
    Discovering,
    Handshaking,
    Pairing {
        sas: [u8; 8],
    },
    Syncing {
        done: u64,
        total: u64,
    },
    Live,
    Disconnected {
        since_ms: u64,
        reason: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerView {
    pub id: u64,
    pub name: Name,
    pub fpr: [u8; 8],
    pub state: ConnState,
    pub rtt_us: u32,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FoundHost {
    pub label: Name,
    pub addr: SocketAddr,
    pub fpr: [u8; 8],
    pub paired: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PairPrompt {
    pub peer: u64,
    pub name: Name,
    // None when no code is compared: raising a ceiling, or a machine a guest vouched for
    pub sas: Option<[u8; 8]>,
    pub expires_ms: u64,
    // a relay host's approval; None for a lan pairing
    pub relay: Option<RelayAsk>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RelayAsk {
    pub fpr: [u8; 8],
    // what `a` approves: the roster role, or the raised ceiling
    pub role: Ceiling,
    pub kind: AskKind,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AskKind {
    // first contact, compared by the code
    Approve,
    // the roster grants more than the ceiling approved earlier
    Raise { from: Ceiling },
    // an editor guest vouched for this machine
    Vouch { by: Name },
}

// a machine of the project asks to run a command here and the policy wants this user to decide
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecPrompt {
    pub id: u64,
    pub caller: Name,
    pub fpr: [u8; 8],
    // what the caller may do here: the lowest of this machine's ceiling and the roster role
    pub role: Ceiling,
    pub cmd: ExecCmd,
    pub cwd: String,
    // names only; the values never reach the prompt
    pub env: Vec<String>,
    pub pty: bool,
    // the caller may send the job input while it runs
    #[serde(default)]
    pub stdin: bool,
    // the limits the caller asked for, as words, empty when it asked for none
    pub limits: String,
    pub expires_ms: u64,
    // the command or its facts were cut on the way to this front end: it may be allowed, never remembered
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExecCmd {
    Argv(Vec<String>),
    Shell(String),
}

// first contact with another machine of the project: both users compare the code
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerPrompt {
    pub id: u64,
    pub name: Name,
    // the roster's name, which the server chose, because this machine has none stored for the key
    pub unverified: bool,
    pub fpr: [u8; 8],
    pub sas: [u8; 8],
    // what `a` grants: the role the project gives that machine
    pub role: Ceiling,
    // true when the other machine opened the session
    pub incoming: bool,
    pub expires_ms: u64,
    // context only, as the server or the other machine states it; empty when unknown
    pub machine: String,
    pub os: String,
    pub arch: String,
    pub ephemeral: bool,
    pub sandbox: bool,
    pub project: String,
    // how this machine approved the other one earlier: "", "local", "vouch" or "sas"
    pub via: String,
}

// what the peer node of this session is doing for other machines right now
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteCounts {
    // jobs other machines run here
    pub jobs: u32,
    // peer sessions other machines opened to this one
    pub incoming: u32,
    // peer sessions this machine opened to others
    pub outgoing: u32,
}

pub fn ceiling_word(c: Ceiling) -> &'static str {
    crate::crypto::approvals::ceiling_word(c)
}

impl AskKind {
    pub fn word(&self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Raise { .. } => "raise",
            Self::Vouch { .. } => "vouch",
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    pub files: u64,
    pub cached_bytes: u64,
    pub cache_cap: u64,
    pub fetches: u64,
    pub commits: u64,
    pub merged: u64,
    pub refused: u64,
    pub tx: u64,
    pub rx: u64,
    pub inject_backlog: u32,
    // host: indexed files whose content hash is not known yet
    pub hash_pending: u32,
    pub skew_ms: i64,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UiSnapshot {
    pub role: Role,
    pub project: Option<Name>,
    pub mount: Option<PathBuf>,
    pub peers: Vec<PeerView>,
    pub pairing: Option<PairPrompt>,
    // the `peer` of a pairing accepted here, which stays open until the other side confirms its code
    #[serde(default)]
    pub accepted: Option<u64>,
    pub hosts: Vec<FoundHost>,
    pub stats: Stats,
    pub notices: VecDeque<(u64, Notice)>,
    #[serde(deserialize_with = "wire::interned_vec")]
    pub hints: Vec<&'static str>,
    // host: trust changes and failures the user must hear about, newest last
    pub alerts: Vec<String>,
    pub root: Option<PathBuf>,
    pub listen: Option<SocketAddr>,
    // what the guest dials, as its dialer names it: an address for tcp, a project for the cloud
    pub host_addr: Option<String>,
    pub mounted: bool,
    pub discovering: bool,
    pub io: Vec<PeerIo>,
    pub guest: GuestStats,
    pub git: GitUi,
    pub load: Option<LoadProgress>,
    // host side: the guest holding the git claim; not part of the line protocol
    pub claim_by: Option<String>,
    // cloud and relay sessions: the carrier each connection runs on; empty for lan sessions. not in the line protocol
    pub paths: Vec<PeerPath>,
    // guest: when the next dial to the host starts, while it is waiting to retry
    pub retry_at_ms: Option<u64>,
    // exec requests waiting for this user, oldest first
    pub exec_asks: Vec<ExecPrompt>,
    // code compares with other machines of the project, oldest first
    pub peer_asks: Vec<PeerPrompt>,
    pub remote: RemoteCounts,
    // the machines of the project and the jobs on them, as this session's peer node last saw them
    #[serde(default)]
    pub fleet: crate::remote::fleet::Fleet,
    // the log of a session that runs detached from the command that started it
    #[serde(skip)]
    pub detached: Option<PathBuf>,
    // a relay project is let go of instead of deleted when this session ends
    #[serde(skip)]
    pub keep_relay: bool,
    // a host whose fronts are not all up yet, which `up` asks
    #[serde(skip)]
    pub starting: bool,
    // the same for every session of one project on this device, once its peer node is looked after
    #[serde(default)]
    pub room: Option<String>,
    // host: the relay project it serves, as `project_ref` names it, while it is online
    #[serde(default)]
    pub serves: Option<String>,
    // where a joined session keeps what never leaves this machine; it goes with the session
    #[serde(default)]
    pub local_store: Option<PathBuf>,
}

// which carrier a cloud or relay connection uses
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Via {
    // through the proj cloud websocket to a cloud-hosted project
    Cloud,
    // through the cloud relay to a host machine
    Relay,
    // a direct quic path found by hole punching
    Direct,
}

impl Via {
    pub fn word(self) -> &'static str {
        match self {
            Via::Cloud => "cloud",
            Via::Relay => "relay",
            Via::Direct => "direct",
        }
    }
}

// one connection's path: `peer` is the fingerprint of the other side, None on a guest (its one host)
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerPath {
    // one per path session, so a reconnect's new path and the old one's teardown never mix
    pub id: u64,
    pub peer: Option<[u8; 8]>,
    // None while no carrier is up
    pub via: Option<Via>,
    pub rtt_us: u64,
    pub relay_up: bool,
    pub direct_up: bool,
    // relay projects try to upgrade to a direct path; cloud projects never do
    pub upgradable: bool,
    pub since_ms: u64,
}

impl UiSnapshot {
    // a host that serves through the cloud, alone or beside its lan front; `host_addr` is the label guests join by
    pub fn online(&self) -> bool {
        self.role == Role::Host && self.host_addr.is_some()
    }

    // the path of the connection to `peer`, or the guest's own path
    pub fn path_of(&self, fpr: &[u8; 8]) -> Option<&PeerPath> {
        self.paths
            .iter()
            .rev()
            .find(|p| p.peer.as_ref() == Some(fpr))
            .or_else(|| self.paths.iter().rev().find(|p| p.peer.is_none()))
    }
}
// the guest's view of the host's git claim; Off when the host has no claim (every LAN host)
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GitUi {
    #[default]
    Off,
    Free,
    Held,
    // another session holds it, by the name the host gave
    Busy(String),
}
impl GitUi {
    pub fn word(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Free => "free",
            Self::Held => "held",
            Self::Busy(_) => "busy",
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub enum UiCmd {
    // a relay approval may name the ceiling; None takes the role shown
    Accept(u64, Option<Ceiling>),
    // the answer to an exec request
    Exec(u64, Reply),
    // the answer to a code compare with another machine: the ceiling granted, None when the codes differ
    Verify(u64, Option<Ceiling>),
    Reject(u64),
    // relay host: reject the prompt and deny its machine until `proj trust allow`
    Deny(u64),
    Join(usize),
    Confirm(bool),
    Revoke(u64),
    // guest: let go of the git claim this session holds
    ReleaseGit,
    // lan host: also serve as a relay project, so cloud-only machines can join
    GoOnline,
    // host: end the relay front only; lan guests stay
    GoOffline,
    Quit,
}
pub struct UiBus {
    snap: Mutex<UiSnapshot>,
    wake: Sender<()>,
    role: Role,
    feed: feed::FeedSlot,
    // bumped by every update, so the interactive loop can tell a wake that changed nothing
    ver: AtomicU64,
    // front ends that can answer a prompt: a console, or a line client whose input is still open
    fronts: Arc<AtomicUsize>,
    // a joined session's undelivered edits; a host has none
    settler: std::sync::Mutex<Option<Arc<Settler>>>,
}

// held by a front end for as long as a user can answer prompts through it
pub struct FrontGuard(Arc<AtomicUsize>);

impl Drop for FrontGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl UiBus {
    pub fn front(&self) -> FrontGuard {
        self.fronts.fetch_add(1, Ordering::AcqRel);
        FrontGuard(self.fronts.clone())
    }

    // whether anyone could answer a prompt now
    pub fn answerable(&self) -> bool {
        self.fronts.load(Ordering::Acquire) > 0
    }
}

impl UiBus {
    pub fn update(&self, f: impl FnOnce(&mut UiSnapshot)) {
        if let Ok(mut s) = self.snap.lock() {
            f(&mut s);
        }
        self.ver.fetch_add(1, Ordering::Release);
        let _ = self.wake.try_send(());
    }
    pub fn feed(&self) -> &feed::FeedSlot {
        &self.feed
    }
    pub fn set_outbox(&self, outbox: Arc<dyn Outbox>) {
        *crate::sys::lock(&self.settler) = Some(Arc::new(Settler::new(outbox)));
    }
    pub fn settler(&self) -> Option<Arc<Settler>> {
        crate::sys::lock(&self.settler).clone()
    }
    // changes with every update, so a poller can skip a snapshot clone when nothing happened
    pub fn version(&self) -> u64 {
        self.ver.load(Ordering::Acquire)
    }
    // a notice goes to the snapshot as always and is mirrored into the activity feed
    pub fn notice(&self, ts_ms: u64, n: Notice) {
        let by = match self.role {
            Role::Host => feed::By::Host,
            Role::Guest | Role::Peer => feed::By::Local,
        };
        self.feed.push_batch([feed::Entry {
            id: 0,
            ts_ms,
            what: feed::What::Notice(n.kind),
            by,
            path: n.path.clone(),
            from: None,
            size: 0,
            old: None,
            new: None,
            ver: 0,
            merged: false,
        }]);
        self.update(|s| s.push_notice(ts_ms, n));
    }
    pub fn read(&self) -> UiSnapshot {
        self.snap
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
}

// the pre-shell compositor kept for tests leaves some of these unused in release builds
#[allow(unused_imports)]
use crossbeam_channel::{Receiver, at, bounded, never, select};
use diff::{DiffSource, DiffView};
use feed::{Entry, FeedSlot};
#[allow(unused_imports)]
use ratatui::{
    DefaultTerminal, Terminal,
    backend::Backend,
    buffer::Buffer,
    crossterm::{
        Command,
        cursor::SetCursorStyle,
        event::{
            self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste,
            EnableFocusChange, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
            MouseEvent, MouseEventKind,
        },
        execute, queue,
        terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
    },
    layout::Rect,
};
#[cfg(test)]
use std::time::Instant;
use std::{
    fmt::{self, Write as _},
    io::{self, BufRead, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[allow(unused_imports)]
use theme::Depth;
#[allow(unused_imports)]
use view::{FeedUi, Focus, Hits, ViewState};

const FRAME_MIN: Duration = anim::FRAME;
const UNFOCUSED_FRAME: Duration = Duration::from_secs(1);
const CMD_TIMEOUT: Duration = Duration::from_secs(1);
const LINE_MAX: u64 = 4096;
const REPORT_NOTICES: usize = 20;

// per-peer transfer counters, kept beside PeerView so producers update them in place
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerIo {
    pub id: u64,
    pub tx: u64,
    pub rx: u64,
    pub pending: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GuestStats {
    pub hits: u64,
    pub misses: u64,
    pub inflight: u32,
    pub prefetch_done: u64,
    pub prefetch_total: u64,
    // the memory read tier; a zero cap means it is off
    pub ram_cap: u64,
    pub ram_bytes: u64,
    pub ram_hits: u64,
    pub ram_misses: u64,
    pub ram_evictions: u64,
    pub passthrough: bool,
    // the macfuse backend and how a host change reaches the kernel (native, injected, off, probing); empty elsewhere
    #[serde(deserialize_with = "wire::interned")]
    pub backend: wire::Label,
    #[serde(deserialize_with = "wire::interned")]
    pub inval: wire::Label,
}

// below both of these, what quitting deletes is not worth a question
const LOCAL_BYTES_NOTED: u64 = 50 * 1_000_000;
const LOCAL_FILES_NOTED: u64 = 1_000;
const LOCAL_MEASURE: std::time::Duration = std::time::Duration::from_millis(300);

// what quitting a joined session deletes with it, when that is worth saying: a walk that stops at `budget`
pub fn local_outputs(store: &std::path::Path, budget: std::time::Duration) -> Option<String> {
    let until = std::time::Instant::now() + budget;
    let (mut files, mut bytes, mut cut) = (0u64, 0u64, false);
    let mut dirs = vec![store.to_path_buf()];
    'walk: while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in entries.flatten() {
            if std::time::Instant::now() >= until {
                cut = true;
                break 'walk;
            }
            // never follows a link
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                dirs.push(e.path());
            } else {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files > LOCAL_FILES_NOTED || bytes > LOCAL_BYTES_NOTED).then(|| {
        format!(
            "quitting deletes the files kept only on this machine (target/, node_modules/ and the like): {}{files} files, {}",
            if cut { "over " } else { "" },
            dash::human_bytes(bytes)
        )
    })
}

pub fn quit_warning(s: &UiSnapshot) -> Option<String> {
    local_outputs(s.local_store.as_deref()?, LOCAL_MEASURE)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl UiSnapshot {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            project: None,
            mount: None,
            peers: Vec::new(),
            pairing: None,
            hosts: Vec::new(),
            stats: Stats::default(),
            notices: VecDeque::with_capacity(NOTICES_MAX),
            hints: Vec::new(),
            alerts: Vec::new(),
            root: None,
            listen: None,
            host_addr: None,
            mounted: false,
            discovering: false,
            io: Vec::new(),
            guest: GuestStats::default(),
            git: GitUi::Off,
            load: None,
            claim_by: None,
            paths: Vec::new(),
            retry_at_ms: None,
            exec_asks: Vec::new(),
            peer_asks: Vec::new(),
            remote: RemoteCounts::default(),
            fleet: crate::remote::fleet::Fleet::default(),
            detached: None,
            keep_relay: false,
            room: None,
            serves: None,
            accepted: None,
            starting: false,
            local_store: None,
        }
    }

    pub fn push_notice(&mut self, ts_ms: u64, n: Notice) {
        while self.notices.len() >= NOTICES_MAX {
            self.notices.pop_front();
        }
        self.notices.push_back((ts_ms, n));
    }

    pub fn alert(&mut self, text: String) {
        self.alerts.retain(|a| *a != text);
        if self.alerts.len() >= ALERTS_MAX {
            self.alerts.remove(0);
        }
        self.alerts.push(text);
    }

    pub fn hint(&mut self, h: &'static str) {
        if !self.hints.contains(&h) {
            self.hints.push(h);
        }
    }

    pub fn peer_io(&mut self, id: u64) -> &mut PeerIo {
        let i = match self.io.iter().position(|p| p.id == id) {
            Some(i) => i,
            None => {
                self.io.push(PeerIo {
                    id,
                    ..PeerIo::default()
                });
                self.io.len() - 1
            }
        };
        &mut self.io[i]
    }

    pub fn drop_peer(&mut self, id: u64) {
        self.peers.retain(|p| p.id != id);
        self.io.retain(|p| p.id != id);
        if self.pairing.as_ref().is_some_and(|p| p.peer == id) {
            self.pairing = None;
        }
    }
}

impl UiBus {
    // wake is bounded(1) so bursts of updates coalesce into one redraw
    pub fn new(role: Role) -> (Arc<Self>, Receiver<()>) {
        let (wake, rx) = bounded(1);
        (
            Arc::new(Self {
                snap: Mutex::new(UiSnapshot::new(role)),
                wake,
                role,
                feed: feed::FeedSlot::default(),
                ver: AtomicU64::new(0),
                fronts: Arc::new(AtomicUsize::new(0)),
                settler: std::sync::Mutex::default(),
            }),
            rx,
        )
    }
}

pub(crate) enum Action {
    None,
    Redraw,
    Cmd(UiCmd),
    // the view state already holds the open diff; this is the entry to compute it for
    Open(Box<Entry>),
    Quit,
}

// rows or lines one wheel notch moves
const WHEEL_ROWS: usize = 3;

fn open_selected(f: &mut FeedUi) -> Action {
    match f.open() {
        Some(e) => Action::Open(Box::new(e)),
        None => Action::None,
    }
}

fn diff_key(code: KeyCode, vs: &mut ViewState, repeat: bool) -> Option<Action> {
    let page = vs.feed.diff_page();
    let f = &mut vs.feed;
    match code {
        KeyCode::Esc if !repeat => {
            f.close_diff();
        }
        KeyCode::Up | KeyCode::Char('k') => f.scroll_diff(false, 1),
        KeyCode::Down | KeyCode::Char('j') => f.scroll_diff(true, 1),
        KeyCode::PageUp => f.scroll_diff(false, page),
        KeyCode::PageDown | KeyCode::Char(' ') => f.scroll_diff(true, page),
        KeyCode::Home => f.scroll_diff(false, usize::MAX),
        KeyCode::End => f.scroll_diff(true, usize::MAX),
        _ => return None,
    }
    Some(Action::Redraw)
}

// keys for the activity panel; None leaves the key to the rest of the screen
fn feed_key(k: KeyEvent, s: &UiSnapshot, vs: &mut ViewState, repeat: bool) -> Option<Action> {
    if vs.feed.diff.is_some() {
        return diff_key(k.code, vs, repeat);
    }
    let host = s.role == Role::Host;
    let page = vs.feed.page();
    let f = &mut vs.feed;
    let active = !host || f.focus == Focus::Activity;
    match k.code {
        KeyCode::Tab if host && !repeat => {
            f.focus = if active {
                Focus::Guests
            } else {
                Focus::Activity
            };
        }
        KeyCode::Up | KeyCode::Char('k') if active => f.step(false, 1),
        KeyCode::Down | KeyCode::Char('j') if active => f.step(true, 1),
        KeyCode::PageUp if active => f.step(false, page),
        KeyCode::PageDown if active => f.step(true, page),
        // the list runs newest first, so Home goes to the oldest row and End back to the newest
        KeyCode::Home if active => f.select(1),
        KeyCode::End if active => f.resume(),
        KeyCode::Enter if active && !repeat => return Some(open_selected(f)),
        KeyCode::Esc
            if !repeat && (f.anchor.is_some() || !f.follow || f.focus == Focus::Activity) =>
        {
            f.resume();
            f.focus = Focus::Guests;
        }
        _ => return None,
    }
    Some(Action::Redraw)
}

pub(crate) fn on_mouse(ev: MouseEvent, hits: &Hits, vs: &mut ViewState) -> Action {
    if !view::wants_mouse(vs) {
        return Action::None;
    }
    let down = match ev.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if vs.feed.diff.is_some() {
                return Action::None;
            }
            let Some(id) = hits.row_at(ev.column, ev.row) else {
                return Action::None;
            };
            vs.feed.focus = Focus::Activity;
            if vs.feed.anchor == Some(id) {
                return open_selected(&mut vs.feed);
            }
            vs.feed.select(id);
            return Action::Redraw;
        }
        MouseEventKind::ScrollDown => true,
        MouseEventKind::ScrollUp => false,
        _ => return Action::None,
    };
    if vs.feed.diff.is_some() {
        vs.feed.scroll_diff(down, WHEEL_ROWS);
    } else {
        vs.feed.scroll(down, WHEEL_ROWS);
    }
    Action::Redraw
}

pub(crate) fn on_key(k: KeyEvent, s: &UiSnapshot, vs: &mut ViewState) -> Action {
    if k.kind == KeyEventKind::Release {
        return Action::None;
    }
    let repeat = k.kind == KeyEventKind::Repeat;
    if k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char('c' | 'C')) {
        return if repeat { Action::None } else { Action::Quit };
    }
    if repeat && vs.confirm_revoke.is_some() {
        return Action::None;
    }
    if let Some(id) = vs.confirm_revoke.take() {
        return if matches!(k.code, KeyCode::Char('y' | 'Y')) {
            Action::Cmd(UiCmd::Revoke(id))
        } else {
            Action::Redraw
        };
    }
    if !repeat && let Some(a) = node_key(k.code, s, vs) {
        return a;
    }
    let len = match s.role {
        Role::Host => s.peers.len(),
        Role::Guest | Role::Peer => s.hosts.len(),
    };
    let prompt = view::guest_prompt(s).is_some();
    // the session's own pairing and code check take their answers once settled, like the node's cards
    let settled = view::front_card(s, vs).is_some_and(|c| settled_on(vs, c));
    if view::feed_live(s, vs)
        && let Some(a) = feed_key(k, s, vs, repeat)
    {
        return a;
    }
    match (s.role, k.code) {
        (_, KeyCode::Up | KeyCode::Char('k')) => {
            vs.sel = vs.sel.saturating_sub(1);
            Action::Redraw
        }
        (_, KeyCode::Down | KeyCode::Char('j')) => {
            if vs.sel + 1 < len {
                vs.sel += 1;
            }
            Action::Redraw
        }
        _ if repeat => Action::None,
        (_, KeyCode::Char('q' | 'Q')) => Action::Quit,
        (Role::Host, KeyCode::Char('a' | 'A' | 'v' | 'V' | 'r' | 'R' | 'd' | 'D'))
            if s.pairing.is_some() && !settled =>
        {
            Action::None
        }
        (Role::Host, KeyCode::Char('a' | 'A')) => s
            .pairing
            .as_ref()
            .map_or(Action::None, |p| Action::Cmd(UiCmd::Accept(p.peer, None))),
        (Role::Host, KeyCode::Char('v' | 'V')) => s
            .pairing
            .as_ref()
            .filter(|p| p.relay.is_some())
            .map_or(Action::None, |p| {
                Action::Cmd(UiCmd::Accept(p.peer, Some(Ceiling::Viewer)))
            }),
        (Role::Host, KeyCode::Char('r' | 'R')) => s
            .pairing
            .as_ref()
            .map_or(Action::None, |p| Action::Cmd(UiCmd::Reject(p.peer))),
        (Role::Host, KeyCode::Char('d' | 'D')) => s
            .pairing
            .as_ref()
            .filter(|p| p.relay.is_some())
            .map_or(Action::None, |p| Action::Cmd(UiCmd::Deny(p.peer))),
        // only a host with a lan front of its own can take the relay front up and down
        (Role::Host, KeyCode::Char('o' | 'O')) if s.listen.is_some() => {
            Action::Cmd(if s.online() {
                UiCmd::GoOffline
            } else {
                UiCmd::GoOnline
            })
        }
        (Role::Host, KeyCode::Char('x' | 'X')) => match s.peers.get(vs.sel) {
            Some(p) => {
                vs.confirm_revoke = Some(p.id);
                Action::Redraw
            }
            None => Action::None,
        },
        (Role::Guest, KeyCode::Char('y' | 'Y' | 'n' | 'N')) if prompt && !settled => Action::None,
        (Role::Guest, KeyCode::Char('y' | 'Y')) if prompt => Action::Cmd(UiCmd::Confirm(true)),
        (Role::Guest, KeyCode::Char('n' | 'N')) if prompt => Action::Cmd(UiCmd::Confirm(false)),
        (Role::Guest, KeyCode::Char('g' | 'G')) if s.git == GitUi::Held => {
            Action::Cmd(UiCmd::ReleaseGit)
        }
        (Role::Guest, KeyCode::Enter) if s.peers.is_empty() && vs.sel < s.hosts.len() => {
            Action::Cmd(UiCmd::Join(vs.sel))
        }
        _ => Action::None,
    }
}

// a card that has just come up or taken the place of another takes no answer yet, so a key meant for the
// one before cannot land on it
const CARD_SETTLE: Duration = Duration::from_millis(750);

// whether `card` is the one drawn on top in the last frame, long enough to take an answer
fn settled_on(vs: &ViewState, card: view::Card) -> bool {
    vs.node_card
        .is_some_and(|c| c.card == card && c.since.elapsed() >= CARD_SETTLE)
}

// the exec and code-compare cards of the peer node: `a`/`A`/`r`/`d`, and `a`/`v`/`r` or `a`/`e`/`r` for a
// machine that opened the session. a key answers the card drawn in the last frame or nothing
fn node_key(code: KeyCode, s: &UiSnapshot, vs: &ViewState) -> Option<Action> {
    let ask = view::node_ask(s, vs)?;
    let answers = matches!(
        code,
        KeyCode::Char('a' | 'A' | 'r' | 'R' | 'd' | 'D' | 'v' | 'V' | 'e' | 'E')
    );
    if answers {
        let card = match &ask {
            view::NodeAsk::Exec(p) => view::Card::Exec(p.id),
            view::NodeAsk::Peer(p) => view::Card::Peer(p.id),
        };
        if !settled_on(vs, card) {
            return Some(Action::None);
        }
    }
    let cmd = match (ask, code) {
        (view::NodeAsk::Exec(p), KeyCode::Char('a')) => UiCmd::Exec(p.id, Reply::Allow),
        // remembering needs the whole command seen
        (view::NodeAsk::Exec(p), KeyCode::Char('A')) if view::exec_whole(vs, p) => {
            UiCmd::Exec(p.id, Reply::AllowRemember)
        }
        (view::NodeAsk::Exec(_), KeyCode::Char('A')) => return Some(Action::None),
        (view::NodeAsk::Exec(p), KeyCode::Char('r' | 'R')) => UiCmd::Exec(p.id, Reply::Reject),
        (view::NodeAsk::Exec(p), KeyCode::Char('d' | 'D')) => {
            UiCmd::Exec(p.id, Reply::RejectForever)
        }
        (view::NodeAsk::Peer(p), KeyCode::Char('a' | 'A')) => UiCmd::Verify(p.id, Some(p.role)),
        (view::NodeAsk::Peer(p), KeyCode::Char('v' | 'V')) if !p.incoming => {
            UiCmd::Verify(p.id, Some(Ceiling::Viewer))
        }
        (view::NodeAsk::Peer(p), KeyCode::Char('e' | 'E')) if p.incoming => {
            UiCmd::Verify(p.id, Some(Ceiling::Editor))
        }
        (view::NodeAsk::Peer(p), KeyCode::Char('r' | 'R')) => UiCmd::Verify(p.id, None),
        _ => return None,
    };
    Some(Action::Cmd(cmd))
}

static FOCUS_REPORTING: AtomicBool = AtomicBool::new(false);
static PASTE_REPORTING: AtomicBool = AtomicBool::new(false);
static MOUSE_REPORTING: AtomicBool = AtomicBool::new(false);

// button presses and the wheel only, never motion; the SGR form keeps wide terminals addressable
struct MouseMode(bool);

impl Command for MouseMode {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str(if self.0 {
            "\x1b[?1000h\x1b[?1006h"
        } else {
            "\x1b[?1000l\x1b[?1006l"
        })
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

fn mouse_off() {
    if MOUSE_REPORTING.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), MouseMode(false));
    }
}

fn mouse_on() -> io::Result<()> {
    execute!(io::stdout(), MouseMode(true))?;
    MOUSE_REPORTING.store(true, Ordering::SeqCst);
    Ok(())
}

// capture is held only while the activity panel can be clicked, so codes and addresses elsewhere stay selectable
pub(crate) fn mouse_follow(on: &mut bool, want: bool) {
    if want == *on {
        return;
    }
    if want {
        *on = mouse_on().is_ok();
    } else {
        mouse_off();
        *on = false;
    }
}

fn focus_off() {
    if FOCUS_REPORTING.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), DisableFocusChange);
    }
}

fn paste_off() {
    if PASTE_REPORTING.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
    }
}

// pasted text then arrives as one Paste event instead of keys that could answer a prompt
pub(crate) fn paste_on() -> io::Result<()> {
    execute!(io::stdout(), EnableBracketedPaste)?;
    PASTE_REPORTING.store(true, Ordering::SeqCst);
    Ok(())
}

pub(crate) fn bell() {
    let mut out = io::stdout();
    let _ = out.write_all(b"\x07");
    let _ = out.flush();
}

pub(crate) fn frame_gap(focused: bool, urgent: bool) -> Duration {
    if focused || urgent {
        FRAME_MIN
    } else {
        UNFOCUSED_FRAME
    }
}

fn any_prompt(s: &UiSnapshot) -> bool {
    s.pairing.is_some()
        || view::guest_prompt(s).is_some()
        || !s.exec_asks.is_empty()
        || !s.peer_asks.is_empty()
}

pub(crate) fn prompt_appeared(old: &UiSnapshot, new: &UiSnapshot) -> bool {
    !any_prompt(old) && any_prompt(new)
}

// asks the terminal to report focus; the panic hook and Restore both turn it off again
pub(crate) fn focus_on() -> io::Result<()> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            focus_off();
            paste_off();
            mouse_off();
            prev(info);
        }));
    });
    execute!(io::stdout(), EnableFocusChange)?;
    FOCUS_REPORTING.store(true, Ordering::SeqCst);
    Ok(())
}

pub(crate) struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        focus_off();
        paste_off();
        mouse_off();
        let _ = execute!(io::stdout(), SetCursorStyle::DefaultUserShape);
        ratatui::restore();
    }
}

// the pre-shell compositor, kept as the reference the app shell's tests compare against
#[cfg(test)]
struct Screen {
    snap: UiSnapshot,
    vs: ViewState,
    shown: Buffer,
    from: Buffer,
    last: Option<Instant>,
    redraws: u64,
}

#[cfg(test)]
impl Screen {
    fn new(snap: UiSnapshot, depth: Depth, now: Instant) -> Self {
        Self {
            snap,
            vs: ViewState::new(depth, now),
            shown: Buffer::default(),
            from: Buffer::default(),
            last: None,
            redraws: 0,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.vs.deadline(&self.snap)
    }

    // copies the rows the panel will show, and only when the feed or the view moved
    fn sync_feed(&mut self, slot: &FeedSlot, area: Rect) {
        let Self { snap, vs, .. } = self;
        if !vs.feed.on {
            return;
        }
        let rows = view::feed_rows(snap, area);
        let ver = slot.version();
        if vs.feed.needs(rows, ver) {
            let win = slot.window(vs.feed.view, rows);
            vs.feed.set_rows(win, slot.len(), rows, ver);
        }
    }

    fn render<B: Backend>(
        &mut self,
        term: &mut Terminal<B>,
        now: Instant,
        wall_ms: u64,
    ) -> io::Result<()> {
        let Self {
            snap,
            vs,
            shown,
            from,
            ..
        } = self;
        vs.observe(snap, now, wall_ms);
        let len = match snap.role {
            Role::Host => snap.peers.len(),
            Role::Guest | Role::Peer => snap.hosts.len(),
        };
        vs.sel = vs.sel.min(len.saturating_sub(1));
        let mut hits = Hits::default();
        let frame = term
            .draw(|f| {
                let area = f.area();
                let scene = view::scene(snap, vs, area);
                if scene != vs.scene {
                    if shown.area == area {
                        std::mem::swap(from, shown);
                    } else {
                        *from = Buffer::empty(area);
                    }
                    vs.scene = scene;
                    vs.trans = Some(now);
                }
                hits = view::draw(f, snap, vs);
                if let Some(t0) = vs.trans {
                    let p = anim::progress(t0, now, anim::TRANSITION);
                    if p < 1.0 && from.area == area {
                        dither::blend_into(from, f.buffer_mut(), anim::smooth(p));
                    } else {
                        vs.trans = None;
                    }
                }
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        vs.feed.hits = hits;
        if shown.area == frame.buffer.area {
            for (d, s) in shown.content.iter_mut().zip(&frame.buffer.content) {
                d.clone_from(s);
            }
        } else {
            *shown = frame.buffer.clone();
        }
        self.last = Some(now);
        self.redraws += 1;
        Ok(())
    }
}

pub struct Ends<'a> {
    pub done: &'a Receiver<io::Result<()>>,
    pub signals: &'a Receiver<i32>,
    pub got_signal: Option<i32>,
}

pub(crate) fn forced() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "stopped before a clean shutdown finished",
    )
}

// first signal asks the session to quit cleanly, a second one stops waiting
pub(crate) fn on_signal(sig: i32, ends: &mut Ends<'_>, cmds: &Sender<UiCmd>) -> bool {
    let again = ends.got_signal.is_some();
    ends.got_signal = Some(sig);
    if again {
        return true;
    }
    let _ = cmds.send_timeout(UiCmd::Quit, CMD_TIMEOUT);
    false
}

fn failed_view(why: &str) -> DiffView {
    DiffView {
        label: "",
        added: 0,
        removed: 0,
        lines: Vec::new(),
        cut: None,
        unavailable: Some(why.to_owned()),
        detail: None,
    }
}

fn compute_diff(source: Option<&dyn DiffSource>, entry: &Entry) -> DiffView {
    let Some(source) = source else {
        return failed_view("no earlier version is kept for this session");
    };
    catch_unwind(AssertUnwindSafe(|| diff::render(&source.sides(entry))))
        .unwrap_or_else(|_| failed_view("the diff could not be computed"))
}

// one short-lived thread per open diff, and only one at a time; a newer open waits its turn and replaces an older waiting one
pub(crate) struct DiffWorker {
    tx: Sender<(u64, DiffView)>,
    pub(crate) rx: Receiver<(u64, DiffView)>,
    busy: bool,
    queued: Option<(u64, Entry)>,
}

impl DiffWorker {
    pub(crate) fn new() -> Self {
        let (tx, rx) = bounded(2);
        Self {
            tx,
            rx,
            busy: false,
            queued: None,
        }
    }

    pub(crate) fn start(&mut self, req: u64, entry: Entry, slot: &FeedSlot) {
        if self.busy {
            self.queued = Some((req, entry));
            return;
        }
        self.busy = true;
        let source = slot.source();
        let tx = self.tx.clone();
        let spawned = thread::Builder::new().name("proj-diff".into()).spawn({
            let tx = tx.clone();
            move || {
                let view = compute_diff(source.as_deref(), &entry);
                let _ = tx.send((req, view));
            }
        });
        if spawned.is_err() {
            let _ = tx.try_send((req, failed_view("could not start the diff")));
        }
    }

    // whether the screen changed
    pub(crate) fn finish(
        &mut self,
        vs: &mut ViewState,
        slot: &FeedSlot,
        req: u64,
        view: DiffView,
    ) -> bool {
        self.busy = false;
        let shown = vs.feed.finish(req, view);
        if let Some((next, entry)) = self.queued.take()
            && vs.feed.diff.as_ref().is_some_and(|d| d.req == next)
        {
            self.start(next, entry, slot);
        }
        shown
    }
}

// outer error: the terminal failed; inner: the worker's own result
pub fn run_interactive(
    bus: &UiBus,
    wake: &Receiver<()>,
    cmds: &Sender<UiCmd>,
    ends: &mut Ends<'_>,
) -> io::Result<io::Result<()>> {
    app::run(app::Launch::Session {
        bus,
        wake,
        cmds,
        ends,
        root: bus.read().root,
    })
}

pub(crate) fn escape_into(out: &mut String, v: &str) {
    for &b in v.as_bytes() {
        if b.is_ascii_graphic() && b != b'%' && b != b'=' {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}

pub fn unescape(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (
                b.get(i + 1).copied().and_then(hex),
                b.get(i + 2).copied().and_then(hex),
            )
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn rec(out: &mut String, kind: &str, fields: &[(&str, String)]) {
    out.push_str(kind);
    for (k, v) in fields {
        out.push(' ');
        out.push_str(k);
        out.push('=');
        escape_into(out, v);
    }
    out.push('\n');
}

fn role_word(r: Role) -> &'static str {
    match r {
        Role::Host => "host",
        Role::Guest => "guest",
        Role::Peer => "peer",
    }
}

fn state_fields(st: &ConnState, f: &mut Vec<(&'static str, String)>) {
    let word = match st {
        ConnState::Waiting => "waiting",
        ConnState::Discovering => "discovering",
        ConnState::Handshaking => "handshaking",
        ConnState::Pairing { .. } => "pairing",
        ConnState::Syncing { .. } => "syncing",
        ConnState::Live => "live",
        ConnState::Disconnected { .. } => "disconnected",
    };
    f.push(("state", word.into()));
    match st {
        ConnState::Pairing { sas } => f.push(("sas", view::sas_text(sas))),
        ConnState::Syncing { done, total } => {
            f.push(("done", done.to_string()));
            f.push(("total", total.to_string()));
        }
        ConnState::Disconnected { since_ms, reason } => {
            f.push(("since_ms", since_ms.to_string()));
            if let Some(r) = reason {
                f.push(("reason", r.clone()));
            }
        }
        _ => {}
    }
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn session_fields(s: &UiSnapshot) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("role", role_word(s.role).to_owned()),
        ("pid", std::process::id().to_string()),
        ("version", env!("CARGO_PKG_VERSION").to_owned()),
        ("detached", s.detached.is_some().to_string()),
    ];
    if let Some(log) = &s.detached {
        f.push(("log", path_str(log)));
    }
    if let Some(p) = &s.project {
        f.push(("project", p.as_str().to_owned()));
    }
    if let Some(r) = &s.root {
        f.push(("root", path_str(r)));
    }
    if let Some(a) = s.listen {
        f.push(("listen", a.to_string()));
    }
    if let Some(a) = &s.host_addr {
        f.push(("host", a.clone()));
    }
    if s.role == Role::Host {
        f.push(("online", s.online().to_string()));
    }
    if let Some(m) = &s.mount {
        f.push(("mount", path_str(m)));
        f.push(("mounted", s.mounted.to_string()));
    }
    if let Some(r) = &s.room {
        f.push(("room", r.clone()));
    }
    if let Some(p) = &s.serves {
        f.push(("serves", p.clone()));
    }
    if !s.guest.backend.is_empty() {
        f.push(("backend", s.guest.backend.to_owned()));
        f.push(("inval", s.guest.inval.to_owned()));
    }
    f
}

fn peer_fields(p: &PeerView, s: &UiSnapshot) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("id", p.id.to_string()),
        ("name", p.name.as_str().to_owned()),
        ("fpr", view::fpr_text(&p.fpr)),
    ];
    state_fields(&p.state, &mut f);
    f.push(("rtt_us", p.rtt_us.to_string()));
    if let Some(io) = s.io.iter().find(|x| x.id == p.id) {
        f.push(("tx", io.tx.to_string()));
        f.push(("rx", io.rx.to_string()));
        f.push(("pending", io.pending.to_string()));
    }
    f
}

fn pairing_fields(p: &PairPrompt) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("peer", p.peer.to_string()),
        ("name", p.name.as_str().to_owned()),
    ];
    if let Some(sas) = &p.sas {
        f.push(("sas", view::sas_text(sas)));
    }
    f.push(("expires_ms", p.expires_ms.to_string()));
    if let Some(r) = &p.relay {
        f.push(("fpr", view::fpr_text(&r.fpr)));
        f.push(("ask", r.kind.word().to_owned()));
        f.push(("role", ceiling_word(r.role).to_owned()));
        match &r.kind {
            AskKind::Approve => {}
            AskKind::Raise { from } => f.push(("from", ceiling_word(*from).to_owned())),
            AskKind::Vouch { by } => f.push(("by", by.as_str().to_owned())),
        }
    }
    f
}

fn exec_fields(p: &ExecPrompt) -> Vec<(&'static str, String)> {
    let (argv, shell) = match &p.cmd {
        ExecCmd::Argv(a) => (serde_json::to_string(a).unwrap_or_default(), "0"),
        ExecCmd::Shell(sh) => (sh.clone(), "1"),
    };
    let mut f = vec![
        ("id", p.id.to_string()),
        ("caller", p.caller.as_str().to_owned()),
        ("fpr", view::fpr_text(&p.fpr)),
        ("role", ceiling_word(p.role).to_owned()),
        ("argv", argv),
        ("shell", shell.to_owned()),
        ("cwd", p.cwd.clone()),
        ("pty", if p.pty { "1" } else { "0" }.to_owned()),
        ("stdin", if p.stdin { "1" } else { "0" }.to_owned()),
        ("env", p.env.join(",")),
        ("truncated", if p.truncated { "1" } else { "0" }.to_owned()),
    ];
    if !p.limits.is_empty() {
        f.push(("limits", p.limits.clone()));
    }
    f.push(("expires_ms", p.expires_ms.to_string()));
    f.push((
        "reply",
        format!("exec allow {0} [remember]|exec deny {0} [forever]", p.id),
    ));
    f
}

// a code compare with another machine, in the shape of a pairing record
fn peer_ask_fields(p: &PeerPrompt) -> Vec<(&'static str, String)> {
    vec![
        ("peer", p.id.to_string()),
        ("name", p.name.as_str().to_owned()),
        ("sas", view::sas_text(&p.sas)),
        ("expires_ms", p.expires_ms.to_string()),
        ("fpr", view::fpr_text(&p.fpr)),
        ("ask", "peer".to_owned()),
        ("role", ceiling_word(p.role).to_owned()),
        ("dir", if p.incoming { "in" } else { "out" }.to_owned()),
        ("machine", p.machine.clone()),
        ("os", p.os.clone()),
        ("arch", p.arch.clone()),
        ("ephemeral", p.ephemeral.to_string()),
        ("sandbox", p.sandbox.to_string()),
        ("project", p.project.clone()),
        ("unverified", p.unverified.to_string()),
        ("via", p.via.clone()),
        (
            "reply",
            format!("accept {0} [viewer|editor]|reject {0}|confirm yes|no", p.id),
        ),
    ]
}

fn remote_fields(r: &RemoteCounts) -> Vec<(&'static str, String)> {
    vec![
        ("jobs", r.jobs.to_string()),
        ("incoming", r.incoming.to_string()),
        ("outgoing", r.outgoing.to_string()),
    ]
}

// what a line client answers a prompt with
fn pairing_reply(s: &UiSnapshot, p: &PairPrompt) -> &'static str {
    match (s.role, &p.relay) {
        (Role::Host, Some(_)) => "accept [viewer|editor]|reject|deny",
        (Role::Host, None) => "accept|reject",
        (Role::Guest | Role::Peer, _) => "confirm yes|no",
    }
}

fn host_fields(i: usize, h: &FoundHost) -> Vec<(&'static str, String)> {
    vec![
        ("index", i.to_string()),
        ("label", h.label.as_str().to_owned()),
        ("addr", h.addr.to_string()),
        ("fpr", view::fpr_text(&h.fpr)),
        ("paired", h.paired.to_string()),
    ]
}

fn stats_fields(st: &Stats) -> Vec<(&'static str, String)> {
    vec![
        ("files", st.files.to_string()),
        ("cached_bytes", st.cached_bytes.to_string()),
        ("cache_cap", st.cache_cap.to_string()),
        ("fetches", st.fetches.to_string()),
        ("commits", st.commits.to_string()),
        ("merged", st.merged.to_string()),
        ("refused", st.refused.to_string()),
        ("tx", st.tx.to_string()),
        ("rx", st.rx.to_string()),
        ("inject_backlog", st.inject_backlog.to_string()),
        ("skew_ms", st.skew_ms.to_string()),
    ]
}

fn git_fields(g: &GitUi) -> Vec<(&'static str, String)> {
    let mut f = vec![("state", g.word().to_owned())];
    if let GitUi::Busy(holder) = g {
        f.push(("holder", holder.clone()));
    }
    f
}

fn notice_fields(ts: u64, n: &Notice) -> Vec<(&'static str, String)> {
    // a git claim notice carries the holder's name where other notices carry a path
    let who = if n.kind == NoticeKind::GitClaimed {
        "holder"
    } else {
        "path"
    };
    vec![
        ("ts", ts.to_string()),
        ("kind", view::notice_word(n.kind).to_owned()),
        (who, n.path.as_str().to_owned()),
    ]
}

// line format: `kind key=value ...`, values percent-escaped so every record is one whitespace-split line
pub fn report(s: &UiSnapshot) -> String {
    let mut out = String::with_capacity(1024);
    rec(&mut out, "session", &session_fields(s));
    for p in &s.peers {
        rec(&mut out, "peer", &peer_fields(p, s));
    }
    if let Some(p) = &s.pairing {
        rec(&mut out, "pairing", &pairing_fields(p));
    }
    for (i, h) in s.hosts.iter().enumerate() {
        rec(&mut out, "host", &host_fields(i, h));
    }
    rec(&mut out, "stats", &stats_fields(&s.stats));
    if s.role == Role::Guest {
        let g = &s.guest;
        rec(
            &mut out,
            "guest",
            &[
                ("hits", g.hits.to_string()),
                ("misses", g.misses.to_string()),
                ("inflight", g.inflight.to_string()),
                ("prefetch_done", g.prefetch_done.to_string()),
                ("prefetch_total", g.prefetch_total.to_string()),
                ("passthrough", g.passthrough.to_string()),
                ("ram_cap", g.ram_cap.to_string()),
                ("ram_bytes", g.ram_bytes.to_string()),
                ("ram_hits", g.ram_hits.to_string()),
                ("ram_misses", g.ram_misses.to_string()),
                ("ram_evictions", g.ram_evictions.to_string()),
            ],
        );
        if s.git != GitUi::Off {
            rec(&mut out, "gitclaim", &git_fields(&s.git));
        }
    }
    for p in &s.exec_asks {
        rec(&mut out, "exec_request", &exec_fields(p));
    }
    for p in &s.peer_asks {
        rec(&mut out, "verify", &peer_ask_fields(p));
    }
    if s.remote != RemoteCounts::default() {
        rec(&mut out, "remote", &remote_fields(&s.remote));
    }
    let skip = s.notices.len().saturating_sub(REPORT_NOTICES);
    for (ts, n) in s.notices.iter().skip(skip) {
        rec(&mut out, "notice", &notice_fields(*ts, n));
    }
    for h in &s.hints {
        rec(&mut out, "hint", &[("text", (*h).to_owned())]);
    }
    for a in &s.alerts {
        rec(&mut out, "hint", &[("text", a.clone())]);
    }
    out
}

const LIST_KINDS: [&str; 7] = [
    "peer",
    "host",
    "notice",
    "hint",
    "found",
    "exec_request",
    "verify",
];
const NUM_KEYS: [&str; 35] = [
    "jobs",
    "incoming",
    "outgoing",
    "id",
    "pid",
    "rtt_us",
    "tx",
    "rx",
    "pending",
    "files",
    "cached_bytes",
    "cache_cap",
    "fetches",
    "commits",
    "merged",
    "refused",
    "inject_backlog",
    "skew_ms",
    "ts",
    "done",
    "total",
    "since_ms",
    "expires_ms",
    "hits",
    "misses",
    "inflight",
    "prefetch_done",
    "prefetch_total",
    "index",
    "peer",
    "ram_cap",
    "ram_bytes",
    "ram_hits",
    "ram_misses",
    "ram_evictions",
];
const BOOL_KEYS: [&str; 6] = [
    "paired",
    "passthrough",
    "mounted",
    "online",
    "detached",
    "outdated",
];

pub fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c == '\u{7f}' || view::is_hidden_char(c) => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_val(out: &mut String, k: &str, v: &str) {
    let numeric = NUM_KEYS.contains(&k) && (v.parse::<u64>().is_ok() || v.parse::<i64>().is_ok());
    if numeric || (BOOL_KEYS.contains(&k) && (v == "true" || v == "false")) {
        out.push_str(v);
    } else {
        json_str(out, v);
    }
}

fn json_obj(out: &mut String, fields: &[(String, String)]) {
    out.push('{');
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_str(out, k);
        out.push(':');
        json_val(out, k, v);
    }
    out.push('}');
}

// converts a report into one json object: list kinds become arrays named with a trailing s
type Fields = Vec<(String, String)>;

fn record_fields(line: &str) -> Fields {
    line.split(' ')
        .skip(1)
        .filter_map(|t| t.split_once('='))
        .map(|(k, v)| (unescape(k), unescape(v)))
        .collect()
}

// a json array with one object for each record
pub fn records_json(text: &str) -> String {
    let mut out = String::from("[");
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_obj(&mut out, &record_fields(line));
    }
    out.push(']');
    out
}

pub fn report_json(text: &str) -> String {
    let mut singles: Vec<(String, Fields)> = Vec::new();
    let mut lists: Vec<(String, Vec<Fields>)> = Vec::new();
    for line in text.lines() {
        let Some(kind) = line.split(' ').next().filter(|k| !k.is_empty()) else {
            continue;
        };
        let fields = record_fields(line);
        if LIST_KINDS.contains(&kind) {
            let key = format!("{kind}s");
            match lists.iter_mut().find(|(k, _)| *k == key) {
                Some((_, v)) => v.push(fields),
                None => lists.push((key, vec![fields])),
            }
        } else {
            match singles.iter_mut().find(|(k, _)| k == kind) {
                Some((_, v)) => *v = fields,
                None => singles.push((kind.to_owned(), fields)),
            }
        }
    }
    let mut out = String::with_capacity(text.len() + 64);
    out.push('{');
    let mut first = true;
    for (k, f) in &singles {
        if !first {
            out.push(',');
        }
        first = false;
        json_str(&mut out, k);
        out.push(':');
        json_obj(&mut out, f);
    }
    for (k, items) in &lists {
        if !first {
            out.push(',');
        }
        first = false;
        json_str(&mut out, k);
        out.push_str(":[");
        for (i, f) in items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            json_obj(&mut out, f);
        }
        out.push(']');
    }
    out.push('}');
    out
}

#[derive(Default)]
struct Emitter {
    session: Vec<(&'static str, String)>,
    peers: Vec<(u64, String)>,
    pairing: Option<u64>,
    hosts: Vec<String>,
    last_notice: Option<(u64, Notice)>,
    stats: Option<(u64, u64, u64, u64)>,
    hints: Vec<&'static str>,
    alerts: Vec<String>,
    mounted: bool,
    git: GitUi,
    execs: Vec<u64>,
    peer_asks: Vec<u64>,
    remote: RemoteCounts,
}

impl Emitter {
    fn emit(&mut self, s: &UiSnapshot, out: &mut String) {
        let session = session_fields(s);
        if session != self.session {
            rec(out, "session", &session);
            self.session = session;
        }
        if s.mounted != self.mounted {
            let path = s.mount.as_deref().map(path_str).unwrap_or_default();
            rec(
                out,
                if s.mounted { "mounted" } else { "unmounted" },
                &[("path", path)],
            );
            self.mounted = s.mounted;
        }
        let mut seen = Vec::with_capacity(s.peers.len());
        for p in &s.peers {
            let mut f = vec![
                ("id", p.id.to_string()),
                ("name", p.name.as_str().to_owned()),
                ("fpr", view::fpr_text(&p.fpr)),
            ];
            state_fields(&p.state, &mut f);
            let mut key = String::new();
            rec(&mut key, "peer", &f);
            if !self.peers.iter().any(|(id, k)| *id == p.id && *k == key) {
                out.push_str(&key);
            }
            seen.push((p.id, key));
        }
        for (id, _) in self
            .peers
            .iter()
            .filter(|(id, _)| !seen.iter().any(|(x, _)| x == id))
        {
            rec(
                out,
                "peer",
                &[("id", id.to_string()), ("state", "gone".into())],
            );
        }
        self.peers = seen;
        if s.git != self.git {
            rec(out, "gitclaim", &git_fields(&s.git));
            self.git = s.git.clone();
        }
        let pairing = s.pairing.as_ref().map(|p| p.peer);
        if pairing != self.pairing {
            match &s.pairing {
                Some(p) => {
                    let mut f = pairing_fields(p);
                    f.push(("reply", pairing_reply(s, p).into()));
                    rec(out, "pairing", &f);
                }
                None => rec(out, "pairing", &[("state", "closed".into())]),
            }
            self.pairing = pairing;
        }
        for p in s.exec_asks.iter().filter(|p| !self.execs.contains(&p.id)) {
            rec(out, "exec_request", &exec_fields(p));
        }
        for id in self
            .execs
            .iter()
            .filter(|id| !s.exec_asks.iter().any(|p| p.id == **id))
        {
            rec(
                out,
                "exec_request",
                &[("id", id.to_string()), ("state", "closed".into())],
            );
        }
        self.execs = s.exec_asks.iter().map(|p| p.id).collect();
        for p in s
            .peer_asks
            .iter()
            .filter(|p| !self.peer_asks.contains(&p.id))
        {
            rec(out, "pairing", &peer_ask_fields(p));
        }
        for id in self
            .peer_asks
            .iter()
            .filter(|id| !s.peer_asks.iter().any(|p| p.id == **id))
        {
            rec(
                out,
                "pairing",
                &[
                    ("peer", id.to_string()),
                    ("ask", "peer".into()),
                    ("state", "closed".into()),
                ],
            );
        }
        self.peer_asks = s.peer_asks.iter().map(|p| p.id).collect();
        if s.remote != self.remote {
            rec(out, "remote", &remote_fields(&s.remote));
            self.remote = s.remote;
        }
        let mut hosts = Vec::with_capacity(s.hosts.len());
        for (i, h) in s.hosts.iter().enumerate() {
            let mut line = String::new();
            rec(&mut line, "found", &host_fields(i, h));
            if !self.hosts.contains(&line) {
                out.push_str(&line);
            }
            hosts.push(line);
        }
        self.hosts = hosts;
        let start = match &self.last_notice {
            Some(last) => s
                .notices
                .iter()
                .rposition(|x| x == last)
                .map_or(0, |i| i + 1),
            None => 0,
        };
        for (ts, n) in s.notices.iter().skip(start) {
            rec(out, "notice", &notice_fields(*ts, n));
        }
        if let Some(last) = s.notices.back() {
            self.last_notice = Some(last.clone());
        }
        let st = (
            s.stats.files,
            s.stats.commits,
            s.stats.merged,
            s.stats.refused,
        );
        if self.stats != Some(st) {
            rec(out, "stats", &stats_fields(&s.stats));
            self.stats = Some(st);
        }
        for h in &s.hints {
            if !self.hints.contains(h) {
                rec(out, "hint", &[("text", (*h).to_owned())]);
                self.hints.push(*h);
            }
        }
        for a in &s.alerts {
            if !self.alerts.contains(a) {
                rec(out, "hint", &[("text", a.clone())]);
            }
        }
        self.alerts.clone_from(&s.alerts);
    }
}

enum Line {
    Ui(UiCmd),
    Status,
    Help,
}

const HELP: &str = "commands: accept [ID] [viewer|editor] | reject [ID] | deny [ID] | confirm yes|no | exec allow N [remember] | exec deny N [forever] | join N | revoke ID | release | online | offline | status | quit";

fn parse_line(line: &str, s: &UiSnapshot) -> Result<Option<Line>, String> {
    let mut it = line.split_whitespace();
    let Some(cmd) = it.next() else {
        return Ok(None);
    };
    let arg = it.next();
    let num = |what: &str| -> Result<u64, String> {
        arg.and_then(|a| a.parse::<u64>().ok())
            .ok_or_else(|| format!("{cmd} needs a numeric {what}"))
    };
    let pairing_peer = || -> Result<u64, String> {
        match arg {
            Some(_) => num("peer id"),
            None => s
                .pairing
                .as_ref()
                .map(|p| p.peer)
                .or_else(|| s.peer_asks.first().map(|p| p.id))
                .ok_or_else(|| "no pairing request is pending".to_owned()),
        }
    };
    let peer_ask = |id: u64| s.peer_asks.iter().find(|p| p.id == id);
    // a confirm answers this session's own code compare first, then the oldest one with another machine
    let confirm = |yes: bool| match s.peer_asks.first() {
        Some(p) if view::guest_prompt(s).is_none() => {
            Line::Ui(UiCmd::Verify(p.id, yes.then_some(p.role)))
        }
        _ => Line::Ui(UiCmd::Confirm(yes)),
    };
    let out = match cmd.to_ascii_lowercase().as_str() {
        "accept" => {
            let (id, role) = accept_args(line, s)?;
            match peer_ask(id) {
                Some(p) => Line::Ui(UiCmd::Verify(id, Some(role.unwrap_or(p.role)))),
                None => Line::Ui(UiCmd::Accept(id, role)),
            }
        }
        "reject" => {
            let id = pairing_peer()?;
            match peer_ask(id) {
                Some(_) => Line::Ui(UiCmd::Verify(id, None)),
                None => Line::Ui(UiCmd::Reject(id)),
            }
        }
        "deny" => Line::Ui(UiCmd::Deny(pairing_peer()?)),
        "confirm" => match arg.map(str::to_ascii_lowercase).as_deref() {
            Some("yes" | "y") => confirm(true),
            Some("no" | "n") => confirm(false),
            _ => return Err("confirm needs yes or no".into()),
        },
        "yes" => confirm(true),
        "no" => confirm(false),
        "exec" => exec_args(line, s)?,
        "join" => {
            let n = usize::try_from(num("host index")?)
                .map_err(|_| "host index out of range".to_owned())?;
            if n >= s.hosts.len() {
                return Err(format!("no host with index {n}"));
            }
            Line::Ui(UiCmd::Join(n))
        }
        "revoke" => Line::Ui(UiCmd::Revoke(num("peer id")?)),
        "release" => match &s.git {
            GitUi::Held => Line::Ui(UiCmd::ReleaseGit),
            GitUi::Off => return Err("this session has no git claim".into()),
            GitUi::Free | GitUi::Busy(_) => {
                return Err("this session does not hold the git claim".into());
            }
        },
        "online" if s.role == Role::Host => Line::Ui(UiCmd::GoOnline),
        "offline" if s.role == Role::Host => Line::Ui(UiCmd::GoOffline),
        "online" | "offline" => return Err(format!("{cmd} is a host command")),
        "quit" | "exit" => Line::Ui(UiCmd::Quit),
        "status" => Line::Status,
        "help" => Line::Help,
        other => return Err(format!("unknown command '{other}'")),
    };
    Ok(Some(out))
}

// `accept [ID] [viewer|editor]`, in either order; a role only answers a relay approval
fn accept_args(line: &str, s: &UiSnapshot) -> Result<(u64, Option<Ceiling>), String> {
    let (mut id, mut role) = (None, None);
    for a in line.split_whitespace().skip(1) {
        if let Ok(n) = a.parse::<u64>() {
            if id.replace(n).is_some() {
                return Err("accept takes one peer id".into());
            }
            continue;
        }
        let c = crate::crypto::approvals::parse_ceiling(&a.to_ascii_lowercase())
            .ok_or_else(|| format!("accept takes a peer id and viewer or editor, not '{a}'"))?;
        if role.replace(c).is_some() {
            return Err("accept takes one role".into());
        }
    }
    let pending = s.pairing.as_ref();
    let id = match id {
        Some(n) => n,
        None => pending
            .map(|p| p.peer)
            .or_else(|| s.peer_asks.first().map(|p| p.id))
            .ok_or_else(|| "no pairing request is pending".to_owned())?,
    };
    if role.is_some() && pending.is_some_and(|p| p.peer == id && p.relay.is_none()) {
        return Err("a lan pairing takes no role".into());
    }
    Ok((id, role))
}

// `exec allow N [remember]` and `exec deny N [forever]`
fn exec_args(line: &str, s: &UiSnapshot) -> Result<Line, String> {
    let words: Vec<String> = line
        .split_whitespace()
        .skip(1)
        .map(str::to_ascii_lowercase)
        .collect();
    let usage = || "exec takes allow N [remember] or deny N [forever]".to_owned();
    let (verb, id, extra) = match words.as_slice() {
        [v, n] => (v.as_str(), n, None),
        [v, n, e] => (v.as_str(), n, Some(e.as_str())),
        _ => return Err(usage()),
    };
    let id: u64 = id.parse().map_err(|_| usage())?;
    if !s.exec_asks.iter().any(|p| p.id == id) {
        return Err(format!("no exec request {id} is waiting"));
    }
    let reply = match (verb, extra) {
        ("allow", None) => Reply::Allow,
        ("allow", Some("remember")) => Reply::AllowRemember,
        ("deny", None) => Reply::Reject,
        ("deny", Some("forever")) => Reply::RejectForever,
        _ => return Err(usage()),
    };
    Ok(Line::Ui(UiCmd::Exec(id, reply)))
}

// a reader that went away ends the printing, never the session. any other failure passes, and a detached
// session's log is written to whatever happens
struct Lines<'a> {
    to: Option<&'a mut dyn Write>,
    log: bool,
}

impl Lines<'_> {
    fn print(&mut self, out: &str) {
        if out.is_empty() {
            return;
        }
        if let Some(w) = &mut self.to
            && let Err(e) = w.write_all(out.as_bytes()).and_then(|()| w.flush())
            && !self.log
            && e.kind() == io::ErrorKind::BrokenPipe
        {
            self.to = None;
        }
    }
}

// said once, on the way out; the session quits as before
fn warn_outputs(out: &mut String, s: &UiSnapshot) {
    let Some(text) = quit_warning(s) else { return };
    let mount = s.mount.as_ref().map(|m| m.display().to_string());
    rec(
        out,
        "notice",
        &[
            ("ts", now_ms().to_string()),
            ("kind", "local_outputs".into()),
            ("path", mount.unwrap_or_default()),
            ("text", text),
        ],
    );
}

const ENDS_WITH_COMMAND: &str = "this session ends with this command";
const DETACH_KEEPS_IT: &str =
    "this session ends with this command; `proj host --detach` keeps it running";

// line-oriented status on stdout and commands on stdin, for scripts, agents and ci
pub fn run_headless(
    bus: &UiBus,
    wake: &Receiver<()>,
    cmds: &Sender<UiCmd>,
    ends: &mut Ends<'_>,
) -> io::Result<()> {
    let (ltx, lrx) = bounded::<String>(16);
    thread::Builder::new()
        .name("proj-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut line = String::new();
            loop {
                line.clear();
                match stdin.lock().take(LINE_MAX).read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if ltx.send(line.trim().to_owned()).is_err() {
                            return;
                        }
                    }
                }
            }
        })?;
    headless(bus, wake, cmds, ends, &lrx, &mut io::stdout())
}

fn headless(
    bus: &UiBus,
    wake: &Receiver<()>,
    cmds: &Sender<UiCmd>,
    ends: &mut Ends<'_>,
    lrx: &Receiver<String>,
    to: &mut dyn Write,
) -> io::Result<()> {
    let done = ends.done;
    let signals = ends.signals;
    let mut sig_open = true;
    let mut to = Lines {
        to: Some(to),
        log: bus.read().detached.is_some(),
    };
    let mut lines_open = true;
    // while input is open a user or script can answer prompts; afterwards nobody can
    let mut front = Some(bus.front());
    let mut em = Emitter::default();
    let mut out = String::with_capacity(4096);
    let first = bus.read();
    let detached = first.detached.is_some();
    em.emit(&first, &mut out);
    if !detached {
        let text = match first.role {
            Role::Host => DETACH_KEEPS_IT,
            Role::Guest | Role::Peer => ENDS_WITH_COMMAND,
        };
        rec(
            &mut out,
            "lifetime",
            &[("ends", "command".into()), ("text", text.into())],
        );
    }
    to.print(&out);
    loop {
        out.clear();
        let lines = if lines_open { lrx.clone() } else { never() };
        let sigs = if sig_open { signals.clone() } else { never() };
        select! {
            recv(sigs) -> s => match s {
                Ok(sig) => {
                    // nobody asked a detached host to stop, so it keeps its relay project for next time
                    if detached {
                        bus.update(|s| s.keep_relay = true);
                    }
                    warn_outputs(&mut out, &bus.read());
                    let force = on_signal(sig, ends, cmds);
                    rec(&mut out, "signal", &[("number", sig.to_string()), ("action", if force { "exit" } else { "quit" }.into())]);
                    if force {
                        to.print(&out);
                        return Err(forced());
                    }
                }
                Err(_) => sig_open = false,
            },
            recv(wake) -> _ => em.emit(&bus.read(), &mut out),
            recv(lines) -> l => match l {
                Ok(l) => {
                    let snap = bus.read();
                    match parse_line(&l, &snap) {
                        Ok(None) => {}
                        Ok(Some(Line::Ui(c))) => {
                            if matches!(c, UiCmd::Quit) {
                                warn_outputs(&mut out, &snap);
                            }
                            if cmds.send_timeout(c, CMD_TIMEOUT).is_err() {
                                rec(&mut out, "error", &[("text", "the session is not accepting commands".into())]);
                            }
                        }
                        Ok(Some(Line::Status)) => out.push_str(&report(&snap)),
                        Ok(Some(Line::Help)) => rec(&mut out, "help", &[("text", HELP.into())]),
                        Err(e) => rec(&mut out, "error", &[("text", e)]),
                    }
                }
                Err(_) => {
                    lines_open = false;
                    drop(front.take());
                }
            },
            recv(done) -> r => {
                em.emit(&bus.read(), &mut out);
                to.print(&out);
                return r.unwrap_or(Ok(()));
            }
        }
        to.print(&out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{NoticeKind, RelPath};
    use ratatui::backend::TestBackend;

    fn sample() -> UiSnapshot {
        let mut s = UiSnapshot::new(Role::Host);
        s.project = Some(Name::new("my proj").unwrap());
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        s.peers.push(PeerView {
            id: 7,
            name: Name::new("vm=1 \x1b").unwrap(),
            fpr: [0x12; 8],
            state: ConnState::Live,
            rtt_us: 250,
        });
        s.peer_io(7).tx = 99;
        s.push_notice(
            1,
            Notice {
                kind: NoticeKind::Merged,
                path: RelPath::new("a b/c%d").unwrap(),
            },
        );
        s
    }

    struct Closed(usize);

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.0 += 1;
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn local_files(tag: &str, n: u32) -> PathBuf {
        let d = std::env::temp_dir().join(format!("proj-local-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("target")).unwrap();
        for i in 0..n {
            std::fs::write(d.join(format!("target/{i}")), b"x").unwrap();
        }
        d
    }

    #[test]
    fn only_local_outputs_worth_naming_warn_and_the_line_protocol_still_quits() {
        let long = Duration::from_secs(30);
        let few = local_files("few", 3);
        assert_eq!(local_outputs(&few, long), None);
        let many = local_files("many", 1_001);
        let said = local_outputs(&many, long).unwrap();
        assert!(said.contains("1001 files"), "{said}");

        let (bus, wake) = UiBus::new(Role::Guest);
        bus.update(|s| s.local_store = Some(many.clone()));
        let mut out = Vec::new();
        ended_by_signal(&bus, &wake, &mut out);
        let text = String::from_utf8(out).unwrap();
        let notice = text
            .lines()
            .find(|l| l.starts_with("notice ") && l.contains("kind=local_outputs"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(unescape(notice).contains("target/"), "{notice}");
        let _ = std::fs::remove_dir_all(&few);
        let _ = std::fs::remove_dir_all(&many);
    }

    // fails its first write with `first`, then takes the rest
    struct Flaky {
        first: Option<io::ErrorKind>,
        got: Vec<u8>,
    }

    impl Write for Flaky {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.first.take() {
                return Err(kind.into());
            }
            self.got.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn output_is_given_up_only_on_a_broken_pipe_and_never_for_a_log() {
        use io::ErrorKind::{BrokenPipe, StorageFull};
        for (kind, log, after) in [
            (StorageFull, false, "two\n"),
            (BrokenPipe, false, ""),
            (BrokenPipe, true, "two\n"),
        ] {
            let mut w = Flaky {
                first: Some(kind),
                got: Vec::new(),
            };
            let mut lines = Lines {
                to: Some(&mut w),
                log,
            };
            lines.print("one\n");
            lines.print("two\n");
            assert_eq!(String::from_utf8_lossy(&w.got), after, "{kind:?} {log}");
        }
    }

    // runs the line protocol into `to`, sends a sigterm and lets the session end once it was asked to
    fn ended_by_signal(bus: &Arc<UiBus>, wake: &Receiver<()>, to: &mut dyn Write) {
        let (cmds, got) = bounded(4);
        let (done_tx, done) = bounded(1);
        let (sig_tx, signals) = bounded(1);
        let (_lines, lines) = bounded::<String>(1);
        let b = bus.clone();
        let session = thread::spawn(move || {
            b.update(|s| s.stats.files = 7);
            sig_tx.send(crate::sys::sig::TERM).unwrap();
            let c = got.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(matches!(c, UiCmd::Quit), "{c:?}");
            done_tx.send(Ok(())).unwrap();
        });
        let mut ends = Ends {
            done: &done,
            signals: &signals,
            got_signal: None,
        };
        headless(bus, wake, &cmds, &mut ends, &lines, to).unwrap();
        assert_eq!(ends.got_signal, Some(crate::sys::sig::TERM));
        session.join().unwrap();
    }

    #[test]
    fn a_closed_output_stops_the_printing_and_a_signal_still_ends_the_session() {
        let (bus, wake) = UiBus::new(Role::Host);
        let mut to = Closed(0);
        ended_by_signal(&bus, &wake, &mut to);
        assert_eq!(to.0, 1, "nothing is written after the first failure");
        assert!(!bus.read().keep_relay);
    }

    #[test]
    fn only_a_detached_session_keeps_its_relay_project_on_a_signal() {
        let (bus, wake) = UiBus::new(Role::Host);
        bus.update(|s| s.detached = Some(PathBuf::from("/s/host.log")));
        let mut to = Vec::new();
        ended_by_signal(&bus, &wake, &mut to);
        assert!(bus.read().keep_relay);
        let text = String::from_utf8(to).unwrap();
        assert!(
            text.contains(" detached=true log=/s/host.log") && !text.contains("lifetime "),
            "{text}"
        );
    }

    #[test]
    fn a_session_tied_to_its_command_says_so_and_names_detach_to_a_host() {
        for (role, detach) in [(Role::Host, true), (Role::Guest, false)] {
            let (bus, wake) = UiBus::new(role);
            let mut to = Vec::new();
            ended_by_signal(&bus, &wake, &mut to);
            let text = String::from_utf8(to).unwrap();
            let line = text
                .lines()
                .find(|l| l.starts_with("lifetime "))
                .unwrap_or_else(|| panic!("{text}"));
            assert!(line.contains("ends=command"), "{line}");
            assert_eq!(unescape(line).contains("--detach"), detach, "{line}");
        }
    }

    #[test]
    fn the_session_record_says_whether_it_is_detached_and_which_version_runs() {
        let mut s = sample();
        let line = report(&s).lines().next().unwrap().to_owned();
        let version = format!(" version={} detached=false ", env!("CARGO_PKG_VERSION"));
        assert!(line.contains(&version) && !line.contains(" log="), "{line}");
        s.detached = Some(PathBuf::from("/s/a b/host.log"));
        let text = report(&s);
        assert!(
            text.contains("detached=true log=/s/a%20b/host.log "),
            "{text}"
        );
        assert!(report_json(&text).contains("\"detached\":true,\"log\":\"/s/a b/host.log\""));
    }

    #[test]
    fn a_host_goes_online_and_offline_by_key_and_by_command() {
        let mut s = sample();
        let mut vs = feed_vs();
        let o = KeyCode::Char('o');
        assert!(matches!(
            on_key(press(o), &s, &mut vs),
            Action::Cmd(UiCmd::GoOnline)
        ));
        assert!(matches!(
            parse_line("online", &s),
            Ok(Some(Line::Ui(UiCmd::GoOnline)))
        ));
        s.host_addr = Some("proj.sh/web".into());
        assert!(s.online());
        assert!(matches!(
            on_key(press(o), &s, &mut vs),
            Action::Cmd(UiCmd::GoOffline)
        ));
        assert!(matches!(
            parse_line("offline", &s),
            Ok(Some(Line::Ui(UiCmd::GoOffline)))
        ));
        s.listen = None;
        assert!(
            matches!(on_key(press(o), &s, &mut vs), Action::None),
            "a host with no lan front of its own has nothing to take offline"
        );
        let guest = UiSnapshot::new(Role::Guest);
        assert!(!guest.online());
        assert!(parse_line("online", &guest).is_err());
        assert!(HELP.contains("online | offline"));
    }

    #[test]
    fn the_host_session_line_carries_online_as_a_boolean() {
        let mut s = sample();
        let off = report(&s);
        assert!(
            off.lines().next().unwrap().ends_with(" online=false"),
            "{off}"
        );
        assert!(report_json(&off).contains("\"online\":false"));
        s.host_addr = Some("proj.sh/web".into());
        let on = report(&s);
        let line = on.lines().next().unwrap();
        assert!(line.contains(" host=proj.sh/web online=true"), "{line}");
        assert!(report_json(&on).contains("\"host\":\"proj.sh/web\",\"online\":true"));
        let guest = report(&UiSnapshot::new(Role::Guest));
        assert!(!guest.contains("online="), "{guest}");
    }

    #[test]
    fn report_lines_round_trip_through_escaping() {
        let text = report(&sample());
        for line in text.lines() {
            assert!(
                line.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
                "{line}"
            );
            for tok in line.split(' ').skip(1) {
                assert_eq!(tok.matches('=').count(), 1, "{tok}");
            }
        }
        assert!(text.contains("name=vm%3D1%20%1B"));
        assert!(text.contains("path=a%20b/c%25d"));
        assert_eq!(unescape("a%20b/c%25d%zz%"), "a b/c%d%zz%");
    }

    #[test]
    fn the_session_line_names_the_backend_and_how_changes_reach_the_kernel_last() {
        let mut s = UiSnapshot::new(Role::Guest);
        s.mount = Some(PathBuf::from("/m"));
        s.mounted = true;
        let bare = report(&s);
        let first = bare.lines().next().unwrap();
        assert!(first.starts_with("session role=guest") && !first.contains("backend="));
        s.guest.backend = "fskit";
        s.guest.inval = "injected";
        let text = report(&s);
        let line = text.lines().next().unwrap();
        assert!(
            line.ends_with(" mounted=true backend=fskit inval=injected"),
            "{line}"
        );
        let j = report_json(&text);
        assert!(j.contains("\"backend\":\"fskit\",\"inval\":\"injected\""));
    }

    #[test]
    fn report_json_types_and_escapes() {
        let j = report_json(&report(&sample()));
        assert!(j.starts_with("{\"session\":{\"role\":\"host\""));
        assert!(j.contains(
            "\"peers\":[{\"id\":7,\"name\":\"vm=1 \\u001b\",\"fpr\":\"1212121212121212\""
        ));
        assert!(j.contains("\"tx\":99"));
        assert!(j.contains("\"notices\":[{\"ts\":1,\"kind\":\"merged\",\"path\":\"a b/c%d\"}]"));
        assert!(j.ends_with('}'));
    }

    #[test]
    fn the_guest_line_appends_ram_stats_after_the_older_fields() {
        let mut s = UiSnapshot::new(Role::Guest);
        s.guest.hits = 3;
        s.guest.passthrough = true;
        s.guest.ram_cap = 8 << 30;
        s.guest.ram_bytes = 4096;
        s.guest.ram_hits = 90;
        s.guest.ram_misses = 10;
        s.guest.ram_evictions = 2;
        let text = report(&s);
        let line = text.lines().find(|l| l.starts_with("guest ")).unwrap();
        assert!(
            line.contains(" passthrough=true ram_cap=8589934592 ram_bytes=4096 "),
            "{line}"
        );
        assert!(
            line.ends_with(" ram_hits=90 ram_misses=10 ram_evictions=2"),
            "{line}"
        );
        assert!(line.starts_with("guest hits=3 misses=0 inflight=0 prefetch_done=0"));
        let j = report_json(&text);
        assert!(
            j.contains("\"ram_hits\":90,\"ram_misses\":10,\"ram_evictions\":2"),
            "{j}"
        );
        let off = report(&UiSnapshot::new(Role::Guest));
        assert!(off.contains("ram_cap=0 ram_bytes=0 ram_hits=0 ram_misses=0 ram_evictions=0"));
    }

    #[test]
    fn notices_are_capped_and_emitted_once() {
        let mut s = sample();
        for i in 0..(NOTICES_MAX as u64 + 5) {
            s.push_notice(
                i + 10,
                Notice {
                    kind: NoticeKind::Refused,
                    path: RelPath::new("x").unwrap(),
                },
            );
        }
        assert_eq!(s.notices.len(), NOTICES_MAX);
        let mut em = Emitter::default();
        let mut out = String::new();
        em.emit(&s, &mut out);
        assert_eq!(
            out.lines().filter(|l| l.starts_with("notice ")).count(),
            NOTICES_MAX
        );
        out.clear();
        em.emit(&s, &mut out);
        assert!(out.is_empty(), "{out}");
        s.push_notice(
            10_000,
            Notice {
                kind: NoticeKind::Merged,
                path: RelPath::new("y").unwrap(),
            },
        );
        s.peers[0].state = ConnState::Disconnected {
            since_ms: 3,
            reason: None,
        };
        em.emit(&s, &mut out);
        assert_eq!(out.lines().filter(|l| l.starts_with("notice ")).count(), 1);
        assert!(out.contains("state=disconnected since_ms=3"));
        assert!(!out.contains("reason="), "{out}");
    }

    #[test]
    fn a_git_claim_notice_is_reported_with_its_holder() {
        let mut s = sample();
        s.push_notice(
            7,
            Notice {
                kind: NoticeKind::GitClaimed,
                path: RelPath::new("alice").unwrap(),
            },
        );
        let text = report(&s);
        let line = text
            .lines()
            .find(|l| l.starts_with("notice ") && l.contains("holder="))
            .unwrap_or_else(|| panic!("no holder line in {text}"));
        assert!(line.contains("holder=alice"), "{line}");
        assert!(!line.contains("path="), "{line}");
    }

    #[test]
    fn a_disconnect_reason_is_reported_only_when_there_is_one() {
        let mut s = sample();
        s.peers[0].state = ConnState::Disconnected {
            since_ms: 3,
            reason: Some("host closed the connection".into()),
        };
        let text = report(&s);
        assert!(
            text.contains("state=disconnected since_ms=3 reason=host%20closed%20the%20connection"),
            "{text}"
        );
        let j = report_json(&text);
        assert!(
            j.contains("\"since_ms\":3,\"reason\":\"host closed the connection\""),
            "{j}"
        );
        s.peers[0].state = ConnState::Disconnected {
            since_ms: 3,
            reason: None,
        };
        assert!(!report(&s).contains("reason="));
    }

    // drives the screen the way the interactive loop does: render only when a deadline comes due
    fn run_until(
        sc: &mut Screen,
        term: &mut Terminal<TestBackend>,
        t0: Instant,
        until: Instant,
    ) -> u64 {
        let before = sc.redraws;
        while let Some(d) = sc.deadline().filter(|d| *d <= until) {
            let wall = 1_000_000 + d.saturating_duration_since(t0).as_millis() as u64;
            sc.render(term, d, wall).unwrap();
        }
        sc.redraws - before
    }

    #[test]
    fn steady_live_host_never_redraws_but_waiting_spins_at_10fps() {
        let t0 = Instant::now();
        let mut s = sample();
        s.notices.clear();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut sc = Screen::new(s, Depth::True, t0);
        sc.render(&mut term, t0, 1_000_000).unwrap();
        assert!(sc.vs.trans.is_some(), "the first frame dissolves in");
        let settle = run_until(&mut sc, &mut term, t0, t0 + Duration::from_secs(3));
        assert!(settle >= 10, "intro and pulse should animate, got {settle}");
        assert_eq!(sc.deadline(), None);
        let idle = run_until(&mut sc, &mut term, t0, t0 + Duration::from_secs(13));
        assert_eq!(idle, 0);
        sc.snap.peers.clear();
        let t1 = t0 + Duration::from_secs(13);
        sc.render(&mut term, t1, 1_013_000).unwrap();
        let spins = run_until(&mut sc, &mut term, t0, t1 + Duration::from_secs(10));
        assert!((95..=105).contains(&spins), "{spins}");
    }

    #[test]
    fn pairing_modal_dissolves_in_and_settles_on_the_plain_frame() {
        let t0 = Instant::now();
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut sc = Screen::new(sample(), Depth::True, t0);
        sc.render(&mut term, t0, 1_000_000).unwrap();
        run_until(&mut sc, &mut term, t0, t0 + Duration::from_secs(3));
        let before = sc.shown.clone();
        sc.snap.pairing = Some(PairPrompt {
            peer: 7,
            name: Name::new("g").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms: 1_100_000,
            relay: None,
        });
        let t1 = t0 + Duration::from_secs(4);
        sc.render(&mut term, t1, 1_004_000).unwrap();
        assert_eq!(sc.shown, before, "t=0 of the dissolve is the old frame");
        let mid = t1 + anim::TRANSITION / 2;
        sc.render(&mut term, mid, 1_004_180).unwrap();
        let halfway = sc.shown.clone();
        assert_ne!(halfway, before);
        let end = t1 + anim::TRANSITION + Duration::from_millis(1);
        sc.render(&mut term, end, 1_004_400).unwrap();
        assert_eq!(sc.vs.trans, None);
        let mut plain = Terminal::new(TestBackend::new(100, 30)).unwrap();
        plain
            .draw(|f| {
                view::draw(f, &sc.snap, &sc.vs);
            })
            .unwrap();
        assert_eq!(&sc.shown, plain.backend().buffer());
        // truecolor cross-fades blend each cell's colour, so halfway cells match neither end
        let between = halfway
            .content
            .iter()
            .zip(&before.content)
            .zip(&sc.shown.content)
            .filter(|((m, b), e)| m != b && m != e)
            .count();
        assert!(between > 20, "{between}");
        assert!(
            sc.deadline().is_some(),
            "the pairing countdown keeps ticking"
        );
    }

    #[test]
    fn headless_commands_parse_and_validate() {
        let mut s = sample();
        assert!(parse_line("accept", &s).is_err());
        s.pairing = Some(PairPrompt {
            peer: 4,
            name: Name::new("g").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms: 0,
            relay: None,
        });
        assert!(matches!(
            parse_line("accept", &s),
            Ok(Some(Line::Ui(UiCmd::Accept(4, None))))
        ));
        assert!(matches!(
            parse_line("reject 9", &s),
            Ok(Some(Line::Ui(UiCmd::Reject(9))))
        ));
        assert!(matches!(
            parse_line("confirm yes", &s),
            Ok(Some(Line::Ui(UiCmd::Confirm(true))))
        ));
        assert!(parse_line("join 0", &s).is_err());
        assert!(parse_line("revoke x", &s).is_err());
        assert!(parse_line("frobnicate", &s).is_err());
        assert!(matches!(parse_line("   ", &s), Ok(None)));
    }

    fn relay_prompt(peer: u64, kind: AskKind, sas: Option<[u8; 8]>) -> PairPrompt {
        PairPrompt {
            peer,
            name: Name::new("ci box").unwrap(),
            sas,
            expires_ms: 0,
            relay: Some(RelayAsk {
                fpr: [0xab; 8],
                role: Ceiling::Editor,
                kind,
            }),
        }
    }

    #[test]
    fn headless_accept_takes_a_role_for_a_relay_approval_only() {
        let mut s = sample();
        s.pairing = Some(relay_prompt(4, AskKind::Approve, Some(*b"ABCDEFGH")));
        let accept = |line: &str, s: &UiSnapshot| match parse_line(line, s) {
            Ok(Some(Line::Ui(UiCmd::Accept(id, role)))) => Ok((id, role)),
            Ok(_) => Err("not an accept".to_owned()),
            Err(e) => Err(e),
        };
        assert_eq!(accept("accept", &s), Ok((4, None)));
        assert_eq!(accept("accept viewer", &s), Ok((4, Some(Ceiling::Viewer))));
        assert_eq!(accept("ACCEPT Editor", &s), Ok((4, Some(Ceiling::Editor))));
        assert_eq!(
            accept("accept 9 viewer", &s),
            Ok((9, Some(Ceiling::Viewer)))
        );
        assert_eq!(
            accept("accept viewer 9", &s),
            Ok((9, Some(Ceiling::Viewer)))
        );
        for bad in [
            "accept owner",
            "accept 4 5",
            "accept viewer editor",
            "accept x",
        ] {
            assert!(parse_line(bad, &s).is_err(), "{bad}");
        }
        assert!(matches!(
            parse_line("reject", &s),
            Ok(Some(Line::Ui(UiCmd::Reject(4))))
        ));
        assert!(matches!(
            parse_line("confirm no", &s),
            Ok(Some(Line::Ui(UiCmd::Confirm(false))))
        ));

        s.pairing = Some(PairPrompt {
            peer: 4,
            name: Name::new("g").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms: 0,
            relay: None,
        });
        assert_eq!(accept("accept", &s), Ok((4, None)));
        assert!(
            accept("accept viewer", &s).is_err(),
            "a lan pairing takes no role"
        );
        s.pairing = None;
        assert!(accept("accept viewer", &s).is_err());
        assert_eq!(
            accept("accept 3 editor", &s),
            Ok((3, Some(Ceiling::Editor)))
        );
        assert!(HELP.contains("accept [ID] [viewer|editor]"));
    }

    fn exec_ask(id: u64) -> ExecPrompt {
        ExecPrompt {
            id,
            caller: Name::new("laptop").unwrap(),
            fpr: [0x12; 8],
            role: Ceiling::Editor,
            cmd: ExecCmd::Argv(vec!["cargo".into(), "test".into(), "a b".into()]),
            cwd: "the project root".into(),
            env: vec!["RUST_LOG".into(), "CI".into()],
            pty: false,
            stdin: false,
            limits: String::new(),
            expires_ms: 9,
            truncated: false,
        }
    }

    fn peer_ask(id: u64) -> PeerPrompt {
        PeerPrompt {
            id,
            name: Name::new("box").unwrap(),
            unverified: false,
            fpr: [0x34; 8],
            sas: *b"ABCDEFGH",
            role: Ceiling::Editor,
            incoming: true,
            expires_ms: 9,
            machine: String::new(),
            os: String::new(),
            arch: String::new(),
            ephemeral: false,
            sandbox: false,
            project: String::new(),
            via: String::new(),
        }
    }

    // the card as drawn whole a while ago, so it takes answers
    fn settled(s: &UiSnapshot, vs: &mut ViewState) {
        let then = Instant::now().checked_sub(CARD_SETTLE * 2).unwrap();
        vs.node_card = None;
        vs.observe(s, then, 0);
        let drawn = match view::node_ask(s, vs) {
            Some(view::NodeAsk::Exec(p)) => Some((p.id, false)),
            _ => None,
        };
        vs.exec_drawn.set(drawn);
    }

    #[test]
    fn exec_and_code_compare_cards_take_their_keys_and_leave_the_others_alone() {
        let mut s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let k = |c: char| press(KeyCode::Char(c));
        s.exec_asks.push(exec_ask(3));
        s.peer_asks.push(peer_ask(1 << 40));
        assert!(any_prompt(&s));
        settled(&s, &mut vs);
        for (c, want) in [
            ('a', Reply::Allow),
            ('A', Reply::AllowRemember),
            ('r', Reply::Reject),
            ('d', Reply::RejectForever),
        ] {
            match on_key(k(c), &s, &mut vs) {
                Action::Cmd(UiCmd::Exec(3, r)) => assert_eq!(r, want),
                _ => panic!("{c} answers the exec card"),
            }
        }
        assert!(
            matches!(on_key(k('v'), &s, &mut vs), Action::None),
            "an exec card has no v"
        );
        s.exec_asks.clear();
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(k('a'), &s, &mut vs),
            Action::Cmd(UiCmd::Verify(id, Some(Ceiling::Editor))) if id == 1 << 40
        ));
        // a machine that opened the session is made an editor only by its own key
        assert!(matches!(on_key(k('v'), &s, &mut vs), Action::None));
        assert!(matches!(
            on_key(k('e'), &s, &mut vs),
            Action::Cmd(UiCmd::Verify(_, Some(Ceiling::Editor)))
        ));
        assert!(matches!(
            on_key(k('r'), &s, &mut vs),
            Action::Cmd(UiCmd::Verify(_, None))
        ));
        s.peer_asks[0].incoming = false;
        assert!(matches!(
            on_key(k('v'), &s, &mut vs),
            Action::Cmd(UiCmd::Verify(_, Some(Ceiling::Viewer)))
        ));
        assert!(matches!(on_key(k('e'), &s, &mut vs), Action::None));
        // the session's own pairing card comes first, and takes keys once it has been up a moment
        s.pairing = Some(relay_prompt(4, AskKind::Approve, Some(*b"ABCDEFGH")));
        vs.observe(&s, Instant::now(), 0);
        assert!(matches!(on_key(k('a'), &s, &mut vs), Action::None));
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(k('a'), &s, &mut vs),
            Action::Cmd(UiCmd::Accept(4, None))
        ));
        assert!(matches!(on_key(k('q'), &s, &mut vs), Action::Quit));
    }

    #[test]
    fn remember_is_refused_for_a_command_not_shown_whole_or_cut_on_its_way() {
        let mut s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let k = |c: char| press(KeyCode::Char(c));
        s.exec_asks.push(exec_ask(5));
        settled(&s, &mut vs);
        // the last frame left part of the command out
        vs.exec_drawn.set(Some((5, true)));
        assert!(matches!(on_key(k('A'), &s, &mut vs), Action::None));
        assert!(matches!(
            on_key(k('a'), &s, &mut vs),
            Action::Cmd(UiCmd::Exec(5, Reply::Allow))
        ));
        // a frame drew a different card
        vs.exec_drawn.set(Some((4, false)));
        assert!(matches!(on_key(k('A'), &s, &mut vs), Action::None));
        vs.exec_drawn.set(Some((5, false)));
        assert!(matches!(
            on_key(k('A'), &s, &mut vs),
            Action::Cmd(UiCmd::Exec(5, Reply::AllowRemember))
        ));
        s.exec_asks[0].truncated = true;
        assert!(matches!(on_key(k('A'), &s, &mut vs), Action::None));
        assert!(!view::key_hints(&s, &vs).iter().any(|(k, _)| *k == "A"));
    }

    #[test]
    fn a_pairing_or_code_check_that_replaces_another_waits_before_taking_keys() {
        let mut s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        s.pairing = Some(pairing(7));
        settled(&s, &mut vs);
        s.pairing = Some(pairing(8));
        vs.observe(&s, Instant::now(), 0);
        assert!(matches!(
            on_key(press(KeyCode::Char('a')), &s, &mut vs),
            Action::None
        ));
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(press(KeyCode::Char('a')), &s, &mut vs),
            Action::Cmd(UiCmd::Accept(8, None))
        ));
        let mut g = UiSnapshot::new(Role::Guest);
        g.pairing = Some(pairing(3));
        vs.observe(&g, Instant::now(), 0);
        let y = press(KeyCode::Char('y'));
        assert!(matches!(on_key(y, &g, &mut vs), Action::None));
        settled(&g, &mut vs);
        assert!(matches!(
            on_key(y, &g, &mut vs),
            Action::Cmd(UiCmd::Confirm(true))
        ));
    }

    #[test]
    fn an_answer_key_goes_to_the_card_that_was_drawn_and_waits_out_a_new_one() {
        let mut s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let k = |c: char| press(KeyCode::Char(c));
        s.exec_asks.push(exec_ask(1));
        // nothing drawn yet: the key answers nothing
        assert!(matches!(on_key(k('a'), &s, &mut vs), Action::None));
        settled(&s, &mut vs);
        // the benign card timed out and another took its place before the next frame
        s.exec_asks[0] = exec_ask(2);
        assert!(matches!(on_key(k('a'), &s, &mut vs), Action::None));
        // drawn, but only just
        vs.observe(&s, Instant::now(), 0);
        assert!(matches!(on_key(k('a'), &s, &mut vs), Action::None));
        assert!(matches!(on_key(k('d'), &s, &mut vs), Action::None));
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(k('a'), &s, &mut vs),
            Action::Cmd(UiCmd::Exec(2, Reply::Allow))
        ));
    }

    #[test]
    fn exec_requests_and_code_compares_are_line_records_with_their_answers() {
        let mut s = sample();
        s.exec_asks.push(exec_ask(1));
        s.peer_asks.push(peer_ask(1 << 40));
        let mut em = Emitter::default();
        let mut out = String::new();
        em.emit(&s, &mut out);
        let line = out
            .lines()
            .find(|l| l.starts_with("exec_request "))
            .unwrap_or_else(|| panic!("{out}"));
        let field = |k: &str| {
            line.split(' ')
                .find_map(|t| t.strip_prefix(&format!("{k}=")))
                .map(unescape)
        };
        assert_eq!(field("id").as_deref(), Some("1"));
        assert_eq!(field("caller").as_deref(), Some("laptop"));
        assert_eq!(field("fpr").as_deref(), Some("1212121212121212"));
        assert_eq!(field("role").as_deref(), Some("editor"));
        assert_eq!(field("argv").as_deref(), Some(r#"["cargo","test","a b"]"#));
        assert_eq!(field("shell").as_deref(), Some("0"));
        assert_eq!(field("pty").as_deref(), Some("0"));
        assert_eq!(field("env").as_deref(), Some("RUST_LOG,CI"));
        assert_eq!(
            field("reply").as_deref(),
            Some("exec allow 1 [remember]|exec deny 1 [forever]")
        );
        assert!(
            out.lines().any(|l| l.starts_with("pairing ")
                && l.contains("ask=peer")
                && l.contains("sas=ABCD-EFGH")
                && l.contains("dir=in")),
            "{out}"
        );
        out.clear();
        em.emit(&s, &mut out);
        assert!(out.is_empty(), "nothing repeats: {out}");
        s.exec_asks.clear();
        s.peer_asks.clear();
        em.emit(&s, &mut out);
        assert!(out.contains("exec_request id=1 state=closed"), "{out}");
        assert!(out.contains("ask=peer state=closed"), "{out}");
    }

    #[test]
    fn a_code_compare_record_says_who_asks_and_for_what() {
        let blank = peer_ask_fields(&peer_ask(7));
        let get = |f: &[(&'static str, String)], k: &str| {
            f.iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {k} in {f:?}"))
        };
        for (k, want) in [
            ("machine", ""),
            ("os", ""),
            ("arch", ""),
            ("ephemeral", "false"),
            ("sandbox", "false"),
            ("project", ""),
            ("unverified", "false"),
            ("via", ""),
        ] {
            assert_eq!(get(&blank, k), want, "{k} is always present");
        }
        let p = PeerPrompt {
            unverified: true,
            incoming: false,
            machine: "m_42".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            ephemeral: true,
            sandbox: true,
            project: "web".into(),
            via: "local".into(),
            ..peer_ask(8)
        };
        let f = peer_ask_fields(&p);
        for (k, want) in [
            ("machine", "m_42"),
            ("os", "linux"),
            ("arch", "x86_64"),
            ("ephemeral", "true"),
            ("sandbox", "true"),
            ("project", "web"),
            ("unverified", "true"),
            ("via", "local"),
            ("dir", "out"),
            ("sas", "ABCD-EFGH"),
            ("ask", "peer"),
        ] {
            assert_eq!(get(&f, k), want, "{k}");
        }
    }

    #[test]
    fn exec_and_peer_answers_parse_from_lines() {
        let mut s = sample();
        s.exec_asks.push(exec_ask(1));
        s.peer_asks.push(peer_ask(1 << 40));
        let cmd = |l: &str| match parse_line(l, &s) {
            Ok(Some(Line::Ui(c))) => Ok(c),
            Ok(_) => Err("not a command".to_owned()),
            Err(e) => Err(e),
        };
        assert!(matches!(
            cmd("exec allow 1"),
            Ok(UiCmd::Exec(1, Reply::Allow))
        ));
        assert!(matches!(
            cmd("exec allow 1 remember"),
            Ok(UiCmd::Exec(1, Reply::AllowRemember))
        ));
        assert!(matches!(
            cmd("exec deny 1"),
            Ok(UiCmd::Exec(1, Reply::Reject))
        ));
        assert!(matches!(
            cmd("exec deny 1 forever"),
            Ok(UiCmd::Exec(1, Reply::RejectForever))
        ));
        assert!(cmd("exec allow 2").is_err(), "no such request");
        assert!(cmd("exec allow 1 forever").is_err());
        assert!(cmd("exec deny 1 remember").is_err());
        assert!(cmd("exec 1").is_err());
        let peer = 1u64 << 40;
        assert!(matches!(
            cmd(&format!("accept {peer}")),
            Ok(UiCmd::Verify(id, Some(Ceiling::Editor))) if id == peer
        ));
        assert!(matches!(
            cmd(&format!("accept {peer} viewer")),
            Ok(UiCmd::Verify(_, Some(Ceiling::Viewer)))
        ));
        assert!(matches!(
            cmd(&format!("reject {peer}")),
            Ok(UiCmd::Verify(_, None))
        ));
        assert!(matches!(
            cmd("confirm yes"),
            Ok(UiCmd::Verify(_, Some(Ceiling::Editor)))
        ));
        assert!(matches!(cmd("no"), Ok(UiCmd::Verify(_, None))));
        assert!(
            matches!(cmd("accept"), Ok(UiCmd::Verify(_, Some(_)))),
            "the oldest one"
        );
        assert!(
            matches!(cmd("accept 7"), Ok(UiCmd::Accept(7, None))),
            "a session pairing id"
        );
        assert!(HELP.contains("exec allow N [remember]"));
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct Collect(Mutex<Vec<crate::proto::peer::PeerMsg>>);

    #[cfg(unix)]
    impl crate::peer::Tx for Collect {
        fn send(&self, m: crate::proto::peer::PeerMsg) -> bool {
            self.0.lock().unwrap().push(m);
            true
        }
        fn chunk(&self, _: crate::proto::ReqId, _: u64, _: Vec<u8>, _: bool) -> bool {
            true
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_exec_request_is_answered_on_the_line_protocol_and_the_answer_is_remembered() {
        use crate::crypto::{
            approvals::{Approvals, Via},
            trust::{Identity, PeerKey},
        };
        use crate::exec::policy::{Mode, NoRoster, PolicyStore};
        use crate::peer::{
            CallerInfo, Prompter,
            live::tests::{dir, eventually, policy, services},
            prompt::Prompts,
            types::Transport,
        };
        use crate::proto::peer::{
            Access, Cmd, Cwd, Limits, PeerErr, PeerMsg, PeerOp, PeerReply, SpawnReq,
        };
        let d = dir("prompt");
        policy(&d.0.join("config"), Mode::AllowList);
        let (bus, _wake) = UiBus::new(Role::Guest);
        let prompts = Prompts::new(bus.clone());
        let caller_id = Identity::generate().unwrap();
        let approvals = Arc::new(Approvals::load(&d.0).unwrap());
        approvals
            .approve(crate::cloud::relay_host::tests::approval_of(
                &caller_id.public,
                Ceiling::Editor,
                Via::Sas,
            ))
            .unwrap();
        let svc = services(
            &d,
            PeerKey([7; 32]),
            Transport::Lan,
            prompts.clone(),
            approvals,
            Arc::new(NoRoster),
        );
        let caller = CallerInfo {
            key: caller_id.id(),
            name: Name::new("laptop").unwrap(),
            access: Access::Editor,
            ceiling: Ceiling::Editor,
            ephemeral: false,
            scoped: false,
            transport: Transport::Lan,
        };
        let req = |nonce: u8| SpawnReq {
            cmd: Cmd::Argv(vec!["echo".into(), "remembered".into()]),
            cwd: Cwd::Project(RelPath::root()),
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: Limits::default(),
            label: None,
            nonce: [nonce; 16],
        };
        let tx = Arc::new(Collect::default());

        // nobody can answer yet, so a policy that needs a prompt refuses
        assert!(!prompts.interactive());
        assert!(matches!(
            svc.handle(&caller, 4, PeerOp::Spawn(req(1)), tx.clone()),
            Some(Err(PeerErr::Denied))
        ));
        assert!(bus.read().exec_asks.is_empty());

        let _front = bus.front();
        assert!(prompts.interactive());
        assert!(
            svc.handle(&caller, 5, PeerOp::Spawn(req(2)), tx.clone())
                .is_none(),
            "the answer comes later"
        );
        eventually("the prompt", || !bus.read().exec_asks.is_empty());
        let snap = bus.read();
        let mut em = Emitter::default();
        let mut out = String::new();
        em.emit(&snap, &mut out);
        assert!(out.contains("exec_request id=1 caller=laptop "), "{out}");
        assert!(out.contains(r#"argv=["echo","remembered"]"#), "{out}");
        let Ok(Some(Line::Ui(c))) = parse_line("exec allow 1 remember", &snap) else {
            panic!("the answer parses");
        };
        assert!(prompts.answer(&c));
        eventually("the spawn reply", || {
            tx.0.lock().unwrap().iter().any(|m| {
                matches!(
                    m,
                    PeerMsg::Resp {
                        id: 5,
                        res: Ok(PeerReply::Spawned { .. })
                    }
                )
            })
        });
        eventually("the card to close", || bus.read().exec_asks.is_empty());
        let p = PolicyStore::new(&d.0.join("config")).load().unwrap().policy;
        assert!(
            p.callers
                .iter()
                .any(|c| c.key == caller_id.id() && !c.allow.is_empty()),
            "the exact command is remembered for this caller"
        );
        // the remembered command runs without asking again
        assert!(matches!(
            svc.handle(&caller, 6, PeerOp::Spawn(req(3)), tx.clone()),
            Some(Ok(PeerReply::Spawned { .. }))
        ));
        assert!(bus.read().exec_asks.is_empty());
        prompts.close();
        svc.shutdown();
    }

    #[test]
    fn a_line_client_holds_a_front_while_its_input_is_open() {
        let (bus, _wake) = UiBus::new(Role::Host);
        assert!(!bus.answerable());
        let f = bus.front();
        assert!(bus.answerable());
        drop(f);
        assert!(!bus.answerable());
    }

    #[test]
    fn a_relay_prompt_can_deny_its_machine_by_key_and_by_line() {
        let mut s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let d = KeyCode::Char('d');
        s.pairing = Some(PairPrompt {
            relay: None,
            ..relay_prompt(7, AskKind::Approve, Some(*b"ABCDEFGH"))
        });
        assert!(
            matches!(on_key(press(d), &s, &mut vs), Action::None),
            "a lan prompt has no deny"
        );
        s.pairing = Some(relay_prompt(7, AskKind::Approve, Some(*b"ABCDEFGH")));
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(press(d), &s, &mut vs),
            Action::Cmd(UiCmd::Deny(7))
        ));
        assert!(matches!(
            parse_line("deny", &s),
            Ok(Some(Line::Ui(UiCmd::Deny(7))))
        ));
        assert!(matches!(
            parse_line("deny 9", &s),
            Ok(Some(Line::Ui(UiCmd::Deny(9))))
        ));
        assert!(HELP.contains("deny [ID]"));
        let mut em = Emitter::default();
        let mut out = String::new();
        em.emit(&s, &mut out);
        assert!(
            out.contains("reply=accept%20[viewer|editor]|reject|deny"),
            "{out}"
        );
    }

    #[test]
    fn alerts_reach_the_line_protocol_once_and_are_capped() {
        let mut s = sample();
        for n in 0..ALERTS_MAX + 3 {
            s.alert(format!("alert {n}"));
        }
        assert_eq!(s.alerts.len(), ALERTS_MAX);
        assert_eq!(s.alerts.last().map(String::as_str), Some("alert 10"));
        s.alert("alert 5".into());
        assert_eq!(s.alerts.len(), ALERTS_MAX);
        assert_eq!(s.alerts.last().map(String::as_str), Some("alert 5"));
        assert!(report(&s).contains("hint text=alert%205"), "{}", report(&s));
        let mut em = Emitter::default();
        let mut first = String::new();
        em.emit(&s, &mut first);
        assert!(first.contains("alert"), "{first}");
        let mut again = String::new();
        em.emit(&s, &mut again);
        assert!(!again.contains("alert"), "{again}");
    }

    #[test]
    fn relay_prompts_take_v_and_report_what_they_ask() {
        let mut s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let v = KeyCode::Char('v');
        s.pairing = Some(PairPrompt {
            relay: None,
            ..relay_prompt(7, AskKind::Approve, Some(*b"ABCDEFGH"))
        });
        assert!(matches!(on_key(press(v), &s, &mut vs), Action::None));
        s.pairing = Some(relay_prompt(7, AskKind::Approve, Some(*b"ABCDEFGH")));
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(press(v), &s, &mut vs),
            Action::Cmd(UiCmd::Accept(7, Some(Ceiling::Viewer)))
        ));
        assert!(matches!(
            on_key(press(KeyCode::Char('a')), &s, &mut vs),
            Action::Cmd(UiCmd::Accept(7, None))
        ));
        assert!(matches!(
            on_key(press(KeyCode::Char('r')), &s, &mut vs),
            Action::Cmd(UiCmd::Reject(7))
        ));

        let rec = report(&s);
        let line = rec.lines().find(|l| l.starts_with("pairing ")).unwrap();
        for want in [
            "peer=7",
            "sas=ABCD-EFGH",
            "fpr=abababababababab",
            "ask=approve",
            "role=editor",
        ] {
            assert!(line.contains(want), "{want}: {line}");
        }
        let mut em = Emitter::default();
        let mut out = String::new();
        em.emit(&s, &mut out);
        assert!(
            out.contains("reply=accept%20[viewer|editor]|reject"),
            "{out}"
        );

        s.pairing = Some(relay_prompt(
            8,
            AskKind::Vouch {
                by: Name::new("alice").unwrap(),
            },
            None,
        ));
        let rec = report(&s);
        let line = rec.lines().find(|l| l.starts_with("pairing ")).unwrap();
        assert!(!line.contains("sas="), "a vouch has no code: {line}");
        assert!(
            line.contains("ask=vouch") && line.contains("by=alice"),
            "{line}"
        );
        s.pairing = Some(relay_prompt(
            9,
            AskKind::Raise {
                from: Ceiling::Viewer,
            },
            None,
        ));
        let line = report(&s);
        assert!(
            line.contains("ask=raise") && line.contains("from=viewer"),
            "{line}"
        );
        assert!(
            prompt_appeared(&sample(), &s),
            "a prompt without a code is noticed too"
        );
    }

    #[test]
    fn the_git_claim_is_released_by_key_or_line_only_while_held() {
        let mut s = live_guest();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let g = KeyCode::Char('g');
        for st in [GitUi::Off, GitUi::Free, GitUi::Busy("bob".into())] {
            s.git = st;
            assert!(matches!(on_key(press(g), &s, &mut vs), Action::None));
            assert!(parse_line("release", &s).is_err());
        }
        s.git = GitUi::Held;
        assert!(matches!(
            on_key(press(g), &s, &mut vs),
            Action::Cmd(UiCmd::ReleaseGit)
        ));
        assert!(matches!(
            on_key(key(g, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(matches!(
            parse_line("release", &s),
            Ok(Some(Line::Ui(UiCmd::ReleaseGit)))
        ));
    }

    #[test]
    fn the_git_claim_state_is_reported_and_emitted_once_per_change() {
        let mut s = live_guest();
        assert!(!report(&s).contains("gitclaim"));
        let lines = |out: &str| {
            out.lines()
                .filter(|l| l.starts_with("gitclaim "))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let mut em = Emitter::default();
        let mut out = String::new();
        em.emit(&s, &mut out);
        assert!(lines(&out).is_empty());
        s.git = GitUi::Busy("bob".into());
        assert_eq!(lines(&report(&s)), ["gitclaim state=busy holder=bob"]);
        out.clear();
        em.emit(&s, &mut out);
        assert_eq!(lines(&out), ["gitclaim state=busy holder=bob"]);
        out.clear();
        em.emit(&s, &mut out);
        assert!(lines(&out).is_empty());
        s.git = GitUi::Held;
        em.emit(&s, &mut out);
        assert_eq!(lines(&out), ["gitclaim state=held"]);
    }

    fn key(code: KeyCode, kind: KeyEventKind) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind)
    }

    fn pairing(peer: u64) -> PairPrompt {
        PairPrompt {
            peer,
            name: Name::new("g").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms: 0,
            relay: None,
        }
    }

    #[test]
    fn repeated_keys_never_answer_a_prompt_or_quit() {
        let mut s = sample();
        s.pairing = Some(pairing(7));
        let mut vs = ViewState::new(Depth::True, Instant::now());
        settled(&s, &mut vs);
        let a = KeyCode::Char('a');
        assert!(matches!(
            on_key(key(a, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(matches!(
            on_key(key(a, KeyEventKind::Press), &s, &mut vs),
            Action::Cmd(UiCmd::Accept(7, None))
        ));
        let q = KeyCode::Char('q');
        assert!(matches!(
            on_key(key(q, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(matches!(
            on_key(key(q, KeyEventKind::Press), &s, &mut vs),
            Action::Quit
        ));
        let ctrl_c =
            |kind| KeyEvent::new_with_kind(KeyCode::Char('c'), KeyModifiers::CONTROL, kind);
        assert!(matches!(
            on_key(ctrl_c(KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(matches!(
            on_key(ctrl_c(KeyEventKind::Press), &s, &mut vs),
            Action::Quit
        ));
        assert!(matches!(
            on_key(key(KeyCode::Down, KeyEventKind::Repeat), &s, &mut vs),
            Action::Redraw
        ));
    }

    #[test]
    fn a_repeated_key_leaves_a_pending_revoke_unanswered() {
        let s = sample();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        vs.confirm_revoke = Some(7);
        let y = KeyCode::Char('y');
        assert!(matches!(
            on_key(key(y, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert_eq!(vs.confirm_revoke, Some(7));
        assert!(matches!(
            on_key(key(y, KeyEventKind::Press), &s, &mut vs),
            Action::Cmd(UiCmd::Revoke(7))
        ));
        assert_eq!(vs.confirm_revoke, None);
    }

    #[test]
    fn guest_confirmation_ignores_repeats() {
        let mut s = UiSnapshot::new(Role::Guest);
        s.pairing = Some(pairing(3));
        let mut vs = ViewState::new(Depth::True, Instant::now());
        settled(&s, &mut vs);
        let y = KeyCode::Char('y');
        assert!(matches!(
            on_key(key(y, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(matches!(
            on_key(key(y, KeyEventKind::Press), &s, &mut vs),
            Action::Cmd(UiCmd::Confirm(true))
        ));
    }

    #[test]
    fn unfocused_redraws_are_slow_unless_a_prompt_is_waiting() {
        assert_eq!(frame_gap(true, false), FRAME_MIN);
        assert_eq!(frame_gap(false, false), UNFOCUSED_FRAME);
        assert_eq!(frame_gap(false, true), FRAME_MIN);
        assert!(UNFOCUSED_FRAME > FRAME_MIN);
    }

    #[test]
    fn a_prompt_is_noticed_only_when_it_first_appears() {
        let quiet = sample();
        let mut asking = sample();
        asking.pairing = Some(pairing(7));
        assert!(prompt_appeared(&quiet, &asking));
        assert!(!prompt_appeared(&asking, &asking));
        assert!(!prompt_appeared(&asking, &quiet));
        assert!(!prompt_appeared(&quiet, &quiet));
        let mut guest = UiSnapshot::new(Role::Guest);
        let mut waiting = guest.clone();
        waiting.peers.push(PeerView {
            id: 1,
            name: Name::new("h").unwrap(),
            fpr: [1; 8],
            state: ConnState::Pairing { sas: *b"Z9Y8X7W6" },
            rtt_us: 0,
        });
        assert!(prompt_appeared(&guest, &waiting));
        guest.pairing = Some(pairing(1));
        assert!(!prompt_appeared(&guest, &waiting));
    }

    fn press(code: KeyCode) -> KeyEvent {
        key(code, KeyEventKind::Press)
    }

    fn feed_entry(id: u64) -> Entry {
        Entry {
            id,
            ts_ms: id,
            what: feed::What::Modified,
            by: feed::By::Host,
            path: RelPath::new(&format!("f{id}")).unwrap(),
            from: None,
            size: 0,
            old: None,
            new: None,
            ver: 0,
            merged: false,
        }
    }

    // a host showing ids 20 down to 11 of a ring of 20, drawn at x 2..62 from y 5
    fn feed_vs() -> ViewState {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        vs.scene = view::Scene::Host;
        vs.feed.on = true;
        let rows: Vec<Entry> = (11..=20).rev().map(feed_entry).collect();
        let ids = rows.iter().map(|e| e.id).collect();
        vs.feed.set_rows(rows, 20, 10, 1);
        vs.feed.hits = Hits {
            rows: Rect::new(2, 5, 60, 10),
            ids,
            diff: None,
        };
        vs
    }

    fn live_guest() -> UiSnapshot {
        let mut s = UiSnapshot::new(Role::Guest);
        s.host_addr = Some("10.0.0.2:47480".parse().unwrap());
        s.mounted = true;
        s.peers.push(PeerView {
            id: 9,
            name: Name::new("h").unwrap(),
            fpr: [1; 8],
            state: ConnState::Live,
            rtt_us: 100,
        });
        s
    }

    fn text_lines(n: usize) -> DiffView {
        DiffView {
            label: "this change",
            added: 0,
            removed: 0,
            lines: (0..n)
                .map(|i| diff::DiffLine {
                    kind: diff::Kind::Context,
                    text: format!("line {i}"),
                })
                .collect(),
            cut: None,
            unavailable: None,
            detail: None,
        }
    }

    fn with_open_diff(vs: &mut ViewState, lines: usize) {
        vs.feed.diff = Some(view::OpenDiff {
            req: 1,
            entry: feed_entry(20),
            body: view::DiffBody::Ready(text_lines(lines)),
            scroll: 0,
        });
        vs.feed.hits.diff = Some(Rect::new(0, 0, 40, 4));
    }

    fn scroll_of(vs: &ViewState) -> usize {
        vs.feed.diff.as_ref().map_or(usize::MAX, |d| d.scroll)
    }

    #[test]
    fn tab_moves_the_host_focus_and_the_arrows_follow_it() {
        let s = sample();
        let mut vs = feed_vs();
        assert!(matches!(
            on_key(press(KeyCode::Down), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, None, "the guests list has the focus");
        assert!(matches!(
            on_key(press(KeyCode::Tab), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.focus, Focus::Activity);
        for (code, want) in [
            (KeyCode::Down, 20),
            (KeyCode::Down, 19),
            (KeyCode::Char('j'), 18),
            (KeyCode::Up, 19),
            (KeyCode::Char('k'), 20),
        ] {
            assert!(matches!(on_key(press(code), &s, &mut vs), Action::Redraw));
            assert_eq!(vs.feed.anchor, Some(want), "{code:?}");
        }
        assert!(!vs.feed.follow);
        assert!(matches!(
            on_key(press(KeyCode::Tab), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.focus, Focus::Guests);
        assert_eq!(vs.feed.anchor, Some(20), "tabbing away keeps the selection");
    }

    #[test]
    fn escape_clears_the_selection_and_gives_the_focus_back() {
        let s = sample();
        let mut vs = feed_vs();
        assert!(matches!(
            on_key(press(KeyCode::Esc), &s, &mut vs),
            Action::None
        ));
        on_key(press(KeyCode::Tab), &s, &mut vs);
        on_key(press(KeyCode::Down), &s, &mut vs);
        assert!(vs.feed.anchor.is_some());
        assert!(matches!(
            on_key(press(KeyCode::Esc), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, None);
        assert_eq!(vs.feed.focus, Focus::Guests);
        assert!(vs.feed.follow);
    }

    #[test]
    fn end_resumes_following_and_home_goes_to_the_oldest_row() {
        let s = sample();
        let mut vs = feed_vs();
        on_key(press(KeyCode::Tab), &s, &mut vs);
        on_key(press(KeyCode::Down), &s, &mut vs);
        on_key(press(KeyCode::Down), &s, &mut vs);
        assert_eq!((vs.feed.anchor, vs.feed.follow), (Some(19), false));
        assert!(matches!(
            on_key(press(KeyCode::Home), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, Some(1));
        assert!(matches!(
            on_key(press(KeyCode::End), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(
            (vs.feed.anchor, vs.feed.view, vs.feed.follow),
            (None, None, true)
        );
        assert_eq!(vs.feed.focus, Focus::Activity, "end keeps the focus");
    }

    #[test]
    fn page_keys_move_by_the_rows_on_screen() {
        let s = sample();
        let mut vs = feed_vs();
        on_key(press(KeyCode::Tab), &s, &mut vs);
        on_key(press(KeyCode::Down), &s, &mut vs);
        on_key(press(KeyCode::PageDown), &s, &mut vs);
        assert_eq!(vs.feed.anchor, Some(11));
        on_key(press(KeyCode::PageUp), &s, &mut vs);
        assert_eq!(vs.feed.anchor, Some(20));
    }

    #[test]
    fn enter_opens_the_selected_row_and_shows_it_loading() {
        let s = sample();
        let mut vs = feed_vs();
        on_key(press(KeyCode::Tab), &s, &mut vs);
        assert!(matches!(
            on_key(press(KeyCode::Enter), &s, &mut vs),
            Action::None
        ));
        assert!(vs.feed.diff.is_none(), "nothing is selected");
        on_key(press(KeyCode::Down), &s, &mut vs);
        assert!(matches!(
            on_key(key(KeyCode::Enter, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(vs.feed.diff.is_none(), "a held key does not open");
        let act = on_key(press(KeyCode::Enter), &s, &mut vs);
        assert!(matches!(act, Action::Open(ref e) if e.id == 20));
        let d = vs.feed.diff.as_ref().expect("the diff is open");
        assert_eq!((d.req, d.entry.id), (1, 20));
        assert!(matches!(d.body, view::DiffBody::Loading));
    }

    #[test]
    fn an_open_diff_scrolls_closes_and_still_quits() {
        let s = sample();
        let mut vs = feed_vs();
        with_open_diff(&mut vs, 12);
        for (code, want) in [
            (KeyCode::Down, 1),
            (KeyCode::PageDown, 5),
            (KeyCode::Char(' '), 8),
            (KeyCode::Up, 7),
            (KeyCode::Char('k'), 6),
            (KeyCode::PageUp, 2),
            (KeyCode::End, 8),
            (KeyCode::Home, 0),
        ] {
            assert!(matches!(on_key(press(code), &s, &mut vs), Action::Redraw));
            assert_eq!(scroll_of(&vs), want, "{code:?}");
        }
        assert!(matches!(
            on_key(key(KeyCode::Esc, KeyEventKind::Repeat), &s, &mut vs),
            Action::None
        ));
        assert!(vs.feed.diff.is_some());
        assert!(matches!(
            on_key(press(KeyCode::Char('q')), &s, &mut vs),
            Action::Quit
        ));
        assert!(matches!(
            on_key(press(KeyCode::Esc), &s, &mut vs),
            Action::Redraw
        ));
        assert!(vs.feed.diff.is_none());
    }

    #[test]
    fn a_guest_uses_the_arrows_for_the_feed_without_tab() {
        let s = live_guest();
        let mut vs = feed_vs();
        assert!(view::feed_live(&s, &vs));
        assert!(matches!(
            on_key(press(KeyCode::Tab), &s, &mut vs),
            Action::None
        ));
        assert!(matches!(
            on_key(press(KeyCode::Down), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, Some(20));
        assert!(matches!(
            on_key(press(KeyCode::Esc), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, None);
    }

    #[test]
    fn peer_and_pairing_keys_are_untouched_while_the_feed_has_the_focus() {
        let mut s = sample();
        let mut vs = feed_vs();
        on_key(press(KeyCode::Tab), &s, &mut vs);
        assert!(matches!(
            on_key(press(KeyCode::Char('x')), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.confirm_revoke, Some(7));
        vs.confirm_revoke = None;
        s.pairing = Some(pairing(7));
        assert!(!view::feed_live(&s, &vs));
        settled(&s, &mut vs);
        assert!(matches!(
            on_key(press(KeyCode::Char('a')), &s, &mut vs),
            Action::Cmd(UiCmd::Accept(7, None))
        ));
        assert!(matches!(
            on_key(press(KeyCode::Down), &s, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, None, "a pairing request takes the arrows");
    }

    #[test]
    fn the_feed_ignores_keys_while_it_is_off() {
        let s = sample();
        let mut vs = feed_vs();
        vs.feed.on = false;
        on_key(press(KeyCode::Tab), &s, &mut vs);
        assert_eq!(vs.feed.focus, Focus::Guests);
        on_key(press(KeyCode::Down), &s, &mut vs);
        assert_eq!(vs.feed.anchor, None);
    }

    fn click(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn left(column: u16, row: u16) -> MouseEvent {
        click(MouseEventKind::Down(MouseButton::Left), column, row)
    }

    #[test]
    fn a_click_selects_a_row_and_a_second_click_on_it_opens_it() {
        let mut vs = feed_vs();
        let hits = vs.feed.hits.clone();
        assert!(matches!(
            on_mouse(left(10, 7), &hits, &mut vs),
            Action::Redraw
        ));
        assert_eq!(vs.feed.anchor, Some(18));
        assert_eq!(vs.feed.focus, Focus::Activity);
        assert!(vs.feed.diff.is_none());
        assert!(matches!(on_mouse(left(61, 7), &hits, &mut vs), Action::Open(ref e) if e.id == 18));
        assert!(vs.feed.diff.is_some());
    }

    #[test]
    fn clicks_off_the_rows_and_other_mouse_events_change_nothing() {
        let mut vs = feed_vs();
        let hits = vs.feed.hits.clone();
        for ev in [
            left(10, 4),
            left(10, 15),
            left(1, 7),
            left(62, 7),
            click(MouseEventKind::Down(MouseButton::Right), 10, 7),
            click(MouseEventKind::Up(MouseButton::Left), 10, 7),
            click(MouseEventKind::Drag(MouseButton::Left), 10, 7),
            click(MouseEventKind::Moved, 10, 7),
            click(MouseEventKind::ScrollLeft, 10, 7),
        ] {
            assert!(
                matches!(on_mouse(ev, &hits, &mut vs), Action::None),
                "{ev:?}"
            );
        }
        assert_eq!(vs.feed.anchor, None);
        assert_eq!(vs.feed.focus, Focus::Guests);
        assert!(vs.feed.follow);
    }

    #[test]
    fn the_wheel_scrolls_the_feed_and_then_the_diff() {
        let mut vs = feed_vs();
        let hits = vs.feed.hits.clone();
        let down = click(MouseEventKind::ScrollDown, 10, 7);
        let up = click(MouseEventKind::ScrollUp, 10, 7);
        assert!(matches!(on_mouse(down, &hits, &mut vs), Action::Redraw));
        assert_eq!((vs.feed.view, vs.feed.follow), (Some(8), false));
        assert!(matches!(on_mouse(up, &hits, &mut vs), Action::Redraw));
        assert_eq!(vs.feed.view, Some(11));
        with_open_diff(&mut vs, 12);
        on_mouse(down, &hits, &mut vs);
        assert_eq!(scroll_of(&vs), 3);
        on_mouse(up, &hits, &mut vs);
        assert_eq!(scroll_of(&vs), 0);
        assert_eq!(vs.feed.view, Some(11), "the feed stays put behind the diff");
    }

    #[test]
    fn the_mouse_is_ignored_where_capture_is_off_and_while_a_diff_is_open() {
        let mut vs = feed_vs();
        let hits = vs.feed.hits.clone();
        vs.scene = view::Scene::HostPair(1);
        assert!(matches!(
            on_mouse(left(10, 7), &hits, &mut vs),
            Action::None
        ));
        vs.scene = view::Scene::Host;
        vs.quitting = true;
        assert!(matches!(
            on_mouse(left(10, 7), &hits, &mut vs),
            Action::None
        ));
        vs.quitting = false;
        with_open_diff(&mut vs, 3);
        assert!(matches!(
            on_mouse(left(10, 7), &hits, &mut vs),
            Action::None
        ));
        assert_eq!(vs.feed.anchor, None);
    }

    #[test]
    fn capture_is_wanted_only_where_the_panel_can_be_clicked() {
        let mut vs = feed_vs();
        for (scene, want) in [
            (view::Scene::Host, true),
            (view::Scene::GuestLive, true),
            (view::Scene::Diff, true),
            (view::Scene::HostPair(1), false),
            (view::Scene::HostRevoke(1), false),
            (view::Scene::GuestPick, false),
            (view::Scene::GuestSetup, false),
            (view::Scene::GuestPrompt, false),
            (view::Scene::Tiny, false),
            (view::Scene::Blank, false),
        ] {
            vs.scene = scene;
            assert_eq!(view::wants_mouse(&vs), want, "{scene:?}");
        }
        vs.scene = view::Scene::Host;
        vs.quitting = true;
        assert!(!view::wants_mouse(&vs));
        vs.quitting = false;
        vs.feed.on = false;
        assert!(!view::wants_mouse(&vs));
    }

    #[test]
    fn the_mouse_command_asks_for_presses_and_the_wheel_but_never_motion() {
        let mut on = String::new();
        MouseMode(true).write_ansi(&mut on).unwrap();
        assert_eq!(on, "\x1b[?1000h\x1b[?1006h");
        let mut off = String::new();
        MouseMode(false).write_ansi(&mut off).unwrap();
        assert_eq!(off, "\x1b[?1000l\x1b[?1006l");
        for motion in ["1002", "1003"] {
            assert!(!on.contains(motion));
        }
    }

    #[test]
    fn mouse_off_is_idempotent_and_clears_the_flag() {
        MOUSE_REPORTING.store(false, Ordering::SeqCst);
        mouse_off();
        assert!(!MOUSE_REPORTING.load(Ordering::SeqCst));
        MOUSE_REPORTING.store(true, Ordering::SeqCst);
        mouse_off();
        assert!(!MOUSE_REPORTING.load(Ordering::SeqCst));
        mouse_off();
        assert!(!MOUSE_REPORTING.load(Ordering::SeqCst));
        let mut on = false;
        mouse_follow(&mut on, false);
        assert!(!on);
    }

    #[test]
    fn a_stale_diff_result_is_dropped_and_the_current_one_shown() {
        let slot = FeedSlot::default();
        let mut vs = feed_vs();
        let mut w = DiffWorker::new();
        vs.feed.select(18);
        assert!(vs.feed.open().is_some());
        let first = vs.feed.req;
        vs.feed.close_diff();
        vs.feed.select(17);
        assert!(vs.feed.open().is_some());
        let second = vs.feed.req;
        w.busy = true;
        assert!(!w.finish(&mut vs, &slot, first, failed_view("old")));
        assert!(!w.busy, "the worker is free again");
        assert!(matches!(
            vs.feed.diff.as_ref().unwrap().body,
            view::DiffBody::Loading
        ));
        w.busy = true;
        assert!(w.finish(&mut vs, &slot, second, failed_view("new")));
        assert!(matches!(
            vs.feed.diff.as_ref().unwrap().body,
            view::DiffBody::Ready(_)
        ));
    }

    #[test]
    fn a_waiting_open_runs_after_the_busy_one_and_a_superseded_one_does_not() {
        let slot = FeedSlot::default();
        let mut vs = feed_vs();
        vs.feed.select(18);
        vs.feed.open();
        let live = vs.feed.req;
        let mut w = DiffWorker::new();
        w.start(live - 1, feed_entry(19), &slot);
        assert!(w.busy);
        w.start(live, feed_entry(18), &slot);
        assert_eq!(w.queued.as_ref().map(|q| q.0), Some(live));
        let (req, _) =
            w.rx.recv_timeout(Duration::from_secs(5))
                .expect("first result");
        assert_eq!(req, live - 1);
        assert!(!w.finish(&mut vs, &slot, req, failed_view("x")));
        assert!(w.busy, "the waiting open started");
        let (req, view) =
            w.rx.recv_timeout(Duration::from_secs(5))
                .expect("second result");
        assert_eq!(req, live);
        assert_eq!(
            view.unavailable.as_deref(),
            Some("no earlier version is kept for this session")
        );
        assert!(w.finish(&mut vs, &slot, req, view));

        w.queued = Some((live + 5, feed_entry(1)));
        w.busy = true;
        w.finish(&mut vs, &slot, 0, failed_view("x"));
        assert!(
            !w.busy && w.queued.is_none(),
            "a waiting open nobody wants is dropped"
        );
    }

    struct Swap;

    impl DiffSource for Swap {
        fn sides(&self, _: &Entry) -> diff::Sides {
            diff::Sides {
                label: "swap",
                old: diff::Side::Bytes(b"a\n".to_vec()),
                new: diff::Side::Bytes(b"b\n".to_vec()),
                note: None,
            }
        }
    }

    struct Boom;

    impl DiffSource for Boom {
        fn sides(&self, _: &Entry) -> diff::Sides {
            panic!("a source that fails")
        }
    }

    #[test]
    fn the_diff_comes_from_the_registered_source_and_survives_a_failing_one() {
        let e = feed_entry(1);
        let src: &dyn DiffSource = &Swap;
        let v = compute_diff(Some(src), &e);
        assert_eq!((v.label, v.added, v.removed), ("swap", 1, 1));
        assert!(v.unavailable.is_none());
        let src: &dyn DiffSource = &Boom;
        let v = compute_diff(Some(src), &e);
        assert_eq!(
            v.unavailable.as_deref(),
            Some("the diff could not be computed")
        );
        assert!(compute_diff(None, &e).unavailable.is_some());
    }

    fn mirrored(bus: &UiBus) -> Vec<Entry> {
        bus.feed().window(None, 10)
    }

    #[test]
    fn the_version_moves_with_every_update_and_only_then() {
        let (bus, _wake) = UiBus::new(Role::Guest);
        let v0 = bus.version();
        let _ = bus.read();
        assert_eq!(bus.version(), v0);
        bus.update(|s| s.stats.files = 3);
        assert!(bus.version() > v0);
    }

    #[test]
    fn a_notice_reaches_the_snapshot_always_and_the_feed_once_it_is_on() {
        let n = |kind| Notice {
            kind,
            path: RelPath::new("a/b").unwrap(),
        };
        let (bus, wake) = UiBus::new(Role::Guest);
        let v0 = bus.ver.load(Ordering::Acquire);
        bus.notice(5, n(NoticeKind::Refused));
        assert_eq!(bus.read().notices.len(), 1);
        assert!(mirrored(&bus).is_empty(), "the feed is off");
        assert!(bus.ver.load(Ordering::Acquire) > v0);
        assert!(wake.try_recv().is_ok());

        bus.feed().enable();
        bus.notice(6, n(NoticeKind::Merged));
        assert_eq!(bus.read().notices.len(), 2);
        let rows = mirrored(&bus);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].what, feed::What::Notice(NoticeKind::Merged));
        assert_eq!(rows[0].by, feed::By::Local);
        assert_eq!(rows[0].path.as_str(), "a/b");
        assert_eq!(rows[0].ts_ms, 6);

        let (host, _) = UiBus::new(Role::Host);
        host.feed().enable();
        host.notice(1, n(NoticeKind::Resynced));
        assert_eq!(mirrored(&host)[0].by, feed::By::Host);
    }

    #[test]
    fn every_update_bumps_the_version_even_when_nothing_changes() {
        let (bus, _wake) = UiBus::new(Role::Host);
        let v0 = bus.ver.load(Ordering::Acquire);
        bus.update(|_| {});
        bus.update(|s| s.hint("h"));
        assert_eq!(bus.ver.load(Ordering::Acquire), v0 + 2);
    }

    #[test]
    fn the_screen_copies_only_the_rows_the_panel_shows() {
        let t0 = Instant::now();
        let (bus, _wake) = UiBus::new(Role::Host);
        bus.feed().enable();
        for i in 1..=100 {
            bus.feed().push_batch([feed_entry(i)]);
        }
        let mut sc = Screen::new(sample(), Depth::True, t0);
        sc.vs.feed.on = true;
        let area = Rect::new(0, 0, 80, 24);
        sc.sync_feed(bus.feed(), area);
        let want = view::feed_rows(&sc.snap, area);
        assert!(want > 0 && want < 100, "{want}");
        assert_eq!(sc.vs.feed.rows.len(), want);
        assert_eq!(sc.vs.feed.len, 100);
        assert_eq!(sc.vs.feed.rows[0].id, 100);
        assert!(!sc.vs.feed.needs(want, bus.feed().version()));
        bus.feed().push_batch([feed_entry(101)]);
        assert!(sc.vs.feed.needs(want, bus.feed().version()));

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        sc.sync_feed(bus.feed(), area);
        sc.render(&mut term, t0, 1_000_000).unwrap();
        assert_eq!(sc.vs.feed.hits.ids.len(), want);
        assert_eq!(sc.vs.feed.hits.ids[0], 101);
        assert_eq!(sc.vs.scene, view::Scene::Host);
    }
}
