use super::{
    View,
    boot::{LoadCard, StepState},
    common::{ask_folder, rel_time, session_status, short_path, status_of},
    overview::{Spans, put_spans},
    telemetry::{self, BarHit, LogOut, LogView, Lvl, METRICS, Metrics, Row, Telemetry},
};
use crate::{
    proto::hs::Role,
    tui::{
        Action, ConnState, GitUi, UiSnapshot, Via, anim,
        app::{
            attach::CloudStart,
            chrome::HeaderStatus,
            cloud::{CloudReq, CloudResp},
            folder::Purpose,
            msg::{Data, Effect, Fx, Hint, HitId, HitMap, Modal, Msg, Toast, Ui},
            route::StartReq,
            session::{self, Hosted, Link, State},
        },
        compose,
        dash::SessionRow,
        dither,
        ds::{
            self, Breakpoint, Col, Enter, KvRow, Panel, ROW_GAP, TableView, Txt, empty, glyphs,
            put, str_width, table,
        },
        feed::{self, Entry, FEED_MAX, FeedSlot},
        on_key, on_mouse,
        theme::{Rgb, Theme},
        view::{
            self, DiffBody, OpenDiff, Phase, Scene, ViewState, clean, fmt_bytes, fmt_count, fmt_rtt,
        },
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
use std::time::{Duration, Instant};

const SESSION_STALE_MS: u64 = 60_000;
// hit ids of this view
const BAR_ID: u8 = 60;
const LEDGER_LIST: u8 = 70;
const LEDGER_AREA: u8 = 71;
const PEER_ID: u8 = 100;
const PEERS_MAX: usize = 100;
// the boxes of the live page that enter one after another: session, actions, peers, transfers, ledger
const PARTS: usize = 5;
// the least width one metric of the strip takes before the strip wraps
const METRIC_W: u16 = 15;
// the width of the label column of the key and value rows
const LABEL_W: usize = 11;
// the `o open it   s stop it` keys after the background session line, and the least of its sentence kept beside them
const BG_KEYS_W: usize = 24;
const BG_TEXT_MIN: usize = 12;

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "Sync",
            "/",
            "filter the ledger by text; enter keeps the filter, esc clears it",
        ),
        ("Sync", "l", "level filter: all, info, warn, error"),
        (
            "Sync",
            "p",
            "peer filter: every peer in the ledger in turn, then all",
        ),
        (
            "Sync",
            "f",
            "follow the newest event, or pause where you are",
        ),
        (
            "Sync",
            "j k",
            "move in the ledger; pgup pgdn page, home newest, end oldest",
        ),
        (
            "Sync",
            "enter",
            "open the selected change, or filter to the selected peer; join the selected host",
        ),
        (
            "Sync",
            "i",
            "session details: addresses, claim, queues and caches",
        ),
        (
            "Sync",
            "a / v / r",
            "accept a pairing or approval, approve a relay machine as a viewer, or reject (host)",
        ),
        (
            "Sync",
            "d",
            "deny the relay machine that is asking to join, for good (host)",
        ),
        (
            "Sync",
            "o",
            "take the relay front online or offline while this host serves on the network (host)",
        ),
        (
            "Sync",
            "x",
            "revoke the guest of the selected event or peer filter (host)",
        ),
        ("Sync", "y / n", "the pairing codes match or differ (guest)"),
        ("Sync", "g", "release the git claim (guest)"),
        (
            "Sync",
            "h / j",
            "host or join on this network when nothing is syncing",
        ),
        (
            "Sync",
            "c / m",
            "host this folder on proj cloud, or mount the project from proj cloud",
        ),
        (
            "Sync",
            "s",
            "stop the session of this console: unmount or stop serving, and stay in the console",
        ),
        (
            "Sync",
            "o",
            "open the project whose session runs in the background",
        ),
    ]
}

fn bar_id(h: BarHit) -> u8 {
    BAR_ID
        + match h {
            BarHit::Search => 0,
            BarHit::Level(None) => 1,
            BarHit::Level(Some(Lvl::Info)) => 2,
            BarHit::Level(Some(Lvl::Warn)) => 3,
            BarHit::Level(Some(Lvl::Err)) => 4,
            BarHit::Peer => 5,
            BarHit::Follow => 6,
        }
}

fn bar_of(id: u8) -> Option<BarHit> {
    Some(match id.checked_sub(BAR_ID)? {
        0 => BarHit::Search,
        1 => BarHit::Level(None),
        2 => BarHit::Level(Some(Lvl::Info)),
        3 => BarHit::Level(Some(Lvl::Warn)),
        4 => BarHit::Level(Some(Lvl::Err)),
        5 => BarHit::Peer,
        6 => BarHit::Follow,
        _ => return None,
    })
}

// metrics on one row of the strip at this width; the strip wraps into as few even rows as fit
fn metric_cols(width: u16) -> usize {
    let n = METRICS.len();
    let room = usize::from(width).max(1);
    let rows = (n * usize::from(METRIC_W)).div_ceil(room).max(1);
    n.div_ceil(rows)
}

// the rows the metric strip takes at this width: three per metric row with a gap between them
fn metrics_height(width: u16) -> u16 {
    let rows = METRICS.len().div_ceil(metric_cols(width)) as u16;
    rows * 3 + (rows - 1) * ROW_GAP
}

// the boxes of the page with no session
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Idle {
    Session,
    Start,
    Hosts,
    CloudSessions,
    Peers,
    Transfers,
}

// the boxes of the page with a session
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Live {
    Session,
    Actions,
    Peers,
    Transfers,
    Ledger,
}

// a row of boxes side by side: each box's share of the width, the row's least height and its share of the spare
struct Band<P> {
    panes: Vec<(P, u16)>,
    min: u16,
    grow: u16,
}

fn band<P: Copy>(panes: &[(P, u16)], min: u16, grow: u16) -> Band<P> {
    Band {
        panes: panes.to_vec(),
        min,
        grow,
    }
}

// the boxes that tile `area` exactly, band by band
fn tile<P: Copy>(area: Rect, bands: &[Band<P>]) -> Vec<(P, Rect)> {
    let heights: Vec<(u16, u16)> = bands.iter().map(|b| (b.min, b.grow)).collect();
    bands
        .iter()
        .zip(ds::panel::rows(area, &heights))
        .flat_map(|(b, row)| {
            let widths: Vec<(u16, u16)> = b.panes.iter().map(|(_, w)| (0, *w)).collect();
            b.panes
                .iter()
                .map(|(p, _)| *p)
                .zip(ds::panel::cols(row, &widths))
        })
        .collect()
}

// the idle page: the session beside the ways to start, the hosts and cloud sessions found, then peers and transfers.
// `lines` and `keys` are what the session and start boxes list; `found` is how many rows the tables above need
fn idle_bands(
    bp: Breakpoint,
    height: u16,
    lines: u16,
    keys: u16,
    hosts: usize,
    sessions: usize,
) -> Vec<Band<Idle>> {
    let found = (3 + hosts.max(sessions).min(5)) as u16;
    let found_panes: Vec<(Idle, u16)> = [
        (Idle::Hosts, hosts > 0),
        (Idle::CloudSessions, sessions > 0),
    ]
    .into_iter()
    .filter_map(|(p, on)| on.then_some((p, 1)))
    .collect();
    if bp == Breakpoint::Compact {
        let mut v = vec![
            band(&[(Idle::Session, 1)], 2 + lines, 0),
            band(&[(Idle::Start, 1)], 2 + keys, 0),
        ];
        v.extend(found_panes.iter().map(|p| band(&[*p], found, 0)));
        v.push(band(&[(Idle::Peers, 1)], 4, 1));
        v.push(band(&[(Idle::Transfers, 1)], 4, 1));
        return v;
    }
    let top = (2 + lines).max(2 + keys).max(height.div_ceil(3));
    let mut v = vec![band(&[(Idle::Session, 3), (Idle::Start, 2)], top, 0)];
    if !found_panes.is_empty() {
        v.push(band(&found_panes, found, 0));
    }
    v.push(band(&[(Idle::Peers, 1), (Idle::Transfers, 2)], 4, 1));
    v
}

// the live page: the session beside its actions, peers beside transfers, then the ledger taking the most height
fn live_bands(bp: Breakpoint, actions: u16, transfers: (u16, u16)) -> Vec<Band<Live>> {
    if bp == Breakpoint::Compact {
        return vec![
            band(&[(Live::Session, 1)], 5, 0),
            band(&[(Live::Actions, 1)], 2 + actions, 0),
            band(&[(Live::Peers, 1)], 4, 1),
            band(&[(Live::Transfers, 1)], 4, 1),
            band(&[(Live::Ledger, 1)], 8, 3),
        ];
    }
    vec![
        band(
            &[(Live::Session, 3), (Live::Actions, 2)],
            (2 + actions).max(8),
            0,
        ),
        band(
            &[(Live::Peers, 1), (Live::Transfers, 2)],
            transfers.0,
            transfers.1,
        ),
        band(&[(Live::Ledger, 1)], 8, 2),
    ]
}

// how the session's traffic travels, when that is known
fn carrier(s: &UiSnapshot) -> Option<&'static str> {
    if s.paths.is_empty() {
        return s.listen.is_some().then_some("on this network");
    }
    let first = s.paths[0].via;
    match first {
        Some(v) if s.paths.iter().all(|p| p.via == Some(v)) => Some(match v {
            Via::Cloud => "on proj cloud",
            Via::Relay => "through the proj relay",
            Via::Direct => "over direct paths",
        }),
        _ if s.paths.iter().any(|p| p.via.is_none()) => Some("while a path reconnects"),
        _ => Some("over mixed paths"),
    }
}

struct PeerItem {
    glyph: &'static str,
    style: Style,
    name: String,
    details: Vec<String>,
}

pub struct SyncView {
    pub vs: ViewState,
    shown: Buffer,
    from: Buffer,
    sessions: Option<(String, Vec<SessionRow>)>,
    sessions_at: Option<u64>,
    logged_in: bool,
    load_since: Option<Instant>,
    pub tel: Telemetry,
    log: LogView,
    // the whole activity feed of this process, newest first, for the ledger
    feed: Vec<Entry>,
    feed_ver: Option<u64>,
    rows: Vec<Row>,
    // the telemetry and feed versions the rows were built from, and a number that changes with every rebuild
    rows_of: Option<(u64, Option<u64>)>,
    rows_ver: u64,
    details: bool,
    enter: Enter,
    // the peers in the peers box as last drawn, by position, for clicks
    strip: Vec<String>,
    // when this process first saw the session it shows now; None while there is none
    since: Option<Instant>,
}

impl SyncView {
    pub fn new(depth: crate::tui::theme::Depth, now: Instant) -> Self {
        Self {
            vs: ViewState::new(depth, now),
            shown: Buffer::default(),
            from: Buffer::default(),
            sessions: None,
            sessions_at: None,
            logged_in: false,
            load_since: None,
            tel: Telemetry::default(),
            log: LogView::new(now),
            feed: Vec::new(),
            feed_ver: None,
            rows: Vec::new(),
            rows_of: None,
            rows_ver: 0,
            details: false,
            enter: Enter::default(),
            strip: Vec::new(),
            since: None,
        }
    }

    pub fn set_logged_in(&mut self, on: bool) {
        self.logged_in = on;
    }

    // the scope's session: this process's, else one another process runs in the scope's folder
    fn snap<'a>(&self, ui: &Ui<'a>) -> Option<&'a UiSnapshot> {
        ui.snap.or(ui.sess.attached())
    }

    // where the session body goes inside the view's area: the boxes tile all of it
    pub fn session_rect(area: Rect) -> Rect {
        area
    }

    // copies the feed: all of it for the ledger when it changed, and the window the setup scenes' panel shows
    pub fn sync_feed(&mut self, slot: &FeedSlot, snap: &UiSnapshot, area: Rect) {
        if !self.vs.feed.on {
            return;
        }
        let ver = slot.version();
        if self.feed_ver != Some(ver) {
            self.feed = slot.window(None, FEED_MAX);
            self.feed_ver = Some(ver);
        }
        let vs = &mut self.vs;
        let rows = view::body_feed_rows(snap, Self::session_rect(area));
        if vs.feed.needs(rows, ver) {
            let win = slot.window(vs.feed.view, rows);
            vs.feed.set_rows(win, slot.len(), rows, ver);
        }
    }

    // once per frame, before anything draws, so the header badge and the body agree
    pub fn observe(&mut self, ui: &Ui) {
        self.vs.theme = ui.theme;
        self.vs.focused = ui.focused;
        if self.has_session(ui) {
            self.since.get_or_insert(ui.now);
        } else {
            self.since = None;
        }
        if let Some(s) = self.snap(ui) {
            self.vs.observe(s, ui.now, ui.wall_ms);
            self.tel.observe(s, ui.now, ui.wall_ms);
            let len = match s.role {
                Role::Host => s.peers.len(),
                Role::Guest | Role::Peer => s.hosts.len(),
            };
            self.vs.sel = self.vs.sel.min(len.saturating_sub(1));
        }
    }

    // glyph, text and colour of the session badge, when a session is shown anywhere
    pub fn badge(&self, ui: &Ui) -> Option<(&'static str, String, Rgb)> {
        ui.sess
            .own_snap()
            .or(ui.sess.attached())
            .map(|s| view::badge_parts(s, &self.vs))
    }

    // how long the session shown anywhere has run, as this process saw it
    pub fn uptime(&self, now: Instant) -> Option<Duration> {
        self.since.map(|t| now.saturating_duration_since(t))
    }

    pub fn rates(&self) -> (f64, f64) {
        self.vs.rates.total()
    }

    // a pairing, revoke or code card waits for an answer in the session of this process, wherever it belongs
    pub fn prompt_open(&self, ui: &Ui) -> bool {
        ui.sess
            .own_snap()
            .is_some_and(|s| view::prompt_open(s, &self.vs))
    }

    pub fn quitting(&self) -> bool {
        self.vs.quitting
    }

    pub fn set_quitting(&mut self) {
        self.vs.quitting = true;
    }

    pub fn draw_prompts(&self, f: &mut Frame, area: Rect, ui: &Ui) {
        if let Some(s) = ui.sess.own_snap() {
            view::draw_prompts(f, area, s, &self.vs);
        }
    }

    // which card is up, so the shell can dissolve when it changes
    pub fn prompt_scene(&self, ui: &Ui) -> Option<Scene> {
        ui.sess
            .own_snap()
            .filter(|s| view::prompt_open(s, &self.vs))
            .map(|s| view::body_scene(s, &self.vs))
    }

    pub fn draw_tiny(&self, buf: &mut Buffer, area: Rect, ui: &Ui) {
        if let Some(s) = self.snap(ui) {
            view::draw_tiny(buf, area, s, &self.vs);
        }
    }

    pub fn has_session(&self, ui: &Ui) -> bool {
        self.snap(ui).is_some()
    }

    fn act(&mut self, a: Action, fx: &mut Fx) -> bool {
        match a {
            Action::None => false,
            Action::Redraw => true,
            Action::Cmd(c) => {
                fx.push(Effect::Ui(c));
                true
            }
            Action::Open(e) => {
                fx.push(Effect::OpenDiff(e));
                true
            }
            Action::Quit => {
                fx.push(Effect::Quit);
                true
            }
        }
    }

    // the live scenes show the ledger; picking a host, connecting, comparing codes and a diff keep their own screens
    fn ledger_scene(&self, s: &UiSnapshot) -> bool {
        matches!(
            view::body_scene(s, &self.vs),
            Scene::Host | Scene::HostPair(_) | Scene::HostRevoke(_) | Scene::GuestLive
        )
    }

    fn refresh_rows(&mut self, s: &UiSnapshot) {
        let key = (self.tel.version, self.feed_ver);
        if self.rows_of == Some(key) {
            return;
        }
        let feed: &[Entry] = if self.vs.feed.on { &self.feed } else { &[] };
        self.rows = telemetry::ledger(&self.tel, feed, s);
        self.rows_of = Some(key);
        self.rows_ver += 1;
    }

    // the file change behind the selected row, when it can show a diff
    fn openable(&self) -> Option<&Entry> {
        let id = self.log.selected(&self.rows)?.feed?;
        self.feed
            .iter()
            .find(|e| e.id == id)
            .filter(|e| feed::offer(e, true))
    }

    // enter: a change opens its diff, a peer's event filters the ledger to that peer
    fn open_selected(&mut self, s: &UiSnapshot, ui: &Ui, fx: &mut Fx) -> bool {
        if ui.snap.is_some()
            && self.vs.feed.on
            && let Some(e) = self.openable().cloned()
        {
            let f = &mut self.vs.feed;
            f.req += 1;
            f.diff = Some(OpenDiff {
                req: f.req,
                entry: e.clone(),
                body: DiffBody::Loading,
                scroll: 0,
            });
            return self.act(Action::Open(Box::new(e)), fx);
        }
        let Some(peer) = self.log.selected(&self.rows).map(|r| r.peer.clone()) else {
            return false;
        };
        if !s.peers.iter().any(|p| clean(p.name.as_str(), 40) == peer) {
            return false;
        }
        let next = if self.log.peer.as_deref() == Some(peer.as_str()) {
            None
        } else {
            Some(peer)
        };
        self.log.set_peer(next, &self.rows, ui.now, ui.motion);
        true
    }

    fn aim_revoke(&mut self, s: &UiSnapshot) -> bool {
        let named = |n: &str| s.peers.iter().position(|p| clean(p.name.as_str(), 40) == n);
        let target = self
            .log
            .peer
            .as_deref()
            .and_then(named)
            .or_else(|| self.log.selected(&self.rows).and_then(|r| named(&r.peer)))
            .or_else(|| (s.peers.len() == 1).then_some(0));
        match target {
            Some(i) => {
                self.vs.sel = i;
                true
            }
            None => false,
        }
    }

    // keys of the ledger page; false leaves the key to the session and then the shell
    fn ledger_key(&mut self, k: KeyEvent, s: &UiSnapshot, ui: &Ui, fx: &mut Fx) -> bool {
        self.refresh_rows(s);
        let plain = !k
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if !self.log.captures_text() && k.kind == KeyEventKind::Press && plain {
            match k.code {
                KeyCode::Char('i') => {
                    self.details = !self.details;
                    return true;
                }
                KeyCode::Esc if self.details => {
                    self.details = false;
                    return true;
                }
                KeyCode::Enter => return self.open_selected(s, ui, fx),
                _ => {}
            }
        }
        self.log.key(k, &self.rows, ui.now, ui.motion) == LogOut::Handled
    }

    fn ledger_mouse(&mut self, m: &MouseEvent, id: Option<HitId>, s: &UiSnapshot, ui: &Ui) -> bool {
        self.refresh_rows(s);
        let (now, motion) = (ui.now, ui.motion);
        match (m.kind, id) {
            (MouseEventKind::ScrollDown | MouseEventKind::ScrollUp, _) => {
                self.log.wheel(
                    m.kind == MouseEventKind::ScrollDown,
                    &self.rows,
                    now,
                    motion,
                );
                true
            }
            (
                MouseEventKind::Down(MouseButton::Left),
                Some(HitId::Row {
                    list: LEDGER_LIST,
                    index,
                }),
            ) => {
                // selecting only: the shell turns a double click into enter, which opens
                self.log.click(index, &self.rows, now, motion);
                true
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Button(b))) if b >= PEER_ID => {
                let Some(name) = self.strip.get(usize::from(b - PEER_ID)).cloned() else {
                    return false;
                };
                let next = if self.log.peer.as_deref() == Some(name.as_str()) {
                    None
                } else {
                    Some(name)
                };
                self.log.set_peer(next, &self.rows, now, motion);
                true
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Button(b))) => match bar_of(b) {
                Some(BarHit::Search) => {
                    self.log.searching = true;
                    true
                }
                Some(BarHit::Level(l)) => {
                    self.log.set_level(l, &self.rows, now, motion);
                    true
                }
                Some(BarHit::Peer) => {
                    self.log.cycle_peer(&self.rows, now, motion);
                    true
                }
                Some(BarHit::Follow) => {
                    self.log.toggle_follow(&self.rows, now, motion);
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    // the cloud project this scope is, by id when linked
    fn cloud_project(ui: &Ui) -> Option<String> {
        let p = ui.scope.project.as_ref()?;
        p.id.clone()
            .or_else(|| p.mode.as_ref().map(|_| p.name.clone()))
    }

    fn idle_key(&mut self, k: KeyEvent, ui: &Ui, fx: &mut Fx) -> bool {
        if k.kind != KeyEventKind::Press
            || k.modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        if ui.sess.starting_in(ui.scope).is_some() {
            return false;
        }
        if self.session_key(k, ui, fx) {
            return true;
        }
        match k.code {
            KeyCode::Char('h' | 'H') => match ui.scope.root() {
                Some(root) => fx.push(Effect::Start(StartReq::Host {
                    root: root.to_path_buf(),
                })),
                None => fx.toast(Toast::Warn(
                    "open a project with a local folder first".into(),
                )),
            },
            KeyCode::Char('j' | 'J') => fx.push(Effect::Start(StartReq::Join { mount: None })),
            KeyCode::Char('c' | 'C') => {
                match (ui.scope.root(), ui.scope.project.as_ref(), self.logged_in) {
                    (_, _, false) => fx.toast(Toast::Warn(
                        "sign in to proj cloud first (5, then l)".into(),
                    )),
                    _ if Self::cloud_mode(ui) => fx.toast(Toast::Warn(
                        "proj cloud already serves this project: mount it with m".into(),
                    )),
                    (Some(root), _, true) => fx.push(Effect::StartCloud(CloudStart::Host {
                        root: root.to_path_buf(),
                        name: ui.scope.name().unwrap_or_default().to_owned(),
                    })),
                    (None, Some(p), true) => fx.push(ask_folder(Purpose::Host, p)),
                    (None, None, true) => fx.toast(Toast::Warn(
                        "open a project first (1 on the dashboard)".into(),
                    )),
                }
            }
            KeyCode::Char('m' | 'M') => match (
                Self::cloud_project(ui),
                ui.scope.project.as_ref(),
                self.logged_in,
            ) {
                (_, _, false) => fx.toast(Toast::Warn(
                    "sign in to proj cloud first (5, then l)".into(),
                )),
                (Some(_), Some(p), true) => fx.push(ask_folder(Purpose::Mount, p)),
                _ => fx.toast(Toast::Warn(
                    "this folder is not linked to a cloud project".into(),
                )),
            },
            _ => return false,
        }
        true
    }

    // s stops the session of this console (after asking), o opens the project of one that runs in the background
    fn session_key(&mut self, k: KeyEvent, ui: &Ui, fx: &mut Fx) -> bool {
        let Some(own) = ui.sess.own() else {
            return false;
        };
        match k.code {
            KeyCode::Char('s' | 'S') if !own.stopping => {
                let what = match (own.snap.role, &own.snap.mount) {
                    (Role::Guest | Role::Peer, Some(m)) => {
                        format!("unmounts {} and stops the session", short_path(m, 60))
                    }
                    (Role::Guest | Role::Peer, None) => "stops joining".to_owned(),
                    (Role::Host, _) => "stops serving the project to its guests".to_owned(),
                };
                fx.push(Effect::Modal(Modal::Confirm {
                    title: format!("Stop {}", clean(&own.label(), 40)),
                    body: format!("this {what}. the console stays open."),
                    yes: Box::new(Effect::StopSession),
                }));
                true
            }
            KeyCode::Char('o' | 'O') if ui.snap.is_none() => {
                fx.push(Effect::All(vec![
                    Effect::OpenProject(own.project_ref()),
                    Effect::Go(crate::tui::app::route::Route::Sync),
                ]));
                true
            }
            _ => false,
        }
    }

    // a project proj cloud stores and serves itself, which no machine hosts
    fn cloud_mode(ui: &Ui) -> bool {
        let known = ui.sess.presence.cloud.as_ref().map(|c| c.mode.as_str());
        known.or(ui.scope.project.as_ref().and_then(|p| p.mode.as_deref())) == Some("cloud")
    }

    fn want_sessions(&mut self, ui: &Ui, fx: &mut Fx) {
        let Some(id) = ui.scope.project.as_ref().and_then(|p| p.id.clone()) else {
            return;
        };
        if !self.logged_in || self.snap(ui).is_some() {
            return;
        }
        let other = self.sessions.as_ref().is_some_and(|(sid, _)| *sid != id);
        let stale = other
            || self
                .sessions_at
                .is_none_or(|t| ui.wall_ms.saturating_sub(t) > SESSION_STALE_MS);
        if stale {
            self.sessions_at = Some(ui.wall_ms);
            fx.push(Effect::Cloud(CloudReq::Sessions(id)));
        }
    }

    // who hosts the project, as one headline
    fn hosted(ui: &Ui) -> Hosted {
        ui.sess.presence.hosted(ui.sess.machine_id.as_deref())
    }

    // the key that fits what is known: join whoever hosts it, else host it from here or on proj cloud
    fn primary(ui: &Ui, logged_in: bool) -> char {
        match Self::hosted(ui) {
            Hosted::Machine {
                link: Link::Lan, ..
            } => 'j',
            Hosted::Cloud { .. } | Hosted::Machine { mine: false, .. }
                if logged_in && Self::cloud_project(ui).is_some() =>
            {
                'm'
            }
            _ if ui.scope.root().is_some() => 'h',
            _ if logged_in && Self::cloud_mode(ui) && Self::cloud_project(ui).is_some() => 'm',
            _ => 'c',
        }
    }

    // the ways to start, the one that fits first, each with what it needs when it cannot start yet
    fn start_keys(&self, ui: &Ui) -> Vec<(&'static str, String, Option<&'static str>)> {
        let root = ui.scope.root().is_some();
        let cloud = Self::cloud_project(ui).is_some();
        let hosted = Self::hosted(ui);
        let join = match &hosted {
            Hosted::Machine {
                name,
                link: Link::Lan,
                ..
            } => format!("join {} on this network", clean(name, 30)),
            Hosted::Unpaired { fpr, .. } => format!("join unpaired host {fpr} on this network"),
            _ => "join a host on this network".to_owned(),
        };
        let mount = match &hosted {
            Hosted::Cloud { .. }
            | Hosted::Machine {
                link: Link::Relay, ..
            } => "mount it from proj cloud",
            _ => "mount from proj cloud",
        };
        let cloud_host = if !self.logged_in {
            Some("sign in first")
        } else if ui.scope.project.is_none() {
            Some("open a project first")
        } else if Self::cloud_mode(ui) {
            Some("proj cloud serves it already")
        } else {
            None
        };
        let mut v = vec![
            (
                "h",
                "host here".to_owned(),
                (!root).then_some("needs a local folder"),
            ),
            ("j", join, None),
            ("c", "host on proj cloud".to_owned(), cloud_host),
            (
                "m",
                mount.to_owned(),
                if !cloud {
                    Some("not a cloud project")
                } else if !self.logged_in {
                    Some("sign in first")
                } else {
                    None
                },
            ),
        ];
        let first = Self::primary(ui, self.logged_in).to_string();
        if let Some(i) = v.iter().position(|(k, _, _)| *k == first) {
            let p = v.remove(i);
            v.insert(0, p);
        }
        v
    }

    // the headline under the status: who serves the project and what the best next step is
    fn hosted_detail(hosted: &Hosted, ui: &Ui) -> String {
        let now = ui.wall_ms / 1000;
        let since = |s: &Option<u64>| {
            s.map(|t| format!(" since {}", rel_time(t, now)))
                .unwrap_or_default()
        };
        match hosted {
            Hosted::Cloud { guests: 0 } => {
                "proj cloud serves it, so it is always there to mount".into()
            }
            Hosted::Cloud { guests } => format!(
                "proj cloud serves it to {guests} connected {}",
                if *guests == 1 { "machine" } else { "machines" }
            ),
            Hosted::Machine {
                link: Link::Lan,
                since: s,
                ..
            } => format!("seen on this network{}: join it to mount it here", since(s)),
            Hosted::Unpaired { since: s, .. } => format!(
                "advertised on this network{}, not paired with this machine: joining asks you to confirm its code first",
                since(s)
            ),
            Hosted::Machine {
                mine: true,
                since: s,
                ..
            } => format!(
                "served through proj cloud by another session of this machine{}",
                since(s)
            ),
            Hosted::Machine { since: s, .. } => {
                format!("served through proj cloud{}: mount it to join", since(s))
            }
            Hosted::Nobody => {
                "no machine and not proj cloud: host it here so guests can mount it".into()
            }
            Hosted::Unknown => "asking proj cloud and looking on this network".into(),
        }
    }

    fn draw_idle(&self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let t = ui.theme;
        let mut map = HitMap::default();
        if let Some(st) = ui.sess.starting_in(ui.scope) {
            let mut c = LoadCard::new(st.what.clone(), st.since);
            c.steps = vec![
                ("requested", StepState::Done),
                ("connect", StepState::Active),
                ("session", StepState::Todo),
            ];
            (c.done, c.total, c.unit) = (1, 3, "steps");
            c.draw(f, area, &t, ui.now);
            return map;
        }
        let g = glyphs(&t);
        let rows = self
            .sessions
            .as_ref()
            .filter(|(id, _)| ui.scope.project.as_ref().and_then(|p| p.id.as_ref()) == Some(id))
            .map(|(_, r)| r.as_slice())
            .unwrap_or(&[]);
        let hosted = Self::hosted(ui);
        let hosts = ui.sess.presence.hosts(ui.sess.machine_id.as_deref());
        let bg = ui.sess.background(ui.scope);
        let ended = ui.sess.ended_in(ui.scope).and_then(|e| e.error.clone());
        let keys = self.start_keys(ui);
        let size = f.area();
        let bp = Breakpoint::of(size.width, size.height);
        let lines = 5 + u16::from(bg.is_some()) + u16::from(ended.is_some());
        let bands = idle_bands(
            bp,
            area.height,
            lines,
            keys.len() as u16,
            hosts.len(),
            rows.len(),
        );
        let none = if t.ascii { "-" } else { "—" };
        let buf = f.buffer_mut();
        for (pane, r) in tile(area, &bands) {
            match pane {
                Idle::Session => {
                    let inner = Panel::new("Session")
                        .meta("lan · relay · cloud")
                        .draw(buf, r, &t);
                    let mut out: Vec<Spans> = vec![
                        vec![
                            (format!("{} ", g.on), hosted.tone().style(&t)),
                            (hosted.title(), t.bold),
                        ],
                        vec![(Self::hosted_detail(&hosted, ui), t.dim)],
                    ];
                    if let Some(o) = &bg {
                        let st = o.state();
                        let text = format!(
                            "{} syncs in the background: {}",
                            clean(&o.label(), 40),
                            st.detail(ui.wall_ms)
                        );
                        let room = usize::from(inner.width).saturating_sub(2);
                        // the keys go when the sentence would be cut for them
                        let with_keys =
                            room >= BG_KEYS_W + BG_TEXT_MIN || str_width(&text) + BG_KEYS_W <= room;
                        let text_room = if with_keys { room - BG_KEYS_W } else { room };
                        let mut line: Spans = vec![
                            (format!("{} ", g.on), st.tone().style(&t)),
                            (ds::fit(&t, &text, text_room), t.text),
                        ];
                        if with_keys {
                            line.extend([
                                ("   o".into(), t.key),
                                (" open it".into(), t.dim),
                                ("   s".into(), t.key),
                                (" stop it".into(), t.dim),
                            ]);
                        }
                        out.push(line);
                    }
                    if let Some(e) = &ended {
                        out.push(vec![
                            (format!("{} ", g.off), t.err),
                            (format!("the last session ended: {}", clean(e, 120)), t.err),
                        ]);
                    }
                    out.push(Vec::new());
                    let mode = ui
                        .sess
                        .presence
                        .cloud
                        .as_ref()
                        .map(|c| c.mode.clone())
                        .or_else(|| ui.scope.project.as_ref().and_then(|p| p.mode.clone()));
                    for (label, value) in
                        [("mode", mode.as_deref().unwrap_or(none)), ("mount", none)]
                    {
                        out.push(vec![
                            (format!("{label:<w$} ", w = LABEL_W), t.dim),
                            (value.to_owned(), t.text),
                        ]);
                    }
                    for (k, line) in out.iter().enumerate().take(usize::from(inner.height)) {
                        put_spans(buf, inner.x, inner.y + k as u16, inner.right(), line);
                    }
                }
                Idle::Start => {
                    let body = Panel::new("Start a session").focused(true).draw(buf, r, &t);
                    for (i, (k, v, why)) in keys.iter().enumerate().take(usize::from(body.height)) {
                        let y = body.y + i as u16;
                        let on = why.is_none();
                        let label_room =
                            usize::from(body.width.saturating_sub(3)).saturating_sub(str_width(k));
                        let end = ds::button(
                            buf,
                            body.x + 1,
                            y,
                            k,
                            &ds::fit(&t, v, label_room),
                            i == 0 && on,
                            body.right(),
                            &t,
                        );
                        if !on {
                            for cx in body.x..end.min(body.right()) {
                                buf[(cx, y)].set_style(t.faint);
                            }
                        }
                        // the note shows whole or not at all
                        if let Some(why) = why
                            && end + 2 + str_width(why) as u16 <= body.right()
                        {
                            put(buf, end + 2, y, why, body.right(), t.faint);
                        }
                    }
                }
                Idle::Hosts => {
                    let body = Panel::new("Hosts")
                        .count(hosts.len())
                        .meta("found")
                        .draw(buf, r, &t);
                    Self::hosts_table(buf, body, &hosts, ui, &t);
                }
                Idle::CloudSessions => {
                    let body = Panel::new("Cloud sessions")
                        .count(rows.len())
                        .meta("live")
                        .draw(buf, r, &t);
                    Self::sessions_table(buf, body, rows, &t);
                }
                Idle::Peers => {
                    let body = Panel::new("Peers").count(0).draw(buf, r, &t);
                    empty(
                        buf,
                        body,
                        "no peers yet",
                        "they show once a session starts",
                        &t,
                    );
                }
                Idle::Transfers => {
                    let body = Panel::new("Transfers")
                        .meta("this session")
                        .draw(buf, r, &t);
                    empty(buf, body, "nothing transferred yet", "", &t);
                }
            }
            map.part(r);
        }
        map
    }

    fn hosts_table(buf: &mut Buffer, body: Rect, hosts: &[Hosted], ui: &Ui, t: &Theme) {
        let cols = [
            Col::flex("MACHINE", 14),
            Col::fixed("VIA", 8, 1),
            Col::fixed("SINCE", 14, 2),
        ];
        let now = ui.wall_ms / 1000;
        let body_rows: Vec<Vec<Txt>> = hosts
            .iter()
            .map(|h| match h {
                Hosted::Cloud { guests } => vec![
                    Txt::new("proj cloud".to_owned(), t.text),
                    Txt::new("cloud".to_owned(), t.info),
                    Txt::new(format!("{guests} guests"), t.dim),
                ],
                Hosted::Machine {
                    name,
                    link,
                    since,
                    mine,
                } => vec![
                    Txt::new(
                        if *mine {
                            format!("{} (this machine)", clean(name, 40))
                        } else {
                            clean(name, 40)
                        },
                        t.text,
                    ),
                    Txt::new(
                        link.word().to_owned(),
                        if *link == Link::Lan { t.ok } else { t.info },
                    ),
                    Txt::new(
                        since.map_or_else(|| "-".to_owned(), |s| rel_time(s, now)),
                        t.dim,
                    ),
                ],
                Hosted::Unpaired { fpr, since } => vec![
                    Txt::new(format!("unpaired host {fpr}"), t.warn),
                    Txt::new(Link::Lan.word().to_owned(), t.ok),
                    Txt::new(
                        since.map_or_else(|| "-".to_owned(), |s| rel_time(s, now)),
                        t.dim,
                    ),
                ],
                Hosted::Nobody | Hosted::Unknown => Vec::new(),
            })
            .collect();
        table(
            buf,
            body,
            &cols,
            &body_rows,
            TableView {
                top: 0,
                bar_row: None,
                focused: false,
            },
            t,
        );
    }

    fn sessions_table(buf: &mut Buffer, body: Rect, rows: &[SessionRow], t: &Theme) {
        let cols = [
            Col::flex("MACHINE", 10),
            Col::fixed("USER", 18, 3),
            Col::fixed("ROLE", 7, 2),
            Col::fixed("VIA", 7, 1),
            Col::fixed("RTT", 8, 4).right(),
        ];
        let body_rows: Vec<Vec<Txt>> = rows
            .iter()
            .map(|s| {
                let rtt = s
                    .rtt_us
                    .map_or("-".to_owned(), |u| format!("{} ms", u / 1000));
                vec![
                    Txt::new(clean(&s.machine, 40), t.text),
                    Txt::new(clean(&s.user, 40), t.dim),
                    Txt::new(clean(&s.role, 12), t.dim),
                    Txt::new(
                        clean(&s.via, 12),
                        if s.via == "direct" { t.ok } else { t.info },
                    ),
                    Txt::new(rtt, t.dim),
                ]
            })
            .collect();
        table(
            buf,
            body,
            &cols,
            &body_rows,
            TableView {
                top: 0,
                bar_row: None,
                focused: false,
            },
            t,
        );
    }

    // one sentence on how the session is doing: the dot or spinner, its style and the words
    fn sentence(&self, s: &UiSnapshot, ui: &Ui, t: &Theme) -> (&'static str, Style, String) {
        let g = glyphs(t);
        let period = if ui.now.saturating_duration_since(self.vs.active_at) >= anim::IDLE_AFTER {
            anim::SPIN_IDLE
        } else {
            anim::SPIN
        };
        let i = anim::spin_index(self.vs.epoch, ui.now, period);
        let spin = if t.ascii {
            ["|", "/", "-", "\\"][i % 4]
        } else {
            anim::SPINNER[i]
        };
        if self.vs.quitting {
            return (spin, t.warn, "Stopping the session.".to_owned());
        }
        let project = s
            .project
            .as_ref()
            .map_or_else(|| "this project".to_owned(), |p| clean(p.as_str(), 40));
        let via = carrier(s).map(|c| format!(" {c}")).unwrap_or_default();
        match s.role {
            Role::Host => {
                let count =
                    |f: fn(&ConnState) -> bool| s.peers.iter().filter(|p| f(&p.state)).count();
                let live = count(|st| matches!(st, ConnState::Live));
                let syncing = count(|st| matches!(st, ConnState::Syncing { .. }));
                let pairing = count(|st| matches!(st, ConnState::Pairing { .. }));
                let pending: u64 = s.io.iter().map(|p| u64::from(p.pending)).sum::<u64>()
                    + u64::from(s.stats.inject_backlog);
                let mut text = match live {
                    0 => format!("Hosting {project}{via}, waiting for guests."),
                    1 => format!("Hosting {project}{via} for 1 machine."),
                    n => format!("Hosting {project}{via} for {n} machines."),
                };
                let tail = if syncing > 0 {
                    Some(format!("{syncing} catching up."))
                } else if pending > 0 {
                    Some(format!("{} changes queued.", fmt_count(pending)))
                } else if s.stats.hash_pending > 0 {
                    Some(format!(
                        "{} files to hash.",
                        fmt_count(u64::from(s.stats.hash_pending))
                    ))
                } else {
                    None
                };
                let calm = tail.is_none() && live > 0;
                match (tail, live) {
                    (Some(x), _) => text = format!("{text} {x}"),
                    (None, 1..) => text.push_str(" Everything is in sync."),
                    _ => {}
                }
                if pairing > 0 {
                    text = format!("{text} {pairing} asking to pair.");
                }
                match (live, calm) {
                    (0, _) => (spin, t.dim, text),
                    (_, true) => (g.on, t.ok, text),
                    _ => (g.on, t.warn, text),
                }
            }
            Role::Guest | Role::Peer => {
                let host = s
                    .peers
                    .first()
                    .map(|p| clean(p.name.as_str(), 40))
                    .or_else(|| s.host_addr.as_deref().map(|a| clean(a, 60)))
                    .unwrap_or_else(|| "the host".to_owned());
                let rtt = s
                    .peers
                    .first()
                    .filter(|p| p.rtt_us > 0)
                    .map(|p| format!(" ({})", fmt_rtt(p.rtt_us)))
                    .unwrap_or_default();
                let at = s
                    .mount
                    .as_deref()
                    .map(|m| format!(", mounted at {}", short_path(m, 50)))
                    .unwrap_or_default();
                let head = format!("Joined {project} from {host}{via}{rtt}{at}.");
                if let State::Degraded {
                    why, retry_at_ms, ..
                } = session::derive(s, false)
                {
                    let retry = retry_at_ms
                        .map(|a| format!(" in {}s", a.saturating_sub(ui.wall_ms).div_ceil(1000)))
                        .unwrap_or_default();
                    return (
                        g.off,
                        t.err,
                        format!(
                            "Lost the link to {host}: {}. Reconnecting{retry}; the mount waits until it is back.",
                            clean(&why, 80)
                        ),
                    );
                }
                match view::phase(s) {
                    Phase::Warm => (
                        g.on,
                        t.warn,
                        format!(
                            "{head} Warming the cache: {} of {} files.",
                            fmt_count(s.guest.prefetch_done),
                            fmt_count(s.guest.prefetch_total)
                        ),
                    ),
                    _ if s.guest.inflight > 0 => (
                        g.on,
                        t.warn,
                        format!("{head} {} fetches in flight.", s.guest.inflight),
                    ),
                    _ => (g.on, t.ok, format!("{head} Everything is in sync.")),
                }
            }
        }
    }

    fn peer_items(s: &UiSnapshot, live: bool, t: &Theme) -> Vec<PeerItem> {
        let g = glyphs(t);
        let waiting = if t.ascii { "o" } else { "◌" };
        s.peers
            .iter()
            .map(|p| {
                let name = clean(p.name.as_str(), 40);
                let (glyph, style) = match &p.state {
                    ConnState::Live => (g.on, t.ok),
                    ConnState::Pairing { .. } => (waiting, t.warn),
                    ConnState::Disconnected { .. } => (g.off, t.err),
                    _ => (waiting, t.info),
                };
                let mut details = Vec::new();
                match &p.state {
                    ConnState::Pairing { sas } => {
                        details.push(format!("pairing {}", view::sas_text(sas)));
                        if live && s.role == Role::Host {
                            details.push("a accept  r reject".to_owned());
                        }
                    }
                    ConnState::Disconnected { .. } => details.push("offline".to_owned()),
                    ConnState::Syncing { done, total } if *total > 0 => details.push(format!(
                        "syncing {}%",
                        (done.saturating_mul(100) / total).min(100)
                    )),
                    ConnState::Live => {
                        let (via, _) = view::path_word(s.path_of(&p.fpr), t);
                        details.push(if p.rtt_us > 0 {
                            format!("{via} {}", fmt_rtt(p.rtt_us))
                        } else {
                            via.to_owned()
                        });
                    }
                    st => details.push(telemetry::state_word(st).to_owned()),
                }
                let claim = match s.role {
                    Role::Host => s
                        .claim_by
                        .as_deref()
                        .is_some_and(|c| clean(c, 40) == name)
                        .then(|| "git claim".to_owned()),
                    Role::Guest | Role::Peer => match &s.git {
                        GitUi::Held => Some("git claim yours".to_owned()),
                        GitUi::Busy(who) => Some(format!("claim: {}", clean(who, 24))),
                        GitUi::Off | GitUi::Free => None,
                    },
                };
                details.extend(claim);
                if let Some(io) = s.io.iter().find(|x| x.id == p.id).filter(|x| x.pending > 0) {
                    details.push(format!("{} pending", fmt_count(u64::from(io.pending))));
                }
                PeerItem {
                    glyph,
                    style,
                    name,
                    details,
                }
            })
            .collect()
    }

    fn draw_metrics(&self, buf: &mut Buffer, r: Rect, per_row: usize, s: &UiSnapshot, t: &Theme) {
        let vals = Metrics::values(s);
        let cw = r.width / per_row.max(1) as u16;
        for (i, label) in METRICS.iter().enumerate() {
            let (row, col) = ((i / per_row) as u16, (i % per_row) as u16);
            let cell = Rect::new(
                r.x + col * cw,
                r.y + row * (3 + ROW_GAP),
                cw.saturating_sub(1),
                3,
            )
            .intersection(r);
            let value = if matches!(i, 1 | 2) {
                fmt_bytes(vals[i])
            } else {
                fmt_count(vals[i])
            };
            let st = if i == 6 && vals[i] > 0 { t.err } else { t.bold };
            ds::metric(buf, cell, label, &value, st, &self.tel.metrics.hist[i], t);
        }
    }

    // one peer per row, each clickable to filter the ledger; the rest are counted when the rows run out
    fn draw_peers(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        s: &UiSnapshot,
        live: bool,
        t: &Theme,
        map: &mut HitMap,
    ) {
        self.strip.clear();
        if r.height == 0 || r.width == 0 {
            return;
        }
        let items = Self::peer_items(s, live, t);
        if items.is_empty() {
            let (none, hint) = if s.role == Role::Host {
                ("no guests yet", "they show once one connects")
            } else {
                ("not connected", "the host shows once the link is up")
            };
            empty(buf, r, none, hint, t);
            return;
        }
        let rows = usize::from(r.height);
        let total = items.len();
        let shown = if total > rows && rows > 1 {
            rows - 1
        } else {
            rows.min(total)
        };
        for (i, it) in items.into_iter().take(shown.min(PEERS_MAX)).enumerate() {
            let y = r.y + i as u16;
            let mut spans: Spans = vec![
                (format!("{} ", it.glyph), it.style),
                (it.name.clone(), t.text),
            ];
            spans.extend(it.details.iter().map(|d| (format!("  {d}"), t.dim)));
            put_spans(buf, r.x, y, r.right(), &spans);
            map.push(
                Rect::new(r.x, y, r.width, 1),
                HitId::Button(PEER_ID + i as u8),
            );
            self.strip.push(it.name);
        }
        if shown < total && shown < rows {
            put(
                buf,
                r.x,
                r.y + shown as u16,
                &format!("+{} more", total - shown),
                r.right(),
                t.faint,
            );
        }
    }

    // the metrics as a strip when they fit, else one labelled row each as far as the height goes
    fn draw_transfers(&self, buf: &mut Buffer, r: Rect, s: &UiSnapshot, t: &Theme) {
        if r.height == 0 || r.width == 0 {
            return;
        }
        if r.height >= metrics_height(r.width) {
            self.draw_metrics(buf, r, metric_cols(r.width), s, t);
            return;
        }
        let vals = Metrics::values(s);
        for (i, label) in METRICS.iter().enumerate().take(usize::from(r.height)) {
            let value = if matches!(i, 1 | 2) {
                fmt_bytes(vals[i])
            } else {
                fmt_count(vals[i])
            };
            let st = if i == 6 && vals[i] > 0 { t.err } else { t.text };
            ds::kv(
                buf,
                r.x,
                r.y + i as u16,
                r.right(),
                KvRow {
                    label,
                    label_w: LABEL_W,
                    value: &value,
                    style: st,
                },
                t,
            );
        }
    }

    // the filter line, a rule, then the rows
    fn draw_log(&mut self, buf: &mut Buffer, r: Rect, s: &UiSnapshot, ui: &Ui, map: &mut HitMap) {
        if r.height == 0 {
            return;
        }
        let t = ui.theme;
        map.push(r, HitId::Scroll(LEDGER_AREA));
        let g = glyphs(&t);
        let bar = Rect::new(r.x, r.y, r.width, 1);
        let (cursor, hits) = self.log.draw_bar(buf, bar, &t);
        map.cursor = cursor;
        for (hr, h) in hits {
            map.push(hr, HitId::Button(bar_id(h)));
        }
        if r.height > 1 {
            for x in r.x..r.right() {
                put(buf, x, r.y + 1, g.rule, r.right(), t.faint);
            }
        }
        let list = Rect::new(r.x, r.y + 2, r.width, r.height.saturating_sub(2)).intersection(r);
        self.log.sync(&self.rows, self.rows_ver, ui.now, ui.motion);
        let pairing = s
            .pairing
            .as_ref()
            .filter(|_| s.role == Role::Host && ui.snap.is_some())
            .map(|p| clean(p.name.as_str(), 40));
        let (top, shown) = self.log.draw(
            buf,
            list,
            &self.rows,
            pairing.as_deref(),
            ui.now,
            ui.focused,
            &t,
        );
        for k in 0..shown {
            map.push(
                Rect::new(list.x, list.y + k as u16, list.width, 1),
                HitId::Row {
                    list: LEDGER_LIST,
                    index: top + k,
                },
            );
        }
    }

    fn draw_ledger(
        &mut self,
        f: &mut Frame,
        page: Rect,
        s: &UiSnapshot,
        ui: &Ui,
        map: &mut HitMap,
    ) {
        let t = ui.theme;
        let (now, motion) = (ui.now, ui.motion);
        self.refresh_rows(s);
        self.enter.begin(now);
        let size = f.area();
        let bp = Breakpoint::of(size.width, size.height);
        let actions = self.actions(s, ui);
        let transfers_w = if bp == Breakpoint::Compact {
            page.width
        } else {
            page.width - page.width / 3
        };
        // the strip gets exactly its rows where the screen is tall enough to leave the ledger most of the height
        let transfers = if page.height >= 32 {
            let box_rows = ds::panel::BORDER_ROWS;
            let strip = Panel::inner(Rect::new(0, 0, transfers_w, box_rows)).width;
            (box_rows + metrics_height(strip), 0)
        } else {
            (6, 1)
        };
        let bands = live_bands(bp, actions.len() as u16, transfers);
        let (glyph, gst, text) = self.sentence(s, ui, &t);
        let facts = Self::facts(s, &t);
        let buf = f.buffer_mut();
        self.strip.clear();
        for (i, (pane, r)) in tile(page, &bands).into_iter().enumerate() {
            match pane {
                Live::Session => {
                    let meta = if s.role == Role::Host {
                        "host"
                    } else {
                        "guest"
                    };
                    let inner = Panel::new("Session").meta(meta).draw(buf, r, &t);
                    if inner.height > 0 {
                        let right = inner.right();
                        let x = put(buf, inner.x, inner.y, glyph, right, gst);
                        put(
                            buf,
                            x + 1,
                            inner.y,
                            &ds::fit(&t, &text, usize::from(right.saturating_sub(x + 1))),
                            right,
                            t.text,
                        );
                    }
                    if inner.height > 2 {
                        let rest = Rect::new(inner.x, inner.y + 2, inner.width, inner.height - 2);
                        Self::draw_facts(buf, rest, &facts, &t);
                    }
                }
                Live::Actions => {
                    let inner = Panel::new("Actions").draw(buf, r, &t);
                    for (k, (key, what)) in
                        actions.iter().enumerate().take(usize::from(inner.height))
                    {
                        let y = inner.y + k as u16;
                        if key.is_empty() {
                            put(buf, inner.x, y, what, inner.right(), t.dim);
                        } else {
                            ds::button(buf, inner.x + 1, y, key, what, false, inner.right(), &t);
                        }
                    }
                }
                Live::Peers => {
                    let inner = Panel::new("Peers").count(s.peers.len()).draw(buf, r, &t);
                    self.draw_peers(buf, inner, s, ui.snap.is_some(), &t, map);
                }
                Live::Transfers => {
                    let inner = Panel::new("Transfers")
                        .meta("this session")
                        .draw(buf, r, &t);
                    self.draw_transfers(buf, inner, s, &t);
                }
                Live::Ledger => {
                    let inner = Panel::new("Ledger")
                        .count(self.rows.len())
                        .meta("newest first")
                        .focused(true)
                        .draw(buf, r, &t);
                    self.draw_log(buf, inner, s, ui, map);
                }
            }
            map.part(r);
            ds::appear(buf, r, self.enter.at(i, now, motion), motion, &t);
        }
        if self.details {
            self.draw_details(f, page, s, &t);
        }
    }

    // the keys that act on the session itself, as the actions box lists them
    fn actions(&self, s: &UiSnapshot, ui: &Ui) -> Vec<(&'static str, &'static str)> {
        let mut v = Vec::new();
        if ui.snap.is_none() {
            return vec![("", "attached to another console's session, read only")];
        }
        if ui.sess.own().is_some_and(|o| !o.stopping) {
            v.push(("s", "stop the session"));
        }
        v.push(("i", "session details"));
        if s.role == Role::Host && !s.peers.is_empty() {
            v.push(("x", "revoke a guest"));
        }
        if s.role == Role::Guest && s.git == GitUi::Held {
            v.push(("g", "release the git claim"));
        }
        v
    }

    // the session facts, queues and caches over the ledger, until i or esc
    fn draw_details(&self, f: &mut Frame, area: Rect, s: &UiSnapshot, t: &Theme) {
        let facts = Self::facts(s, t);
        let queues = telemetry::queue_items(s, t);
        let hs = [
            2 + facts.len() as u16,
            2 + queues.len() as u16,
            2 + telemetry::caches_height(s),
        ];
        let h = hs.iter().sum::<u16>() + 2 * ROW_GAP + ROW_GAP + 1 + 2;
        let w = area.width.saturating_sub(4).clamp(30, 100);
        let inner = ds::card(f, area, w, h.min(area.height), "Session details", t);
        let buf = f.buffer_mut();
        let rects = ds::stack(inner.x, inner.y, inner.width, &hs, ROW_GAP);
        let b = Panel::new("Session").draw(buf, rects[0].intersection(inner), t);
        Self::draw_facts(buf, b, &facts, t);
        let b = Panel::new("Queues").draw(buf, rects[1].intersection(inner), t);
        telemetry::draw_queues(buf, b, s, t);
        let b = Panel::new("Caches").draw(buf, rects[2].intersection(inner), t);
        telemetry::draw_caches(buf, b, s, t);
        if inner.height > 0 {
            put(
                buf,
                inner.x,
                inner.bottom() - 1,
                "esc close",
                inner.right(),
                t.dim,
            );
        }
    }

    fn facts(s: &UiSnapshot, t: &Theme) -> Vec<(&'static str, String, Style)> {
        let mut v = Vec::new();
        let role = match s.role {
            Role::Host => "host",
            Role::Guest | Role::Peer => "guest",
        };
        v.push(("role", role.to_owned(), t.text));
        if let Some(p) = &s.project {
            v.push(("project", clean(p.as_str(), 60), t.bold));
        }
        if let Some(a) = &s.host_addr {
            v.push(("address", clean(a, 80), t.text));
        }
        if let Some(l) = s.listen {
            v.push(("listening", l.to_string(), t.text));
        }
        if let Some(p) = s.root.as_ref().or(s.mount.as_ref()) {
            v.push((
                if s.root.is_some() { "root" } else { "mount" },
                ds::mid_trunc(&p.to_string_lossy(), 60),
                t.text,
            ));
        }
        let (claim, cst) = telemetry::claim_text(s, t);
        v.push(("git claim", claim, cst));
        let r = s.remote;
        if r != crate::tui::RemoteCounts::default() {
            v.push((
                "remote",
                format!(
                    "{} jobs here · {} sessions in · {} out",
                    r.jobs, r.incoming, r.outgoing
                ),
                t.text,
            ));
        }
        if s.stats.skew_ms != 0 {
            v.push((
                "clock skew",
                format!("{} ms", s.stats.skew_ms),
                if s.stats.skew_ms.unsigned_abs() >= 1000 {
                    t.err
                } else {
                    t.text
                },
            ));
        }
        for p in &s.paths {
            let who = p
                .peer
                .and_then(|f| s.peers.iter().find(|x| x.fpr == f))
                .or(s.peers.first())
                .map_or_else(|| "host".to_owned(), |x| clean(x.name.as_str(), 24));
            let (up, good) = telemetry::upgrade_word(p);
            v.push((
                "path",
                format!("{who}: {} · upgrade {up}", view::path_word(Some(p), t).0),
                if good { t.ok } else { t.text },
            ));
        }
        v
    }

    fn draw_facts(buf: &mut Buffer, r: Rect, items: &[(&'static str, String, Style)], t: &Theme) {
        let two = r.width >= 96;
        let per = if two {
            items.len().div_ceil(2)
        } else {
            items.len()
        };
        let colw = if two {
            (r.width - ds::GUTTER) / 2
        } else {
            r.width
        };
        for (i, (k, v, st)) in items.iter().enumerate() {
            let (c, row) = (i / per.max(1), i % per.max(1));
            if row >= usize::from(r.height) {
                continue;
            }
            let x = r.x + c as u16 * (colw + ds::GUTTER);
            ds::kv(
                buf,
                x,
                r.y + row as u16,
                x + colw,
                KvRow {
                    label: k,
                    label_w: 11,
                    value: v,
                    style: *st,
                },
                t,
            );
        }
    }

    fn ledger_hints(&self, s: &UiSnapshot) -> Vec<(&'static str, &'static str)> {
        if self.log.captures_text() {
            return self.log.hint_keys();
        }
        if self.details {
            return vec![("esc", "close"), ("i", "details")];
        }
        let mut v = Vec::new();
        if s.role == Role::Guest && s.git == GitUi::Held {
            v.push(("g", "release claim"));
        }
        if self.openable().is_some() {
            v.push(("enter", "open"));
        }
        v.extend(self.log.hint_keys());
        if s.role == Role::Host && !s.peers.is_empty() {
            v.push(("x", "revoke"));
        }
        v
    }
}

impl View for SyncView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        self.vs.theme = ui.theme;
        self.vs.focused = ui.focused;
        let in_process = ui.snap.is_some();
        match msg {
            Msg::Key(k) => {
                if let Some(s) = ui.snap {
                    self.vs.touch(ui.now);
                    let prompt = view::prompt_open(s, &self.vs);
                    if !prompt && !self.vs.quitting && self.ledger_scene(s) {
                        if self.ledger_key(*k, s, ui, fx) {
                            return true;
                        }
                        if k.kind == KeyEventKind::Press
                            && matches!(k.code, KeyCode::Char('x' | 'X'))
                            && s.role == Role::Host
                            && !s.peers.is_empty()
                            && !self.aim_revoke(s)
                        {
                            fx.toast(Toast::Warn(
                                "select a guest's event or filter to a guest (p), then x".into(),
                            ));
                            return true;
                        }
                    }
                    if !prompt
                        && !self.log.captures_text()
                        && matches!(k.code, KeyCode::Char('s' | 'S'))
                        && k.kind == KeyEventKind::Press
                        && self.session_key(*k, ui, fx)
                    {
                        return true;
                    }
                    let a = on_key(*k, s, &mut self.vs);
                    return self.act(a, fx);
                }
                // a card of a session that runs for another project still takes its answer here
                if let Some(s) = ui
                    .sess
                    .own_snap()
                    .filter(|s| view::prompt_open(s, &self.vs))
                {
                    let a = on_key(*k, s, &mut self.vs);
                    return self.act(a, fx);
                }
                if let Some(s) = ui.sess.attached().cloned() {
                    return self.ledger_scene(&s) && self.ledger_key(*k, &s, ui, fx);
                }
                self.idle_key(*k, ui, fx)
            }
            Msg::Mouse(m, id) => {
                let Some(s) = self.snap(ui).cloned() else {
                    return false;
                };
                if in_process && view::prompt_open(&s, &self.vs) {
                    return false;
                }
                if self.ledger_scene(&s) {
                    return self.ledger_mouse(m, *id, &s, ui);
                }
                if !in_process {
                    return false;
                }
                self.vs.touch(ui.now);
                let hits = self.vs.feed.hits.clone();
                let a = on_mouse(*m, &hits, &mut self.vs);
                self.act(a, fx)
            }
            Msg::Shown => {
                self.vs.touch(ui.now);
                self.vs.feed.on = in_process;
                self.want_sessions(ui, fx);
                true
            }
            Msg::Focus(on) => {
                self.vs.focused = *on;
                if *on {
                    self.vs.touch(ui.now);
                }
                *on
            }
            Msg::Paste(text) => {
                if !self.log.captures_text() {
                    return false;
                }
                let (now, motion) = (ui.now, ui.motion);
                self.log.paste(text, &self.rows, now, motion)
            }
            Msg::Data(Data::Snap) => {
                self.vs.touch(ui.now);
                self.vs.feed.on = in_process;
                true
            }
            Msg::Data(Data::Feed) => in_process,
            Msg::Data(Data::Cloud(_, CloudResp::Sessions(id, rows))) => {
                self.sessions = Some((id.clone(), rows.clone()));
                true
            }
            Msg::Tick | Msg::Hidden | Msg::Data(_) => false,
        }
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let Some(snap) = self.snap(ui).cloned() else {
            self.strip.clear();
            return self.draw_idle(f, area, ui);
        };
        if let Some(l) = &snap.load {
            let since = *self.load_since.get_or_insert(ui.now);
            let mut c = LoadCard::new(
                format!(
                    "Indexing {}",
                    snap.project.as_ref().map_or("the project", |p| p.as_str())
                ),
                since,
            );
            c.steps = vec![
                ("state", StepState::Done),
                (l.step, StepState::Active),
                ("serving", StepState::Todo),
            ];
            (c.done, c.total, c.bytes, c.unit) = (l.done, l.total, l.bytes, "entries");
            c.draw(f, area, &ui.theme, ui.now);
            return HitMap::default();
        }
        self.load_since = None;
        let mut map = HitMap::default();
        let body = Self::session_rect(area);
        let scene = view::body_scene(&snap, &self.vs);
        if scene != self.vs.scene {
            if ui.settings.animated() {
                if self.shown.area == body {
                    std::mem::swap(&mut self.from, &mut self.shown);
                } else {
                    self.from = Buffer::empty(body);
                }
                self.vs.trans = Some(ui.now);
            } else {
                self.vs.trans = None;
            }
            self.vs.scene = scene;
        }
        if self.ledger_scene(&snap) {
            self.vs.feed.hits = view::Hits::default();
            self.draw_ledger(f, body, &snap, ui, &mut map);
        } else {
            self.details = false;
            let hits = view::draw_body(f, body, &snap, &self.vs);
            let r = hits.rows;
            for (i, id) in hits.ids.iter().enumerate() {
                map.push(
                    Rect::new(r.x, r.y + i as u16, r.width, 1),
                    HitId::FeedRow(*id),
                );
            }
            self.vs.feed.hits = hits;
        }
        compose::extract_into(f.buffer_mut(), body, &mut self.shown);
        if let Some(t0) = self.vs.trans {
            let p = anim::progress(t0, ui.now, anim::TRANSITION);
            if p < 1.0 && self.from.area == body && ui.focused {
                dither::blend_into(&self.from, &mut self.shown, anim::smooth(p));
                compose::paste(f.buffer_mut(), &self.shown);
            } else {
                self.vs.trans = None;
            }
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        if let Some(st) = ui.sess.starting_in(ui.scope) {
            return Some(anim::next_spin(st.since, ui.now, anim::SPIN));
        }
        let moving = self.log.moving(ui.now) || self.enter.moving(PARTS, ui.now, ui.motion);
        let own = moving.then_some(ui.now + anim::FRAME);
        let Some(s) = self.snap(ui) else { return own };
        if s.load.is_some() {
            return Some(anim::next_spin(
                self.load_since.unwrap_or(ui.epoch),
                ui.now,
                anim::SPIN,
            ));
        }
        [own, self.vs.deadline(s), self.tel.due()]
            .into_iter()
            .flatten()
            .min()
    }

    fn hint(&self, ui: &Ui) -> Hint {
        match (ui.snap, ui.sess.attached()) {
            (Some(s), _) if view::prompt_open(s, &self.vs) || self.vs.quitting => Hint {
                keys: view::key_hints(s, &self.vs),
                mouse: view::wants_mouse(&self.vs),
                captures_text: false,
                busy: false,
            },
            (Some(s), _) if self.ledger_scene(s) => {
                let mut keys = self.ledger_hints(s);
                if ui.sess.own().is_some() && !self.log.captures_text() && !self.details {
                    let at = keys
                        .iter()
                        .position(|(k, _)| *k == "/")
                        .map_or(keys.len(), |i| i + 1);
                    keys.insert(at, ("s", "stop"));
                }
                Hint {
                    keys,
                    mouse: true,
                    captures_text: self.log.captures_text(),
                    busy: false,
                }
            }
            (Some(s), _) => Hint {
                keys: view::key_hints(s, &self.vs),
                mouse: view::wants_mouse(&self.vs),
                captures_text: false,
                busy: false,
            },
            (None, Some(s)) if self.ledger_scene(s) => {
                let keys = if self.log.captures_text() {
                    self.log.hint_keys()
                } else {
                    let mut k = vec![("attached", "read only")];
                    k.extend(self.log.hint_keys());
                    k
                };
                Hint {
                    keys,
                    mouse: true,
                    captures_text: self.log.captures_text(),
                    busy: false,
                }
            }
            (None, Some(_)) => Hint {
                keys: vec![("attached", "read only")],
                mouse: false,
                captures_text: false,
                busy: false,
            },
            (None, None) if ui.sess.starting_in(ui.scope).is_some() => Hint {
                keys: vec![("starting", "please wait")],
                mouse: false,
                captures_text: false,
                busy: true,
            },
            (None, None) => {
                let mut keys = vec![("h", "host here"), ("j", "join a host")];
                if self.logged_in {
                    keys.extend([("c", "host on cloud"), ("m", "mount from cloud")]);
                }
                let first = Self::primary(ui, self.logged_in).to_string();
                if let Some(i) = keys.iter().position(|(k, _)| *k == first) {
                    let p = keys.remove(i);
                    keys.insert(0, p);
                }
                if ui.sess.background(ui.scope).is_some() {
                    keys.insert(0, ("o", "open session"));
                    keys.truncate(4);
                    keys.push(("s", "stop session"));
                }
                Hint {
                    keys,
                    mouse: true,
                    captures_text: false,
                    busy: false,
                }
            }
        }
    }

    fn status(&self, ui: &Ui, up: Option<Duration>) -> HeaderStatus {
        match ui.snap {
            Some(s) => status_of(&ui.sess.state(ui.scope), s, up),
            None => session_status(ui.sess.attached(), up),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        proto::{Name, RelPath},
        settings::{Motion, Theme as ThemePref, UiPrefs},
        tui::{
            PeerPath, PeerView, UiBus,
            app::{
                route::{ProjectRef, Scope},
                settings::Settings,
            },
            feed::{By, What},
            theme::{Depth, Theme},
        },
    };
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyEvent, KeyEventState},
    };
    use std::time::Duration;

    fn key(c: char) -> Msg {
        Msg::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn code(c: KeyCode) -> Msg {
        Msg::Key(KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    struct Env {
        settings: Settings,
        scope: Scope,
        runs: crate::run::RunManager,
        epoch: Instant,
        sess: crate::tui::app::session::Sessions,
    }

    fn env(scope: Scope) -> Env {
        let (ev, _r) = crossbeam_channel::bounded(1);
        let (wk, _w) = crossbeam_channel::bounded(1);
        let settings = Settings::resolve(
            UiPrefs {
                motion: Motion::Full,
                theme: ThemePref::Dark,
            },
            Depth::True,
            None,
            true,
        );
        Env {
            settings,
            scope,
            runs: crate::run::RunManager::new(
                crate::config::Dirs::under(&std::env::temp_dir().join("proj-sync-view-test")),
                ev,
                wk,
            ),
            epoch: Instant::now(),
            sess: Default::default(),
        }
    }

    fn ui<'a>(e: &'a Env, snap: Option<&'a UiSnapshot>, area: Rect) -> Ui<'a> {
        Ui {
            theme: Theme::new(Depth::True),
            now: e.epoch,
            wall_ms: 1_000_000,
            focused: true,
            epoch: e.epoch,
            motion: Motion::Full,
            settings: &e.settings,
            snap,
            sess: &e.sess,
            scope: &e.scope,
            runs: &e.runs,
            area,
        }
    }

    fn scope_with_root() -> Scope {
        Scope {
            project: Some(ProjectRef {
                id: Some("p1".into()),
                name: "site".into(),
                root: Some("/src/site".into()),
                mode: None,
            }),
        }
    }

    fn rows(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn draw(v: &mut SyncView, u: &Ui, w: u16, h: u16) -> String {
        draw_map(v, u, w, h).0
    }

    fn draw_map(v: &mut SyncView, u: &Ui, w: u16, h: u16) -> (String, HitMap) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut map = HitMap::default();
        term.draw(|f| {
            map = v.draw(f, Rect::new(0, 0, w, h), u);
        })
        .unwrap();
        (rows(term.backend().buffer()).join("\n"), map)
    }

    // the first frame starts the entrance and the dissolve; this draws once more after both have landed
    fn settled(v: &mut SyncView, u: &Ui, w: u16, h: u16) -> (String, HitMap) {
        v.observe(u);
        draw(v, u, w, h);
        let later = Ui {
            now: u.now + Duration::from_secs(2),
            ..*u
        };
        draw_map(v, &later, w, h)
    }

    fn live_host() -> UiSnapshot {
        let (bus, _rx) = UiBus::new(Role::Host);
        bus.update(|s| {
            s.project = Name::new("site").ok();
            s.peers.push(PeerView {
                id: 1,
                name: Name::new("vm-1").unwrap(),
                fpr: [1; 8],
                state: ConnState::Live,
                rtt_us: 900,
            });
            s.paths.push(PeerPath {
                id: 7,
                peer: Some([1; 8]),
                via: Some(Via::Cloud),
                rtt_us: 900,
                relay_up: true,
                direct_up: false,
                upgradable: false,
                since_ms: 0,
            });
            s.stats.inject_backlog = 0;
            s.stats.files = 18_204;
            s.stats.tx = 2_400_000_000;
            s.stats.rx = 188_000_000;
            s.stats.fetches = 9_412;
            s.stats.commits = 318;
            s.stats.merged = 12;
            s.claim_by = Some("vm-1".into());
        });
        bus.read()
    }

    fn entry(id: u64, ts: u64, p: &str) -> Entry {
        Entry {
            id,
            ts_ms: ts,
            what: What::Modified,
            by: By::Host,
            path: RelPath::new(p).unwrap(),
            from: None,
            size: 12_700,
            old: None,
            new: None,
            ver: 0,
            merged: false,
        }
    }

    #[test]
    fn without_a_session_h_hosts_here_and_j_joins() {
        let e = env(scope_with_root());
        let area = Rect::new(0, 0, 80, 20);
        let u = ui(&e, None, area);
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        assert!(v.update(&key('h'), &u, &mut fx));
        assert!(
            matches!(fx.list.pop(), Some(Effect::Start(StartReq::Host { root })) if root.ends_with("site"))
        );
        assert!(v.update(&key('j'), &u, &mut fx));
        assert!(matches!(
            fx.list.pop(),
            Some(Effect::Start(StartReq::Join { mount: None }))
        ));
        assert!(!v.update(&key('x'), &u, &mut fx));
        assert_eq!(v.hint(&u).keys, [("h", "host here"), ("j", "join a host")]);
        assert_eq!(v.deadline(&u), None);
    }

    #[test]
    fn signed_in_c_hosts_on_the_cloud_relay_and_m_mounts_the_cloud_project() {
        let e = env(scope_with_root());
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&key('c'), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Toast(Toast::Warn(w))) if w.contains("sign in")),
            "signed out explains"
        );
        v.set_logged_in(true);
        v.update(&key('c'), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::StartCloud(CloudStart::Host { root, name })) if root.ends_with("site") && name == "site")
        );
        v.update(&key('m'), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(crate::tui::app::msg::Modal::Folder(ask))) if ask.title() == "Mount site where?"),
            "a mount asks where first"
        );
        assert!(v.hint(&u).keys.contains(&("c", "host on cloud")));
        let mut e = e;
        e.sess.request(
            "hosting site on proj cloud".into(),
            crate::tui::app::session::Owner::of(e.scope.project.as_ref()),
            e.epoch,
        );
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        assert!(!v.update(&key('c'), &u, &mut fx), "nothing starts twice");
        assert!(v.deadline(&u).is_some(), "the loading card turns");
        assert!(draw(&mut v, &u, 80, 20).contains("hosting site on proj cloud"));
        e.sess.failed("stopped".into(), 1);
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        assert_eq!(v.deadline(&u), None);
        assert!(
            draw(&mut v, &u, 80, 20).contains("the last session ended: stopped"),
            "a failed start leaves its reason on the page"
        );
    }

    #[test]
    fn a_folder_without_a_cloud_link_cannot_mount_from_the_cloud() {
        let e = env(Scope {
            project: Some(ProjectRef {
                id: None,
                name: "site".into(),
                root: Some("/src/site".into()),
                mode: None,
            }),
        });
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        let mut v = SyncView::new(Depth::True, e.epoch);
        v.set_logged_in(true);
        let mut fx = Fx::new(1);
        v.update(&key('m'), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Toast(Toast::Warn(w))) if w.contains("not linked"))
        );
        assert!(draw(&mut v, &u, 100, 24).contains("not a cloud project"));
    }

    #[test]
    fn hosting_needs_a_local_folder() {
        let e = env(Scope::default());
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&key('h'), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Toast(Toast::Warn(_)))));
    }

    #[test]
    fn the_idle_card_names_the_state_and_the_keys() {
        let e = env(scope_with_root());
        let area = Rect::new(0, 0, 80, 20);
        let u = ui(&e, None, area);
        let mut v = SyncView::new(Depth::True, e.epoch);
        let text = draw(&mut v, &u, 80, 20);
        assert!(
            text.contains("Checking who hosts it"),
            "the status block leads: {text}"
        );
        assert!(
            text.contains("h  host here") && text.contains("j  join a host on this network"),
            "{text}"
        );
        assert!(
            text.contains("Start a session") && text.contains("mount from proj cloud"),
            "{text}"
        );
        for label in [
            "host here",
            "join a host",
            "host on proj cloud",
            "mount from proj cloud",
        ] {
            assert_eq!(
                text.matches(label).count(),
                1,
                "each way to start is listed once: {label} in {text}"
            );
        }
        for title in ["Session", "Peers", "Transfers"] {
            assert!(text.contains(title), "{title} box: {text}");
        }
        assert!(text.contains('╭'), "every section is a box: {text}");
    }

    #[test]
    fn narrow_start_rows_drop_a_note_that_does_not_fit_and_ellipsize_a_long_label() {
        let e = env(scope_with_root());
        for w in [36u16, 44, 60] {
            let u = ui(&e, None, Rect::new(0, 0, w, 20));
            let mut v = SyncView::new(Depth::True, e.epoch);
            let text = draw(&mut v, &u, w, 20);
            for line in text.lines() {
                assert!(
                    !line.contains("not a cloud") || line.contains("not a cloud project"),
                    "{w}: a note is whole or gone: {line:?}"
                );
                assert!(
                    !line.contains("mount from") || line.contains("mount from proj cloud"),
                    "{w}: {line:?}"
                );
            }
        }
        let u = ui(&e, None, Rect::new(0, 0, 30, 20));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let text = draw(&mut v, &u, 30, 20);
        let join = text
            .lines()
            .find(|l| l.contains("join a host"))
            .expect("the join row");
        assert!(
            join.trim_end_matches(['│', ' ']).ends_with('…'),
            "a label that cannot fit ends in an ellipsis: {join:?}"
        );
    }

    #[test]
    fn a_live_host_is_tiled_into_session_actions_peers_transfers_and_ledger_boxes() {
        let snap = live_host();
        for (w, h) in [(100u16, 30u16), (135, 30), (160, 50)] {
            let e = env(scope_with_root());
            let u = ui(&e, Some(&snap), Rect::new(0, 0, w, h));
            let mut v = SyncView::new(Depth::True, e.epoch);
            let mut fx = Fx::new(1);
            v.update(&Msg::Shown, &u, &mut fx);
            let (text, _) = settled(&mut v, &u, w, h);
            let lines: Vec<&str> = text.lines().collect();
            assert!(
                text.contains("● Hosting site on proj cloud for 1 machine. Everything is in sync."),
                "{w}x{h}\n{text}"
            );
            for want in [
                "Session",
                "Actions",
                "Peers",
                "Transfers",
                "Ledger",
                "i  session details",
                "vm-1",
                "cloud 0.9 ms",
                "git claim",
                "18,204",
                "/ filter events",
                "all  info  warn  error",
                "peer: all",
                "following",
            ] {
                assert!(text.contains(want), "{w}x{h}: {want} missing\n{text}");
            }
            if h >= 32 {
                for want in [
                    "FILES", "SENT", "RECEIVED", "FETCHES", "COMMITS", "MERGED", "REFUSED", "9,412",
                ] {
                    assert!(text.contains(want), "{w}x{h}: {want} missing\n{text}");
                }
                let files = lines.iter().position(|l| l.contains("FILES")).unwrap();
                let refused = lines.iter().position(|l| l.contains("REFUSED")).unwrap();
                assert!(
                    refused > files,
                    "the strip wraps onto a second row:\n{text}"
                );
            } else {
                assert!(
                    text.contains("files") && !text.contains("FILES"),
                    "a short screen lists the metrics one per row:\n{text}"
                );
            }
            assert!(
                text.contains("hosting site") && text.contains("connected, live"),
                "the ledger lists the session events:\n{text}"
            );
            let hosting = lines
                .iter()
                .position(|l| l.contains("hosting site"))
                .unwrap();
            let joined = lines
                .iter()
                .position(|l| l.contains("connected, live"))
                .unwrap();
            assert!(joined <= hosting, "newest first:\n{text}");
            assert!(!text.contains("Not syncing") && text.contains('╭'));
            assert!(lines.iter().all(|l| str_width(l) <= usize::from(w)));
        }
    }

    #[test]
    fn ledger_keys_filter_search_and_x_revokes_the_only_guest() {
        let snap = live_host();
        let e = env(scope_with_root());
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 120, 40));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        settled(&mut v, &u, 120, 40);
        assert_eq!(
            v.hint(&u).keys[..4],
            [
                ("/", "filter"),
                ("l", "level"),
                ("p", "peer"),
                ("f", "pause")
            ]
        );
        assert!(v.update(&key('/'), &u, &mut fx));
        assert!(v.hint(&u).captures_text, "search takes the keys");
        assert!(v.update(&key('z'), &u, &mut fx));
        assert!(settled(&mut v, &u, 120, 40).0.contains("Nothing matches"));
        assert!(v.update(&code(KeyCode::Esc), &u, &mut fx));
        assert!(!v.hint(&u).captures_text);
        assert!(v.update(&key('l'), &u, &mut fx));
        assert_eq!(v.log.level, Some(Lvl::Info));
        assert!(v.update(&key('p'), &u, &mut fx));
        assert!(v.log.peer.is_some());
        assert!(
            v.update(&code(KeyCode::Esc), &u, &mut fx),
            "esc clears the level and peer filters"
        );
        assert!(v.log.level.is_none() && v.log.peer.is_none());
        assert!(
            v.update(&key('x'), &u, &mut fx),
            "x opens the revoke confirm for the only guest"
        );
        assert_eq!(v.vs.confirm_revoke, Some(1));
        assert!(v.update(&key('y'), &u, &mut fx));
        assert!(matches!(
            fx.list.pop(),
            Some(Effect::Ui(crate::tui::UiCmd::Revoke(1)))
        ));
    }

    #[test]
    fn enter_on_a_file_change_opens_its_diff_and_esc_comes_back_to_the_ledger() {
        let snap = live_host();
        let e = env(scope_with_root());
        let area = Rect::new(0, 0, 120, 40);
        let mut u = ui(&e, Some(&snap), area);
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        let slot = FeedSlot::default();
        slot.enable();
        slot.push_batch([entry(0, 2_000_000, "src/app/page.tsx")]);
        v.sync_feed(&slot, &snap, area);
        let text = settled(&mut v, &u, 120, 40).0;
        assert!(
            text.contains("src/app/page.tsx")
                && text.contains("modified")
                && text.contains("12 KiB"),
            "{text}"
        );
        assert_eq!(v.hint(&u).keys.first(), Some(&("enter", "open")));
        assert!(v.update(&code(KeyCode::Enter), &u, &mut fx));
        assert!(
            matches!(fx.list.pop(), Some(Effect::OpenDiff(en)) if en.path.as_str() == "src/app/page.tsx")
        );
        assert!(v.vs.feed.diff.is_some());
        assert!(!v.ledger_scene(&snap), "the diff takes the body");
        u.now += Duration::from_secs(3);
        draw(&mut v, &u, 120, 40);
        assert!(v.update(&code(KeyCode::Esc), &u, &mut fx));
        assert!(v.vs.feed.diff.is_none() && v.ledger_scene(&snap));
    }

    #[test]
    fn clicking_a_peer_filters_the_ledger_to_it_and_the_wheel_scrolls_the_ledger() {
        let snap = live_host();
        let e = env(scope_with_root());
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 120, 40));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        let (_, map) = settled(&mut v, &u, 120, 40);
        let (r, id) = map
            .regions
            .iter()
            .find(|(_, id)| matches!(id, HitId::Button(b) if *b >= PEER_ID))
            .copied()
            .expect("the peer is a target");
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(v.update(&Msg::Mouse(click, Some(id)), &u, &mut fx));
        assert_eq!(v.log.peer.as_deref(), Some("vm-1"));
        assert!(v.update(&Msg::Mouse(click, Some(id)), &u, &mut fx));
        assert_eq!(v.log.peer, None, "a second click shows every peer again");
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 30,
            modifiers: KeyModifiers::NONE,
        };
        assert!(v.update(
            &Msg::Mouse(wheel, Some(HitId::Scroll(LEDGER_AREA))),
            &u,
            &mut fx
        ));
        assert!(v.hint(&u).mouse);
    }

    #[test]
    fn i_opens_the_session_details_with_queues_caches_and_the_claim_holder() {
        let snap = live_host();
        let e = env(scope_with_root());
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 120, 40));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(v.update(&key('i'), &u, &mut fx));
        let text = settled(&mut v, &u, 120, 40).0;
        for want in [
            "Session details",
            "held by vm-1",
            "inject backlog",
            "blob cache",
            "esc close",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        assert!(v.update(&code(KeyCode::Esc), &u, &mut fx));
        assert!(!settled(&mut v, &u, 120, 40).0.contains("Session details"));
    }

    #[test]
    fn a_pairing_prompt_answers_over_the_ledger() {
        let (bus, _rx) = UiBus::new(Role::Host);
        bus.update(|s| {
            s.peers.push(PeerView {
                id: 4,
                name: Name::new("g").unwrap(),
                fpr: [4; 8],
                state: ConnState::Pairing { sas: *b"AB12CD34" },
                rtt_us: 0,
            });
            s.pairing = Some(crate::tui::PairPrompt {
                peer: 4,
                name: Name::new("g").unwrap(),
                sas: Some(*b"AB12CD34"),
                expires_ms: u64::MAX,
                relay: None,
            });
        });
        let snap = bus.read();
        let e = env(scope_with_root());
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 100, 30));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        let text = settled(&mut v, &u, 100, 30).0;
        assert!(
            text.contains("pairing AB12-CD34") && text.contains("a accept  r reject"),
            "{text}"
        );
        // just up, the card takes no answer yet; drawn a while ago, it does
        v.update(&key('a'), &u, &mut fx);
        assert!(
            !fx.list
                .iter()
                .any(|e| matches!(e, Effect::Ui(crate::tui::UiCmd::Accept(..))))
        );
        v.vs.node_card = None;
        v.vs.observe(
            &snap,
            Instant::now().checked_sub(Duration::from_secs(2)).unwrap(),
            0,
        );
        assert!(v.update(&key('a'), &u, &mut fx));
        assert!(matches!(
            fx.list.pop(),
            Some(Effect::Ui(crate::tui::UiCmd::Accept(4, None)))
        ));
    }

    #[test]
    fn every_size_and_depth_lays_out_without_spilling() {
        let snap = live_host();
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            for (w, h) in [
                (80u16, 24u16),
                (100, 30),
                (120, 40),
                (160, 50),
                (220, 60),
                (40, 10),
            ] {
                let e = env(scope_with_root());
                let mut u = ui(&e, Some(&snap), Rect::new(0, 0, w, h));
                u.theme = Theme::new(depth);
                for details in [false, true] {
                    let mut v = SyncView::new(depth, e.epoch);
                    v.observe(&u);
                    v.details = details;
                    let mut term = Terminal::new(TestBackend::new(w + 2, h + 2)).unwrap();
                    term.draw(|f| {
                        v.draw(f, Rect::new(1, 1, w, h), &u);
                    })
                    .unwrap();
                    let b = term.backend().buffer();
                    for y in 0..h + 2 {
                        for x in 0..w + 2 {
                            if x == 0 || y == 0 || x == w + 1 || y == h + 1 {
                                assert_eq!(
                                    b[(x, y)].symbol(),
                                    " ",
                                    "{depth:?} {w}x{h} details={details} spilled at {x},{y}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn an_attached_session_is_read_only_and_says_so() {
        let mut s = UiSnapshot::new(Role::Host);
        s.project = Name::new("site").ok();
        s.root = Some("/src/site".into());
        let mut e = env(scope_with_root());
        let area = Rect::new(0, 0, 80, 20);
        let mut v = SyncView::new(Depth::True, e.epoch);
        let scope = e.scope.clone();
        assert!(e.sess.attach(Some(s.clone()), &scope));
        assert!(!e.sess.attach(Some(s), &scope));
        let u = ui(&e, None, area);
        let mut fx = Fx::new(1);
        assert!(
            !v.update(&key('h'), &u, &mut fx),
            "an attached session cannot be hosted again"
        );
        assert!(!v.update(&key('x'), &u, &mut fx), "nor revoke anything");
        assert_eq!(v.hint(&u).keys.first(), Some(&("attached", "read only")));
        assert!(v.update(&key('l'), &u, &mut fx), "its ledger still filters");
        assert!(fx.list.is_empty());
    }

    #[test]
    fn cloud_sessions_are_requested_once_while_fresh_and_only_when_signed_in() {
        let e = env(scope_with_root());
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        let mut v = SyncView::new(Depth::True, e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(fx.list.is_empty(), "signed out asks nothing");
        v.set_logged_in(true);
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Cloud(CloudReq::Sessions(id))) if id == "p1"));
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(fx.list.is_empty(), "fresh rows are not asked for again");
    }

    #[test]
    fn the_strip_wraps_to_fit_and_bar_ids_round_trip() {
        assert_eq!(metric_cols(116), 7);
        assert_eq!(metric_cols(76), 4);
        assert!(metric_cols(30) < 4);
        for h in [
            BarHit::Search,
            BarHit::Level(None),
            BarHit::Level(Some(Lvl::Err)),
            BarHit::Peer,
            BarHit::Follow,
        ] {
            assert_eq!(bar_of(bar_id(h)), Some(h));
        }
        assert_eq!(bar_of(BAR_ID + 7), None);
        assert_eq!(metrics_height(116), 3);
        assert_eq!(metrics_height(76), 7);
    }

    fn assert_tiles<P: Copy>(area: Rect, bands: &[Band<P>], what: &str) -> Vec<(P, Rect)> {
        let all = tile(area, bands);
        let covered: u32 = all
            .iter()
            .map(|(_, r)| u32::from(r.width) * u32::from(r.height))
            .sum();
        assert_eq!(
            covered,
            u32::from(area.width) * u32::from(area.height),
            "{what}: no gap"
        );
        for (i, (_, a)) in all.iter().enumerate() {
            assert_eq!(a.intersection(area), *a, "{what}: inside the body");
            for (_, b) in &all[i + 1..] {
                assert_eq!(a.intersection(*b).area(), 0, "{what}: {a:?} overlaps {b:?}");
            }
        }
        all
    }

    #[test]
    fn the_boxes_tile_the_body_exactly_at_every_breakpoint() {
        for (w, h) in [
            (100u16, 30u16),
            (109, 24),
            (110, 26),
            (135, 26),
            (200, 39),
            (160, 50),
        ] {
            let area = Rect::new(2, 3, w, h);
            let bp = Breakpoint::of(w, h);
            for (hosts, sessions) in [(0, 0), (2, 0), (0, 3), (2, 3)] {
                let what = format!("idle {w}x{h} {bp:?} {hosts} {sessions}");
                let all = assert_tiles(area, &idle_bands(bp, h, 7, 4, hosts, sessions), &what);
                assert_eq!(
                    all.iter().filter(|(p, _)| *p == Idle::Hosts).count(),
                    usize::from(hosts > 0)
                );
                assert_eq!(
                    all.iter()
                        .filter(|(p, _)| *p == Idle::CloudSessions)
                        .count(),
                    usize::from(sessions > 0)
                );
            }
            for transfers in [(6, 1), (9, 0)] {
                let what = format!("live {w}x{h} {bp:?} {transfers:?}");
                let all = assert_tiles(area, &live_bands(bp, 3, transfers), &what);
                assert!(all.iter().any(|(p, _)| *p == Live::Ledger));
            }
        }
    }

    #[test]
    fn the_idle_page_puts_session_beside_start_and_peers_beside_transfers_in_the_stated_shares() {
        let area = Rect::new(0, 0, 135, 26);
        let all = tile(area, &idle_bands(Breakpoint::Two, 26, 7, 4, 0, 0));
        let at = |p: Idle| all.iter().find(|(x, _)| *x == p).map(|(_, r)| *r).unwrap();
        let (session, start) = (at(Idle::Session), at(Idle::Start));
        assert_eq!(
            (session.width, start.width),
            (81, 54),
            "three fifths and two fifths"
        );
        assert_eq!(session.y, start.y);
        assert_eq!(session.height, 9, "a third of the screen");
        let (peers, transfers) = (at(Idle::Peers), at(Idle::Transfers));
        assert_eq!(
            (peers.width, transfers.width),
            (45, 90),
            "a third and two thirds"
        );
        assert_eq!(peers.y, session.bottom());
        assert_eq!(peers.bottom(), 26, "peers and transfers fill the rest");
    }

    #[test]
    fn the_live_page_fills_the_screen_in_boxes_at_every_size_and_depth() {
        let snap = live_host();
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            for (w, h) in [(100u16, 30u16), (135, 30), (160, 50)] {
                let e = env(scope_with_root());
                let mut u = ui(&e, Some(&snap), Rect::new(0, 0, w, h));
                u.theme = Theme::new(depth);
                let mut v = SyncView::new(depth, e.epoch);
                let (text, map) = settled(&mut v, &u, w, h);
                let corners = text.chars().filter(|c| *c == '╭').count();
                assert_eq!(corners, 5, "{depth:?} {w}x{h}: five boxes\n{text}");
                let lines: Vec<&str> = text.lines().collect();
                assert_eq!(
                    lines.len(),
                    usize::from(h),
                    "{w}x{h}: the boxes reach the last row"
                );
                assert!(
                    lines.last().unwrap().starts_with('╰'),
                    "{w}x{h}: the bottom row is a border:\n{text}"
                );
                assert!(map.parts.len() >= 5);
            }
        }
    }
}
