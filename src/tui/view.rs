use super::anim::{
    self, FRAME, Hist, IDLE_AFTER, NOTICE_FADE_MS, PULSE, SAMPLE, SPIN, SPIN_IDLE, SPINNER, Tween,
    breathe, next_spin, progress, spin_index,
};
use super::diff::{DiffView, Kind};
use super::ds::Panel;
use super::feed::{self, By, Entry, FEED_MAX, What};
use super::theme::{self, Depth, Rgb, Theme};
use super::widgets::{
    self, BIG_ROWS, Fill, big_text, big_width, gradient, mid_trunc, put, put_right, str_width,
};
use super::{
    AskKind, ConnState, ExecCmd, ExecPrompt, GitUi, PairPrompt, PeerPrompt, PeerView, UiSnapshot,
};
use crate::proto::{Notice, NoticeKind, RelPath, hs::Role};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    widgets::{Block, BorderType, Padding},
};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

const NAME_COLS: usize = 40;
const TINY_W: u16 = 36;
const TINY_H: u16 = 8;
const COMPACT_H: u16 = 20;
const PAIR_WINDOW_MS: u64 = 120_000;
// a second q skips the unmount and wipe, which the first one is still doing
const QUIT_AGAIN: [(&str, &str); 1] = [("press q", "again to force quit")];

pub fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

// every peer-supplied string goes through here before it reaches the terminal
pub fn clean(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    for (n, c) in s.chars().filter(|&c| !is_hidden_char(c)).enumerate() {
        if n == max {
            out.pop();
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

// paths are cut by display width later, so only hidden characters go here and the filename survives
fn clean_path(s: &str) -> String {
    s.chars().filter(|&c| !is_hidden_char(c)).collect()
}

pub fn sas_text(sas: &[u8; 8]) -> String {
    let mut s = String::with_capacity(9);
    for (i, &b) in sas.iter().enumerate() {
        if i == 4 {
            s.push('-');
        }
        s.push(if b.is_ascii_alphanumeric() {
            b as char
        } else {
            '?'
        });
    }
    s
}

pub fn fpr_text(fpr: &[u8; 8]) -> String {
    crate::crypto::trust::hex(fpr)
}

pub fn fmt_count(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::with_capacity(d.len() + d.len() / 3);
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn fmt_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < U.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", U[i])
    } else {
        format!("{v:.0} {}", U[i])
    }
}

pub fn fmt_rate(bps: f64) -> String {
    if bps < 1.0 {
        "-".into()
    } else {
        format!("{}/s", fmt_bytes(bps as u64))
    }
}

pub fn fmt_rtt(us: u32) -> String {
    match us {
        0 => "-".into(),
        1..=9_999 => format!("{:.1} ms", f64::from(us) / 1000.0),
        _ => format!("{} ms", us / 1000),
    }
}

pub fn fmt_secs(s: u64) -> String {
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

pub fn fmt_utc(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", (s / 3600) % 24, (s / 60) % 60, s % 60)
}

pub fn state_text(st: &ConnState, now_ms: u64) -> String {
    match st {
        ConnState::Waiting => "waiting".into(),
        ConnState::Discovering => "discovering".into(),
        ConnState::Handshaking => "handshaking".into(),
        ConnState::Pairing { .. } => "pairing".into(),
        ConnState::Syncing { done, total } if *total > 0 => {
            format!("syncing {}%", (done.saturating_mul(100) / total).min(100))
        }
        ConnState::Syncing { .. } => "syncing".into(),
        ConnState::Live => "live".into(),
        ConnState::Disconnected { since_ms, .. } => format!(
            "offline {}",
            fmt_secs(now_ms.saturating_sub(*since_ms) / 1000)
        ),
    }
}

pub fn notice_word(k: NoticeKind) -> &'static str {
    match k {
        NoticeKind::Refused => "refused",
        NoticeKind::Merged => "merged",
        NoticeKind::Promoted => "promoted",
        NoticeKind::Discarded => "discarded",
        NoticeKind::Resynced => "resynced",
        NoticeKind::IgnoreChanged => "rules",
        NoticeKind::GitClaimed => "git busy",
        NoticeKind::GitHeld => "git held",
        NoticeKind::GitReleased => "git free",
        NoticeKind::GitMode => "git claim",
        NoticeKind::GitRelease => "git release",
    }
}

fn notice_rgb(k: NoticeKind) -> Rgb {
    match k {
        NoticeKind::Refused => theme::ERR,
        NoticeKind::Discarded => theme::WARN,
        NoticeKind::Merged => theme::VIOLET,
        NoticeKind::Promoted => theme::OK,
        NoticeKind::Resynced => theme::INFO,
        NoticeKind::IgnoreChanged => theme::ACCENT,
        NoticeKind::GitClaimed => theme::WARN,
        NoticeKind::GitHeld => theme::OK,
        NoticeKind::GitReleased | NoticeKind::GitMode | NoticeKind::GitRelease => theme::INFO,
    }
}

fn ratio(done: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    }
}

// byte counters sampled once a second while traffic flows, idle otherwise
#[derive(Default)]
pub struct Flow {
    at: Option<Instant>,
    tx: u64,
    rx: u64,
    seen: (u64, u64),
    pub tx_hist: Hist,
    pub rx_hist: Hist,
    pub sum: Hist,
}

impl Flow {
    fn busy(&self) -> bool {
        self.sum.any() || self.seen != (self.tx, self.rx)
    }

    fn observe(&mut self, now: Instant, tx: u64, rx: u64) {
        let was_busy = self.busy();
        self.seen = (tx, rx);
        let Some(at) = self.at else {
            (self.at, self.tx, self.rx) = (Some(now), tx, rx);
            return;
        };
        if tx < self.tx || rx < self.rx {
            *self = Self::default();
            (self.at, self.tx, self.rx, self.seen) = (Some(now), tx, rx, (tx, rx));
            return;
        }
        if !self.busy() {
            self.at = Some(now);
            return;
        }
        let dt = now.saturating_duration_since(at);
        if dt < SAMPLE {
            return;
        }
        // a gap in a busy flow means nothing was drawn, so its bytes were spread over it and no rate can be told
        if was_busy && dt > SAMPLE * 3 / 2 {
            (self.at, self.tx, self.rx) = (Some(now), tx, rx);
            return;
        }
        // after an idle stretch the bytes arrived just now, not spread over the gap
        let secs = if dt > SAMPLE * 3 / 2 {
            SAMPLE.as_secs_f32()
        } else {
            dt.as_secs_f32()
        };
        let (t, r) = ((tx - self.tx) as f32 / secs, (rx - self.rx) as f32 / secs);
        self.tx_hist.push(t);
        self.rx_hist.push(r);
        self.sum.push(t + r);
        (self.at, self.tx, self.rx) = (Some(now), tx, rx);
    }

    fn due(&self) -> Option<Instant> {
        self.at.filter(|_| self.busy()).map(|a| a + SAMPLE)
    }

    pub fn rates(&self) -> (f64, f64) {
        (
            f64::from(self.tx_hist.last()),
            f64::from(self.rx_hist.last()),
        )
    }
}

#[derive(Default)]
pub struct Rates {
    peers: Vec<(u64, Flow)>,
    total: Flow,
}

impl Rates {
    pub fn observe(&mut self, s: &UiSnapshot, now: Instant) {
        self.peers
            .retain(|(id, _)| s.io.iter().any(|p| p.id == *id));
        for p in &s.io {
            match self.peers.iter_mut().find(|(id, _)| *id == p.id) {
                Some((_, f)) => f.observe(now, p.tx, p.rx),
                None => {
                    let mut f = Flow::default();
                    f.observe(now, p.tx, p.rx);
                    self.peers.push((p.id, f));
                }
            }
        }
        self.total.observe(now, s.stats.tx, s.stats.rx);
    }

    pub fn flow(&self, id: u64) -> Option<&Flow> {
        self.peers.iter().find(|(x, _)| *x == id).map(|(_, f)| f)
    }

    pub fn peer(&self, id: u64) -> (f64, f64) {
        self.flow(id).map_or((0.0, 0.0), Flow::rates)
    }

    pub fn total(&self) -> (f64, f64) {
        self.total.rates()
    }

    pub fn due(&self) -> Option<Instant> {
        self.peers
            .iter()
            .filter_map(|(_, f)| f.due())
            .chain(self.total.due())
            .min()
    }
}

const N_FILES: usize = 0;
const N_COMMITS: usize = 1;
const N_MERGED: usize = 2;
const N_REFUSED: usize = 3;
const N_HITS: usize = 4;
const N_MISSES: usize = 5;
const N_NUMS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scene {
    Blank,
    Tiny,
    Host,
    HostPair(u64),
    HostRevoke(u64),
    GuestPick,
    GuestSetup,
    GuestPrompt,
    GuestLive,
    Diff,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Pick,
    Connect,
    Pair,
    Snapshot,
    Mount,
    Warm,
    Live,
    Offline,
}

pub fn phase(s: &UiSnapshot) -> Phase {
    let warming = s.guest.prefetch_total > 0 && s.guest.prefetch_done < s.guest.prefetch_total;
    match s.peers.first().map(|p| &p.state) {
        None if s.discovering || s.host_addr.is_none() => Phase::Pick,
        None => Phase::Connect,
        Some(ConnState::Waiting | ConnState::Discovering | ConnState::Handshaking) => {
            Phase::Connect
        }
        Some(ConnState::Pairing { .. }) => Phase::Pair,
        Some(ConnState::Syncing { .. }) => Phase::Snapshot,
        Some(ConnState::Live) if !s.mounted => Phase::Mount,
        Some(ConnState::Live) if warming => Phase::Warm,
        Some(ConnState::Live) => Phase::Live,
        Some(ConnState::Disconnected { .. }) => Phase::Offline,
    }
}

fn state_kind(st: &ConnState) -> u8 {
    match st {
        ConnState::Waiting => 0,
        ConnState::Discovering => 1,
        ConnState::Handshaking => 2,
        ConnState::Pairing { .. } => 3,
        ConnState::Syncing { .. } => 4,
        ConnState::Live => 5,
        ConnState::Disconnected { .. } => 6,
    }
}

struct Chip {
    id: u64,
    kind: u8,
    at: Instant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Focus {
    #[default]
    Guests,
    Activity,
}

// where the last frame put clickable things; Screen::render keeps it for the mouse handler
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hits {
    // the drawn feed rows, one line each, top first
    pub rows: Rect,
    pub ids: Vec<u64>,
    // the diff body
    pub diff: Option<Rect>,
}

impl Hits {
    pub fn row_at(&self, x: u16, y: u16) -> Option<u64> {
        let r = self.rows;
        if x < r.x || x >= r.right() || y < r.y || y >= r.bottom() {
            return None;
        }
        self.ids.get(usize::from(y - r.y)).copied()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffBody {
    Loading,
    Ready(DiffView),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDiff {
    pub req: u64,
    pub entry: Entry,
    pub body: DiffBody,
    pub scroll: usize,
}

// rows in the diff body, with one more for the cut note
pub fn diff_total(v: &DiffView) -> usize {
    v.lines.len() + usize::from(v.cut.is_some())
}

const DIFF_PAGE_DEFAULT: usize = 10;

// the activity feed as the view sees it: a copy of the visible window plus selection and diff state
#[derive(Clone, Debug)]
pub struct FeedUi {
    pub on: bool,
    pub focus: Focus,
    pub anchor: Option<u64>,
    // the oldest row in view while scrolled back; none while the newest rows are shown
    pub view: Option<u64>,
    pub follow: bool,
    pub rows: Vec<Entry>,
    pub len: usize,
    pub win: usize,
    pub diff: Option<OpenDiff>,
    pub hits: Hits,
    pub req: u64,
    fetched: Option<(Option<u64>, usize, u64)>,
}

impl Default for FeedUi {
    fn default() -> Self {
        Self {
            on: false,
            focus: Focus::Guests,
            anchor: None,
            view: None,
            follow: true,
            rows: Vec::new(),
            len: 0,
            win: 0,
            diff: None,
            hits: Hits::default(),
            req: 0,
            fetched: None,
        }
    }
}

impl FeedUi {
    // whether the copy no longer matches what the feed would give for this many rows
    pub fn needs(&self, rows: usize, ver: u64) -> bool {
        self.fetched != Some((self.view, rows, ver))
    }

    // ids in the ring are consecutive, so an id that fell off either end is pulled back to the nearest row
    pub fn set_rows(&mut self, rows: Vec<Entry>, len: usize, win: usize, ver: u64) {
        self.rows = rows;
        self.len = len;
        self.win = win;
        if let (Some(first), Some(last)) = (self.rows.first(), self.rows.last()) {
            let (newest, oldest) = (first.id, last.id);
            if let Some(a) = self.anchor
                && !self.rows.iter().any(|e| e.id == a)
            {
                self.anchor = Some(if a > newest { newest } else { oldest });
            }
            match self.view {
                Some(v) if v > newest && self.anchor.is_some() => self.view = Some(oldest),
                Some(v) if v > newest => {
                    self.view = None;
                    self.follow = true;
                }
                Some(v) if v < oldest => self.view = Some(oldest),
                _ => {}
            }
        }
        self.fetched = Some((self.view, win, ver));
    }

    pub fn page(&self) -> usize {
        self.hits.ids.len().saturating_sub(1).max(1)
    }

    pub fn diff_page(&self) -> usize {
        self.hits
            .diff
            .map_or(DIFF_PAGE_DEFAULT, |r| usize::from(r.height))
            .max(1)
    }

    pub fn select(&mut self, id: u64) {
        self.anchor = Some(id.max(1));
        self.follow = false;
        self.reveal();
    }

    // keeps the selected row on screen, and pins the view so arrivals cannot push it away
    fn reveal(&mut self) {
        let Some(sel) = self.anchor else { return };
        let (Some(first), Some(last)) = (self.rows.first(), self.rows.last()) else {
            self.view = Some(sel);
            return;
        };
        let (newest, oldest) = (first.id, last.id);
        if (oldest..=newest).contains(&sel) {
            if self.view.is_none() {
                self.view = Some(oldest);
            }
        } else if sel < oldest {
            self.view = Some(sel);
        } else {
            let page = self.win.max(1) as u64;
            self.view = Some(sel.saturating_sub(page - 1).max(1));
        }
    }

    // moves the selection by rows; with none selected the top visible row is taken
    pub fn step(&mut self, older: bool, by: usize) {
        let by = by.max(1) as u64;
        match self.anchor {
            None => {
                if let Some(top) = self.rows.first().map(|e| e.id) {
                    self.select(top);
                }
            }
            Some(id) => self.select(if older {
                id.saturating_sub(by)
            } else {
                id.saturating_add(by)
            }),
        }
    }

    // moves the view without touching the selection
    pub fn scroll(&mut self, older: bool, by: usize) {
        let by = by.max(1) as u64;
        let Some(bottom) = self.view.or_else(|| self.rows.last().map(|e| e.id)) else {
            return;
        };
        if older && self.len <= self.rows.len() {
            return;
        }
        if older {
            self.view = Some(bottom.saturating_sub(by).max(1));
            self.follow = false;
        } else if self.view.is_some() {
            self.view = Some(bottom.saturating_add(by));
        }
    }

    pub fn resume(&mut self) {
        self.anchor = None;
        self.view = None;
        self.follow = true;
    }

    pub fn open(&mut self) -> Option<Entry> {
        let id = self.anchor?;
        let entry = self.rows.iter().find(|e| e.id == id)?.clone();
        self.req += 1;
        self.diff = Some(OpenDiff {
            req: self.req,
            entry: entry.clone(),
            body: DiffBody::Loading,
            scroll: 0,
        });
        Some(entry)
    }

    // a result counts only for the request still on screen
    pub fn finish(&mut self, req: u64, view: DiffView) -> bool {
        match &mut self.diff {
            Some(d) if d.req == req && matches!(d.body, DiffBody::Loading) => {
                d.body = DiffBody::Ready(view);
                true
            }
            _ => false,
        }
    }

    pub fn close_diff(&mut self) -> bool {
        self.diff.take().is_some()
    }

    pub fn scroll_diff(&mut self, down: bool, by: usize) {
        let page = self.diff_page();
        if let Some(OpenDiff {
            body: DiffBody::Ready(v),
            scroll,
            ..
        }) = &mut self.diff
        {
            let max = diff_total(v).saturating_sub(page);
            *scroll = if down {
                scroll.saturating_add(by).min(max)
            } else {
                scroll.saturating_sub(by)
            };
        }
    }
}

pub struct ViewState {
    pub sel: usize,
    pub feed: FeedUi,
    pub confirm_revoke: Option<u64>,
    pub quitting: bool,
    pub theme: Theme,
    pub now_ms: u64,
    pub t: Instant,
    pub epoch: Instant,
    pub rates: Rates,
    pub scene: Scene,
    pub trans: Option<Instant>,
    pub focused: bool,
    pub active_at: Instant,
    rtt: Hist,
    rtt_seen: u32,
    nums: [Tween; N_NUMS],
    bars: [Tween; 3],
    chips: Vec<Chip>,
    primed: bool,
    // the card on top in the last frame, and since when; answer keys go to it alone
    pub node_card: Option<NodeCard>,
    // the exec card the last frame drew, and whether part of its command was left out
    pub exec_drawn: Cell<Option<(u64, bool)>>,
}

// a card that takes answer keys: a pairing of the session, its code check, an exec request or a code compare
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Card {
    Pairing(u64),
    Confirm([u8; 8]),
    Exec(u64),
    Peer(u64),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NodeCard {
    pub card: Card,
    pub since: Instant,
}

const BAR_SNAPSHOT: usize = 0;
const BAR_WARM: usize = 1;
const BAR_HITS: usize = 2;

impl ViewState {
    pub fn new(depth: Depth, now: Instant) -> Self {
        Self {
            sel: 0,
            feed: FeedUi::default(),
            confirm_revoke: None,
            quitting: false,
            theme: Theme::new(depth),
            now_ms: 0,
            t: now,
            epoch: now,
            rates: Rates::default(),
            scene: Scene::Blank,
            trans: None,
            focused: true,
            active_at: now,
            rtt: Hist::default(),
            rtt_seen: 0,
            nums: [Tween::new(0.0, now); N_NUMS],
            bars: [Tween::new(0.0, now); 3],
            chips: Vec::new(),
            primed: false,
            node_card: None,
            exec_drawn: Cell::new(None),
        }
    }

    pub fn observe(&mut self, s: &UiSnapshot, now: Instant, wall_ms: u64) {
        self.t = now;
        self.now_ms = wall_ms;
        let top = front_card(s, self);
        if top != self.node_card.map(|c| c.card) {
            self.node_card = top.map(|card| NodeCard { card, since: now });
        }
        self.rates.observe(s, now);
        if s.role == Role::Guest
            && let Some(p) = s.peers.first()
            && p.rtt_us > 0
            && p.rtt_us != self.rtt_seen
        {
            self.rtt.push(p.rtt_us as f32);
            self.rtt_seen = p.rtt_us;
        }
        let st = &s.stats;
        let g = &s.guest;
        let nums = [
            st.files, st.commits, st.merged, st.refused, g.hits, g.misses,
        ];
        let snap = match s.peers.first().map(|p| &p.state) {
            _ if s.role == Role::Host => 0.0,
            Some(ConnState::Syncing { done, total }) => ratio(*done, *total),
            Some(ConnState::Live) => 1.0,
            _ => 0.0,
        };
        let bars = [
            snap,
            ratio(g.prefetch_done, g.prefetch_total),
            ratio(g.hits, g.hits + g.misses),
        ];
        for (tw, v) in self.nums.iter_mut().zip(nums) {
            if self.primed {
                tw.set(v as f64, now);
            } else {
                *tw = Tween::new(v as f64, now);
            }
        }
        for (tw, v) in self.bars.iter_mut().zip(bars) {
            if self.primed {
                tw.set(v, now);
            } else {
                *tw = Tween::new(v, now);
            }
        }
        self.chips.retain(|c| s.peers.iter().any(|p| p.id == c.id));
        for p in &s.peers {
            let kind = state_kind(&p.state);
            match self.chips.iter_mut().find(|c| c.id == p.id) {
                Some(c) if c.kind != kind => (c.kind, c.at) = (kind, now),
                Some(_) => {}
                None => self.chips.push(Chip {
                    id: p.id,
                    kind,
                    at: now,
                }),
            }
        }
        self.primed = true;
    }

    fn num(&self, i: usize) -> u64 {
        self.nums[i].value(self.t).round().max(0.0) as u64
    }

    fn bar(&self, i: usize) -> f64 {
        self.bars[i].value(self.t)
    }

    fn pulse(&self, id: u64) -> f32 {
        self.chips
            .iter()
            .find(|c| c.id == id)
            .map_or(0.0, |c| anim::pulse(progress(c.at, self.t, PULSE)))
    }

    // input or a state change brings the ambient spinner back to full speed
    pub fn touch(&mut self, now: Instant) {
        self.active_at = now;
    }

    fn spin_period(&self) -> Duration {
        if self.t.saturating_duration_since(self.active_at) >= IDLE_AFTER {
            SPIN_IDLE
        } else {
            SPIN
        }
    }

    fn spin(&self) -> &'static str {
        SPINNER[spin_index(self.epoch, self.t, self.spin_period())]
    }

    fn breath(&self) -> f32 {
        breathe(self.epoch, self.t)
    }

    fn fast(&self, s: &UiSnapshot) -> bool {
        self.trans.is_some()
            || self.nums.iter().chain(&self.bars).any(|n| n.moving(self.t))
            || self.chips.iter().any(|c| self.t < c.at + PULSE)
            || s.notices
                .back()
                .is_some_and(|(ts, _)| fresh(*ts, self.now_ms))
            || self
                .feed
                .rows
                .first()
                .is_some_and(|e| fresh(e.ts_ms, self.now_ms))
    }

    // the next instant something on screen changes by itself; none means sleep until an event
    pub fn deadline(&self, s: &UiSnapshot) -> Option<Instant> {
        if !self.focused {
            return None;
        }
        let fast = self.fast(s).then(|| self.t + FRAME);
        let spin = spinning(s, self).then(|| next_spin(self.epoch, self.t, self.spin_period()));
        [fast, spin, self.rates.due()].into_iter().flatten().min()
    }
}

fn fresh(ts: u64, now_ms: u64) -> bool {
    ts <= now_ms + 50 && now_ms.saturating_sub(ts) < NOTICE_FADE_MS
}

fn transitional(st: &ConnState) -> bool {
    matches!(
        st,
        ConnState::Waiting
            | ConnState::Discovering
            | ConnState::Handshaking
            | ConnState::Pairing { .. }
            | ConnState::Syncing { .. }
            | ConnState::Disconnected { .. }
    )
}

fn spinning(s: &UiSnapshot, vs: &ViewState) -> bool {
    if vs.quitting || s.pairing.is_some() {
        return true;
    }
    match s.role {
        Role::Host => s.peers.is_empty() || s.peers.iter().any(|p| transitional(&p.state)),
        Role::Guest | Role::Peer => match phase(s) {
            Phase::Live => s.guest.inflight > 0,
            _ => true,
        },
    }
}

pub fn guest_prompt(s: &UiSnapshot) -> Option<(String, [u8; 8])> {
    if let Some(p) = &s.pairing
        && let Some(sas) = p.sas
    {
        return Some((p.name.as_str().to_owned(), sas));
    }
    s.peers.iter().find_map(|p| match p.state {
        ConnState::Pairing { sas } if s.role == Role::Guest => {
            Some((p.name.as_str().to_owned(), sas))
        }
        _ => None,
    })
}

// whether the activity panel is the thing the keyboard and mouse act on
pub fn feed_live(s: &UiSnapshot, vs: &ViewState) -> bool {
    vs.feed.on
        && match s.role {
            Role::Host => vs.confirm_revoke.is_none() && s.pairing.is_none(),
            Role::Guest | Role::Peer => {
                guest_prompt(s).is_none()
                    && matches!(phase(s), Phase::Warm | Phase::Live | Phase::Offline)
            }
        }
}

fn feed_focused(s: &UiSnapshot, vs: &ViewState) -> bool {
    feed_live(s, vs)
        && match s.role {
            Role::Host => vs.feed.focus == Focus::Activity,
            Role::Guest | Role::Peer => vs.feed.anchor.is_some() || !vs.feed.follow,
        }
}

// mouse reporting is on only where the activity panel can be clicked, so codes elsewhere stay selectable
pub fn wants_mouse(vs: &ViewState) -> bool {
    vs.feed.on && !vs.quitting && matches!(vs.scene, Scene::Host | Scene::GuestLive | Scene::Diff)
}

fn host_areas(area: Rect, s: &UiSnapshot) -> [Rect; 5] {
    let compact = area.height < COMPACT_H;
    let head_h = if compact { 1 } else { 4 };
    let room = area.height.saturating_sub(head_h + 2);
    let want = if s.peers.is_empty() {
        4
    } else {
        s.peers.len() as u16 + 3
    };
    let guests_h = want.clamp(3, (room * 11 / 20).max(3));
    Layout::vertical([
        Constraint::Length(head_h),
        Constraint::Length(guests_h),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area)
}

fn guest_areas(area: Rect, s: &UiSnapshot) -> [Rect; 4] {
    let compact = area.height < COMPACT_H;
    let head_h = if compact { 1 } else { 4 };
    let ph = phase(s);
    let room = area.height.saturating_sub(head_h + 1);
    let (main_h, act_min) = match ph {
        Phase::Pick => (room, 0),
        Phase::Connect | Phase::Pair | Phase::Snapshot | Phase::Mount => (6.min(room), 3),
        _ => (
            live_height(s, area.width).min(room.saturating_sub(3).max(3)),
            3,
        ),
    };
    Layout::vertical([
        Constraint::Length(head_h),
        Constraint::Length(main_h),
        Constraint::Min(act_min),
        Constraint::Length(1),
    ])
    .areas(area)
}

// how many feed rows the activity panel shows at this size, so the window is fetched for exactly that
pub fn feed_rows(s: &UiSnapshot, area: Rect) -> usize {
    if area.width < TINY_W || area.height < TINY_H {
        return 0;
    }
    let act = match s.role {
        Role::Host => host_areas(area, s)[2],
        Role::Guest | Role::Peer => guest_areas(area, s)[2],
    };
    let inner = Panel::inner(act);
    if inner.width == 0 || inner.height == 0 {
        return 0;
    }
    activity_split(s, inner).rows
}

pub fn scene(s: &UiSnapshot, vs: &ViewState, area: Rect) -> Scene {
    if area.width < TINY_W || area.height < TINY_H {
        return Scene::Tiny;
    }
    if vs.feed.diff.is_some() && feed_live(s, vs) {
        return Scene::Diff;
    }
    match s.role {
        Role::Host => match (vs.confirm_revoke, &s.pairing) {
            (Some(id), _) => Scene::HostRevoke(id),
            (None, Some(p)) => Scene::HostPair(p.peer),
            (None, None) => Scene::Host,
        },
        Role::Guest if guest_prompt(s).is_some() => Scene::GuestPrompt,
        Role::Guest | Role::Peer => match phase(s) {
            Phase::Pick => Scene::GuestPick,
            Phase::Connect | Phase::Pair | Phase::Snapshot | Phase::Mount => Scene::GuestSetup,
            Phase::Warm | Phase::Live | Phase::Offline => Scene::GuestLive,
        },
    }
}

// returns where the frame put clickable rows and the diff body
pub fn draw(f: &mut Frame, s: &UiSnapshot, vs: &ViewState) -> Hits {
    let area = f.area();
    if area.width < TINY_W || area.height < TINY_H {
        draw_tiny(f.buffer_mut(), area, s, vs);
        return Hits::default();
    }
    if vs.feed.diff.is_some() && feed_live(s, vs) {
        return draw_diff(f, area, s, vs);
    }
    match s.role {
        Role::Host => draw_host(f, area, s, vs),
        Role::Guest | Role::Peer => draw_guest(f, area, s, vs),
    }
}

fn host_body_areas(body: Rect, s: &UiSnapshot) -> [Rect; 3] {
    let room = body.height.saturating_sub(1);
    let want = if s.peers.is_empty() {
        4
    } else {
        s.peers.len() as u16 + 3
    };
    let guests_h = want.clamp(3, (room * 11 / 20).max(3));
    Layout::vertical([
        Constraint::Length(guests_h),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(body)
}

fn guest_body_areas(body: Rect, s: &UiSnapshot) -> [Rect; 2] {
    let room = body.height;
    let (main_h, act_min) = match phase(s) {
        Phase::Pick => (room, 0),
        Phase::Connect | Phase::Pair | Phase::Snapshot | Phase::Mount => (6.min(room), 3),
        _ => (
            live_height(s, body.width).min(room.saturating_sub(3).max(3)),
            3,
        ),
    };
    Layout::vertical([Constraint::Length(main_h), Constraint::Min(act_min)]).areas(body)
}

// the scene the body shows, for dissolves between scenes; the shell owns the size floor
pub fn body_scene(s: &UiSnapshot, vs: &ViewState) -> Scene {
    if vs.feed.diff.is_some() && feed_live(s, vs) {
        return Scene::Diff;
    }
    match s.role {
        Role::Host => match (vs.confirm_revoke, &s.pairing) {
            (Some(id), _) => Scene::HostRevoke(id),
            (None, Some(p)) => Scene::HostPair(p.peer),
            (None, None) => Scene::Host,
        },
        Role::Guest if guest_prompt(s).is_some() => Scene::GuestPrompt,
        Role::Guest | Role::Peer => match phase(s) {
            Phase::Pick => Scene::GuestPick,
            Phase::Connect | Phase::Pair | Phase::Snapshot | Phase::Mount => Scene::GuestSetup,
            Phase::Warm | Phase::Live | Phase::Offline => Scene::GuestLive,
        },
    }
}

// how many feed rows the activity panel shows in `body`
pub fn body_feed_rows(s: &UiSnapshot, body: Rect) -> usize {
    let act = match s.role {
        Role::Host => host_body_areas(body, s)[1],
        Role::Guest | Role::Peer => guest_body_areas(body, s)[1],
    };
    let inner = Panel::inner(act);
    if inner.width == 0 || inner.height == 0 {
        return 0;
    }
    activity_split(s, inner).rows
}

// the session screen without its header, key row or prompt cards: the shell draws those
pub fn draw_body(f: &mut Frame, body: Rect, s: &UiSnapshot, vs: &ViewState) -> Hits {
    if vs.feed.diff.is_some() && feed_live(s, vs) {
        return diff_body(f, body, vs);
    }
    match s.role {
        Role::Host => host_body(f, host_body_areas(body, s), s, vs),
        Role::Guest | Role::Peer => guest_body(f, guest_body_areas(body, s), s, vs),
    }
}

pub fn key_hints(s: &UiSnapshot, vs: &ViewState) -> Vec<(&'static str, &'static str)> {
    if vs.feed.diff.is_some() && feed_live(s, vs) {
        return diff_keys(vs);
    }
    if !vs.quitting
        && let Some(a) = node_ask(s, vs)
    {
        return node_keys(&a, vs);
    }
    match s.role {
        Role::Host => host_keys(s, vs),
        Role::Guest | Role::Peer => guest_keys(s, vs),
    }
}

// the pairing and revoke cards, drawn over whatever view is current
pub fn draw_prompts(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    match s.role {
        Role::Host => host_modal(f, area, s, vs),
        Role::Guest | Role::Peer => guest_modal(f, area, s, vs),
    }
    node_modal(f, area, s, vs);
}

fn node_modal(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    match node_ask(s, vs) {
        Some(NodeAsk::Exec(p)) => exec_card(f, area, p, vs),
        Some(NodeAsk::Peer(p)) => {
            vs.exec_drawn.set(None);
            pairing_card(f, area, &peer_pairing(p), vs);
        }
        None => vs.exec_drawn.set(None),
    }
}

// whether a card is waiting for an answer
pub fn prompt_open(s: &UiSnapshot, vs: &ViewState) -> bool {
    let own = match s.role {
        Role::Host => vs.confirm_revoke.is_some() || s.pairing.is_some(),
        Role::Guest | Role::Peer => guest_prompt(s).is_some(),
    };
    own || node_ask(s, vs).is_some()
}

pub enum NodeAsk<'a> {
    Exec(&'a ExecPrompt),
    Peer(&'a PeerPrompt),
}

// the card answer keys would reach: the session's own pairing or code check, else the peer node's card
pub fn front_card(s: &UiSnapshot, vs: &ViewState) -> Option<Card> {
    if vs.confirm_revoke.is_some() {
        return None;
    }
    if let Some(p) = &s.pairing {
        return Some(Card::Pairing(p.peer));
    }
    if let Some((_, sas)) = guest_prompt(s) {
        return Some(Card::Confirm(sas));
    }
    node_ask(s, vs).map(|a| match a {
        NodeAsk::Exec(p) => Card::Exec(p.id),
        NodeAsk::Peer(p) => Card::Peer(p.id),
    })
}

// whether the exec card was drawn whole in the last frame from a request nothing cut on its way here;
// remembering it needs every byte seen
pub fn exec_whole(vs: &ViewState, p: &ExecPrompt) -> bool {
    !p.truncated && vs.exec_drawn.get() == Some((p.id, false))
}

// the peer node's card: the oldest exec request, then the oldest code compare, once no card of the session is up
pub fn node_ask<'a>(s: &'a UiSnapshot, vs: &ViewState) -> Option<NodeAsk<'a>> {
    if vs.confirm_revoke.is_some() || s.pairing.is_some() || guest_prompt(s).is_some() {
        return None;
    }
    s.exec_asks
        .first()
        .map(NodeAsk::Exec)
        .or_else(|| s.peer_asks.first().map(NodeAsk::Peer))
}

const PEER_KEYS: &[(&str, &str)] = &[("a", "approve"), ("v", "as viewer"), ("r", "reject")];
// a machine that opened the session itself is approved as editor only by its own key
const PEER_IN_KEYS: &[(&str, &str)] = &[("a", "approve"), ("e", "as editor"), ("r", "reject")];
const EXEC_KEYS: &[(&str, &str)] = &[
    ("a", "allow once"),
    ("A", "allow and remember"),
    ("r", "reject"),
    ("d", "deny machine"),
];

// the exec keys without `A`, for a card whose command is not shown whole
const EXEC_KEYS_PART: &[(&str, &str)] =
    &[("a", "allow once"), ("r", "reject"), ("d", "deny machine")];

fn exec_keys(vs: &ViewState, p: &ExecPrompt) -> &'static [(&'static str, &'static str)] {
    if exec_whole(vs, p) {
        EXEC_KEYS
    } else {
        EXEC_KEYS_PART
    }
}

fn node_keys(a: &NodeAsk<'_>, vs: &ViewState) -> Vec<(&'static str, &'static str)> {
    let mut v = match a {
        NodeAsk::Exec(p) => exec_keys(vs, p).to_vec(),
        NodeAsk::Peer(p) if p.incoming => PEER_IN_KEYS.to_vec(),
        NodeAsk::Peer(_) => PEER_KEYS.to_vec(),
    };
    v.push(("q", "quit"));
    v
}

// who asks and what accepting allows; all of it is what the server or the machine says, only the code is checked
fn peer_facts(p: &PeerPrompt) -> Vec<String> {
    let mut about = Vec::new();
    if !p.machine.is_empty() {
        about.push(format!("machine {}", clean(&p.machine, 40)));
    }
    let platform: Vec<String> = [p.os.as_str(), p.arch.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| clean(s, 24))
        .collect();
    if !platform.is_empty() {
        about.push(platform.join(" "));
    }
    if p.sandbox {
        about.push("sandbox".to_owned());
    }
    if p.ephemeral {
        about.push("ephemeral".to_owned());
    }
    let mut facts = Vec::new();
    if !about.is_empty() {
        facts.push(about.join("  "));
    }
    if !p.project.is_empty() {
        facts.push(format!("project {}", clean(&p.project, 48)));
    }
    let earlier = match p.via.as_str() {
        "local" => Some("approved here locally"),
        "vouch" => Some("approved here by a vouch"),
        "sas" => Some("approved here by code"),
        _ => None,
    };
    if let Some(how) = earlier.filter(|_| !p.incoming) {
        facts.push(format!("{how}; it has not approved this machine"));
    }
    facts.push("as viewer it may only look here; as editor it may also run commands".to_owned());
    facts
}

fn peer_pairing(p: &PeerPrompt) -> Pairing<'_> {
    let role = crate::tui::ceiling_word(p.role);
    let (title, how) = if p.incoming {
        ("Machine opens a session", "opens a session to this machine")
    } else {
        ("Compare codes", "this machine opens a session to it")
    };
    let named = if p.unverified {
        "  name unverified (from the server)"
    } else {
        ""
    };
    Pairing {
        who: "machine",
        name: p.name.as_str(),
        code: Some(sas_text(&p.sas)),
        title,
        detail: Some(format!("{}  {how}, as {role}{named}", fpr_text(&p.fpr))),
        facts: peer_facts(p),
        expires_ms: (p.expires_ms > 0).then_some(p.expires_ms),
        keys: if p.incoming { PEER_IN_KEYS } else { PEER_KEYS },
        hint: "approve only if the other machine shows the same code",
    }
}

// one argument as a shell would need it typed, with anything unprintable spelled out
pub fn shell_word(a: &str) -> String {
    let plain = !a.is_empty()
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
    if plain {
        return a.to_owned();
    }
    let mut out = String::with_capacity(a.len() + 2);
    out.push('\'');
    for c in a.chars() {
        match c {
            '\'' => out.push_str("'\\''"),
            c if is_hidden_char(c) => {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

// the command exactly as asked, escaped for the terminal; a shell string is marked as one
pub fn exec_text(c: &ExecCmd) -> String {
    match c {
        ExecCmd::Argv(a) => a
            .iter()
            .map(|x| shell_word(x))
            .collect::<Vec<_>>()
            .join(" "),
        ExecCmd::Shell(sh) => format!("{} {}", crate::exec::spawn::shell_label(), shell_word(sh)),
    }
}

// splits by display width, breaking inside words when one is wider than a line
fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut line = String::new();
    let mut w = 0;
    for c in text.chars() {
        let cw = str_width(c.encode_utf8(&mut [0u8; 4]));
        if w + cw > width && !line.is_empty() {
            out.push(std::mem::take(&mut line));
            w = 0;
        }
        line.push(c);
        w += cw;
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

// how many of `lines` to show from the start and from the end when `room` rows are free, and the bytes of
// the ones between that a marker row stands for; everything shows when it fits
pub fn head_and_tail(lines: &[String], room: usize) -> (usize, Option<usize>, usize) {
    if lines.len() <= room {
        return (lines.len(), None, 0);
    }
    let avail = room.saturating_sub(1);
    let head = avail.div_ceil(2);
    let tail = avail - head;
    let hidden = lines[head..lines.len() - tail]
        .iter()
        .map(String::len)
        .sum();
    (head, Some(hidden), tail)
}

fn exec_card(f: &mut Frame, area: Rect, p: &ExecPrompt, vs: &ViewState) {
    let t = &vs.theme;
    let inner_w = area.width.saturating_sub(10).clamp(20, 90);
    let cmd = hard_wrap(&exec_text(&p.cmd), usize::from(inner_w));
    let env = if p.env.is_empty() {
        "none".to_owned()
    } else {
        clean(&p.env.join(" "), 400)
    };
    let mut facts = vec![
        format!("in {}", clean(&p.cwd, 400)),
        format!("env {env}  pty {}", if p.pty { "yes" } else { "no" }),
    ];
    if p.stdin {
        facts.push("stdin open: the caller can send this job input while it runs".to_owned());
    }
    if !p.limits.is_empty() {
        facts.push(format!("limits {}", p.limits));
    }
    let facts: Vec<String> = facts
        .iter()
        .flat_map(|l| hard_wrap(l, usize::from(inner_w)))
        .collect();
    // name, detail, gap, the cut note, command, gap, facts, countdown, gap, keys
    let fixed = 3 + u16::from(p.truncated) + 1 + facts.len() as u16 + 1 + 1 + 1;
    let want_h = fixed + cmd.len() as u16 + 2;
    let inner = card(f, area, inner_w + 6, want_h, "Run a command here?", vs);
    let room = inner.height.saturating_sub(fixed);
    let buf = f.buffer_mut();
    let r = inner.right();
    let bottom = inner.bottom();
    let mut y = inner.y;
    let x = put(buf, inner.x, y, "machine", r, t.dim);
    let x = put(buf, x, y, "  ", r, Style::new());
    put(
        buf,
        x,
        y,
        &mid_trunc(
            &clean(p.caller.as_str(), NAME_COLS),
            usize::from(r.saturating_sub(x)),
        ),
        r,
        t.bold,
    );
    y += 1;
    let detail = format!(
        "{}  may act here as {}",
        fpr_text(&p.fpr),
        crate::tui::ceiling_word(p.role)
    );
    put(buf, inner.x, y, &detail, r, t.dim);
    y += 2;
    let (head, hidden, tail) = head_and_tail(&cmd, usize::from(room));
    let mut cut = hidden.is_some();
    let mut line = |y: &mut u16, text: &str, style: Style, cut: &mut bool| {
        if *y >= bottom {
            *cut = true;
            return;
        }
        put(buf, inner.x, *y, text, r, style);
        *y += 1;
    };
    for l in &cmd[..head] {
        line(&mut y, l, t.bold, &mut cut);
    }
    if p.truncated {
        line(
            &mut y,
            "cut on the way here: remember (A) is off",
            t.warn,
            &mut cut,
        );
    }
    if let Some(n) = hidden
        && room > 0
    {
        let marker =
            format!("[{n} bytes hidden] remember (A) is off until the whole command shows");
        line(
            &mut y,
            &mid_trunc(&marker, usize::from(inner.width)),
            t.warn,
            &mut cut,
        );
    }
    for l in &cmd[cmd.len() - tail..] {
        line(&mut y, l, t.bold, &mut cut);
    }
    y += 1;
    for l in &facts {
        line(&mut y, l, t.dim, &mut cut);
    }
    if p.expires_ms > 0 && y < bottom {
        let left = p.expires_ms.saturating_sub(vs.now_ms);
        let label = format!(" {}", fmt_secs(left.div_ceil(1000)));
        let lw = str_width(&label) as u16;
        let bw = inner.width.saturating_sub(lw);
        widgets::bar(
            buf,
            Rect::new(inner.x, y, bw, 1),
            left as f64 / PAIR_WINDOW_MS as f64,
            t,
            &Fill::Gradient,
        );
        put(buf, inner.x + bw, y, &label, r, t.dim);
        y += 1;
    }
    y += 1;
    vs.exec_drawn.set(Some((p.id, cut)));
    if y < bottom {
        centre_keys(buf, inner, y, exec_keys(vs, p), t);
    }
}

// glyph, text and colour of the session badge for the app header
pub fn badge_parts(s: &UiSnapshot, vs: &ViewState) -> (&'static str, String, Rgb) {
    let b = badge(s, vs);
    (b.glyph, b.text, b.rgb)
}

struct Badge {
    glyph: &'static str,
    text: String,
    rgb: Rgb,
}

fn breathing(base: Rgb, vs: &ViewState) -> Rgb {
    // sixteen colours have no in-between shades, so the role colour stays fixed
    if vs.theme.depth == Depth::Ansi16 {
        return base;
    }
    let t = &vs.theme;
    t.tone_rgb(theme::FAINT)
        .mix(t.tone_rgb(base), 0.45 + 0.55 * vs.breath())
}

fn host_badge(s: &UiSnapshot, vs: &ViewState) -> Badge {
    let n = s.peers.len();
    let live = s
        .peers
        .iter()
        .filter(|p| p.state == ConnState::Live)
        .count();
    let (glyph, text, rgb) = if vs.quitting {
        (vs.spin(), "stopping".to_owned(), theme::WARN)
    } else if s.pairing.is_some() {
        ("●", "pairing request".into(), breathing(theme::WARN, vs))
    } else if n == 0 {
        (vs.spin(), "waiting for guests".into(), theme::ACCENT)
    } else if s.peers.iter().any(|p| transitional(&p.state)) {
        (vs.spin(), format!("{live}/{n} live, syncing"), theme::INFO)
    } else {
        let what = if n == 1 { "guest" } else { "guests" };
        ("●", format!("{n} {what} live"), theme::OK)
    };
    Badge { glyph, text, rgb }
}

fn guest_badge(s: &UiSnapshot, vs: &ViewState) -> Badge {
    let now = vs.now_ms;
    let (glyph, text, rgb) = if vs.quitting {
        (vs.spin(), "unmounting".to_owned(), theme::WARN)
    } else {
        match phase(s) {
            Phase::Pick if s.discovering => (vs.spin(), "scanning".into(), theme::ACCENT),
            Phase::Pick => (vs.spin(), "starting".into(), theme::DIM),
            Phase::Connect => (vs.spin(), "connecting".into(), theme::INFO),
            Phase::Pair => ("●", "confirm the code".into(), breathing(theme::WARN, vs)),
            Phase::Snapshot => (
                vs.spin(),
                format!("syncing {:.0}%", vs.bar(BAR_SNAPSHOT) * 100.0),
                theme::INFO,
            ),
            Phase::Mount => (vs.spin(), "mounting".into(), theme::INFO),
            Phase::Warm => (vs.spin(), "live, warming cache".into(), theme::OK),
            Phase::Live => ("●", "live".into(), theme::OK),
            Phase::Offline => {
                let since = match s.peers.first().map(|p| &p.state) {
                    Some(ConnState::Disconnected { since_ms, .. }) => *since_ms,
                    _ => now,
                };
                (
                    "●",
                    format!(
                        "reconnecting, offline {}",
                        fmt_secs(now.saturating_sub(since) / 1000)
                    ),
                    breathing(theme::ERR, vs),
                )
            }
        }
    };
    Badge { glyph, text, rgb }
}

fn badge(s: &UiSnapshot, vs: &ViewState) -> Badge {
    match s.role {
        Role::Host => host_badge(s, vs),
        Role::Guest | Role::Peer => guest_badge(s, vs),
    }
}

fn badge_width(b: &Badge) -> u16 {
    (str_width(b.glyph) + 1 + str_width(&b.text)) as u16
}

fn draw_badge(buf: &mut Buffer, x: u16, y: u16, right: u16, b: &Badge, t: &Theme) -> u16 {
    let x = put(buf, x, y, b.glyph, right, t.fg(b.rgb));
    let x = put(buf, x, y, " ", right, Style::new());
    put(buf, x, y, &b.text, right, t.fg(b.rgb))
}

fn role_word(s: &UiSnapshot) -> &'static str {
    match s.role {
        Role::Host => "host",
        Role::Guest | Role::Peer => "join",
    }
}

fn project(s: &UiSnapshot) -> String {
    s.project
        .as_ref()
        .map_or_else(|| "-".to_owned(), |n| clean(n.as_str(), NAME_COLS))
}

fn wordmark(buf: &mut Buffer, x: u16, y: u16, right: u16, s: &UiSnapshot, t: &Theme) -> u16 {
    let x = gradient(buf, x, y, "proj", right, t, t.bold);
    put(buf, x, y, &format!(" {}", role_word(s)), right, t.dim)
}

fn header(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.border)
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let buf = f.buffer_mut();
    let right = area.right().saturating_sub(2);
    let y = area.y;
    let mut x = put(buf, area.x + 1, y, " ", right, Style::new());
    x = wordmark(buf, x, y, right, s, t);
    x = put(buf, x, y, " ", right, Style::new());
    let b = badge(s, vs);
    let bw = badge_width(&b) + 2;
    let bx = right.saturating_sub(bw).max(x + 1);
    put(buf, bx, y, " ", right, Style::new());
    let bx = draw_badge(buf, bx + 1, y, right, &b, t);
    put(buf, bx, y, " ", right, Style::new());
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let peer_addr = match s.role {
        Role::Host => match (s.listen, &s.host_addr) {
            (Some(l), Some(a)) => Some(("listen", format!("{l}  online {a}"))),
            (Some(l), None) => Some(("listen", l.to_string())),
            (None, Some(a)) => Some(("online", a.clone())),
            (None, None) => None,
        },
        Role::Guest | Role::Peer => {
            let host = s.peers.first().map(|p| clean(p.name.as_str(), NAME_COLS));
            let addr = s.host_addr.clone();
            match (host, addr) {
                (Some(h), Some(a)) => Some(("host", format!("{h}  {a}"))),
                (Some(h), None) => Some(("host", h)),
                (None, Some(a)) => Some(("host", a)),
                (None, None) => None,
            }
        }
    };
    let iw = usize::from(inner.width);
    let (r, y1) = (inner.right(), inner.y);
    let mut used_right = 0;
    if let Some((label, v)) = &peer_addr {
        let room = iw.saturating_sub(24);
        let v = mid_trunc(v, room.saturating_sub(label.len() + 2));
        let full = format!("{label}  {v}");
        let x0 = put_right(buf, inner, y1, &full, t.text);
        put(buf, x0, y1, label, r, t.dim);
        used_right = str_width(&full) + 2;
    }
    let x = put(buf, inner.x, y1, "project  ", r, t.dim);
    let room = iw.saturating_sub(9 + used_right);
    put(buf, x, y1, &mid_trunc(&project(s), room), r, t.bold);
    if inner.height < 2 {
        return;
    }
    let (label, path) = match s.role {
        Role::Host => ("root     ", s.root.as_ref()),
        Role::Guest | Role::Peer => ("mount    ", s.mount.as_ref()),
    };
    let p = path.map_or_else(|| "-".to_owned(), |p| clean_path(&p.to_string_lossy()));
    let x = put(buf, inner.x, y1 + 1, label, r, t.dim);
    put(
        buf,
        x,
        y1 + 1,
        &mid_trunc(&p, iw.saturating_sub(9)),
        r,
        t.text,
    );
}

fn header_compact(buf: &mut Buffer, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let right = area.right().saturating_sub(1);
    let mut x = wordmark(buf, area.x + 1, area.y, right, s, t);
    let b = badge(s, vs);
    let bx = right.saturating_sub(badge_width(&b));
    x = put(buf, x, area.y, "  ", bx, Style::new());
    let room = usize::from(bx.saturating_sub(x + 1));
    put(buf, x, area.y, &mid_trunc(&project(s), room), bx, t.bold);
    draw_badge(buf, bx.max(x), area.y, right, &b, t);
}

// a rounded box with its title, count and meta set into the top border; returns the text area inside it
fn boxed(
    buf: &mut Buffer,
    area: Rect,
    title: &str,
    count: Option<usize>,
    meta: &str,
    focused: bool,
    t: &Theme,
) -> Rect {
    let mut panel = Panel::new(title).meta(meta).focused(focused);
    if let Some(n) = count {
        panel = panel.count(n);
    }
    panel.draw(buf, area, t)
}

pub(crate) fn keys(buf: &mut Buffer, area: Rect, items: &[(&str, &str)], t: &Theme) {
    let right = area.right();
    let mut x = area.x + 1;
    for (i, (k, what)) in items.iter().enumerate() {
        if i > 0 {
            x = put(buf, x, area.y, "   ", right, Style::new());
        }
        x = put(buf, x, area.y, k, right, t.key);
        x = put(buf, x, area.y, " ", right, Style::new());
        x = put(buf, x, area.y, what, right, t.dim);
    }
}

fn chip(st: &ConnState, vs: &ViewState) -> Badge {
    let (glyph, text, rgb) = match st {
        ConnState::Waiting | ConnState::Discovering | ConnState::Handshaking => {
            (vs.spin(), "connecting".to_owned(), theme::INFO)
        }
        ConnState::Pairing { .. } => ("●", "pairing".into(), breathing(theme::WARN, vs)),
        ConnState::Syncing { done, total } if *total > 0 => (
            vs.spin(),
            format!("sync {}%", (done.saturating_mul(100) / total).min(100)),
            theme::INFO,
        ),
        ConnState::Syncing { .. } => (vs.spin(), "syncing".into(), theme::INFO),
        ConnState::Live => ("●", "live".into(), theme::OK),
        ConnState::Disconnected { since_ms, .. } => (
            "○",
            format!(
                "offline {}",
                fmt_secs(vs.now_ms.saturating_sub(*since_ms) / 1000)
            ),
            breathing(theme::ERR, vs),
        ),
    };
    Badge { glyph, text, rgb }
}

fn draw_chip(buf: &mut Buffer, x: u16, y: u16, right: u16, p: &PeerView, vs: &ViewState) {
    let t = &vs.theme;
    let mut b = chip(&p.state, vs);
    let pulse = vs.pulse(p.id);
    b.rgb = t
        .tone_rgb(b.rgb)
        .mix(t.tone_rgb(theme::WHITE), pulse * 0.65);
    let x = draw_badge(buf, x, y, right, &b, t);
    if pulse > 0.05 && !t.mono() {
        let start = x.saturating_sub(badge_width(&b));
        for cx in start..x.min(buf.area.right()) {
            buf[(cx, y)].modifier.insert(Modifier::BOLD);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Col {
    Name,
    Fpr,
    State,
    Rtt,
    Via,
    In,
    Out,
    Traffic,
    Pending,
}

// byte columns need a per-peer counter producer, else they only read zero
fn guest_cols(w: u16, bytes: bool, paths: bool) -> Vec<(Col, u16)> {
    let mut cols = Vec::with_capacity(9);
    if w >= 100 {
        cols.push((Col::Fpr, 9));
    }
    cols.extend([(Col::State, 13), (Col::Rtt, 8)]);
    if paths && w >= 48 {
        cols.push((Col::Via, 8));
    }
    if bytes && w >= 56 {
        cols.extend([(Col::In, 10), (Col::Out, 10)]);
    }
    let pending = w >= 64;
    let used = |c: &[(Col, u16)]| c.iter().map(|(_, w)| w + 1).sum::<u16>();
    if bytes && w >= 74 {
        let spark = w
            .saturating_sub(used(&cols) + 8 * u16::from(pending) + 19)
            .clamp(8, 30);
        cols.push((Col::Traffic, spark));
    }
    if pending {
        cols.push((Col::Pending, 7));
    }
    let name = w.saturating_sub(used(&cols) + 1).max(4);
    cols.insert(0, (Col::Name, name));
    cols
}

// the carrier a connection runs on, coloured by how good it is
pub(crate) fn path_word(p: Option<&super::PeerPath>, t: &Theme) -> (&'static str, Style) {
    match p.and_then(|p| p.via) {
        Some(super::Via::Direct) => ("direct", t.ok),
        Some(super::Via::Relay) => ("relay", t.info),
        Some(super::Via::Cloud) => ("cloud", t.info),
        None if p.is_some() => ("down", t.warn),
        None => ("lan", t.dim),
    }
}

fn guests(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let buf = f.buffer_mut();
    let inner = boxed(buf, area, "Guests", Some(s.peers.len()), "", false, t);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let r = inner.right();
    if s.peers.is_empty() {
        let x = put(buf, inner.x, inner.y, vs.spin(), r, t.accent);
        put(
            buf,
            x + 1,
            inner.y,
            "waiting for a guest to connect",
            r,
            t.text,
        );
        if s.listen.is_some() && inner.height > 1 {
            let x = put(buf, inner.x + 2, inner.y + 1, "on the guest run ", r, t.dim);
            put(buf, x, inner.y + 1, "proj join", r, t.accent);
        }
        return;
    }
    let bytes = s.io.iter().any(|p| p.tx > 0 || p.rx > 0);
    let cols = guest_cols(inner.width, bytes, !s.paths.is_empty());
    let mut x = inner.x;
    for (c, w) in &cols {
        let label = match c {
            Col::Name => "guest",
            Col::Fpr => "id",
            Col::State => "state",
            Col::Rtt => "rtt",
            Col::Via => "path",
            Col::In => "in",
            Col::Out => "out",
            Col::Traffic => "traffic",
            Col::Pending => "queue",
        };
        let lx = if *c == Col::Name { x + 2 } else { x };
        put(buf, lx, inner.y, label, (x + w).min(r), t.faint);
        x += w + 1;
    }
    let rows = usize::from(inner.height.saturating_sub(1));
    let sel = vs.sel.min(s.peers.len() - 1);
    let skip = (sel + 1).saturating_sub(rows);
    for (i, p) in s.peers.iter().enumerate().skip(skip).take(rows) {
        let y = inner.y + 1 + (i - skip) as u16;
        if i == sel {
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), t.sel);
        }
        let io = s.io.iter().find(|x| x.id == p.id);
        let (tx, rx) = vs.rates.peer(p.id);
        let mut x = inner.x;
        for (c, w) in &cols {
            let end = (x + w).min(r);
            match c {
                Col::Name => {
                    let mark = if i == sel { "› " } else { "  " };
                    let nx = put(buf, x, y, mark, end, t.accent);
                    let name = mid_trunc(
                        &clean(p.name.as_str(), NAME_COLS),
                        usize::from(w.saturating_sub(2)),
                    );
                    put(
                        buf,
                        nx,
                        y,
                        &name,
                        end,
                        if i == sel { t.bold } else { t.text },
                    );
                }
                Col::Fpr => {
                    put(buf, x, y, &fpr_text(&p.fpr)[..8], end, t.dim);
                }
                Col::State => draw_chip(buf, x, y, end, p, vs),
                Col::Rtt => {
                    put(buf, x, y, &fmt_rtt(p.rtt_us), end, t.text);
                }
                Col::Via => {
                    let (word, style) = path_word(s.path_of(&p.fpr), t);
                    put(buf, x, y, word, end, style);
                }
                Col::In => {
                    put(
                        buf,
                        x,
                        y,
                        &fmt_rate(rx),
                        end,
                        if rx > 0.0 { t.text } else { t.faint },
                    );
                }
                Col::Out => {
                    put(
                        buf,
                        x,
                        y,
                        &fmt_rate(tx),
                        end,
                        if tx > 0.0 { t.text } else { t.faint },
                    );
                }
                Col::Traffic => {
                    let cell = Rect::new(x, y, end.saturating_sub(x), 1);
                    match vs.rates.flow(p.id) {
                        Some(fl) => widgets::spark(buf, cell, &fl.sum, fl.sum.max(), t, None),
                        None => widgets::spark(buf, cell, &Hist::default(), 0.0, t, None),
                    }
                }
                Col::Pending => {
                    let n = io.map_or(0, |x| x.pending);
                    let style = if n > 0 { t.warn } else { t.faint };
                    put(buf, x, y, &fmt_count(u64::from(n)), end, style);
                }
            }
            x += w + 1;
        }
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && str_width(&line) + 1 + str_width(word) > width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

// one line of the activity panel, whether it came from the feed or from the snapshot's notices
pub(crate) struct FeedRow {
    pub(crate) id: u64,
    pub(crate) ts: u64,
    pub(crate) rgb: Rgb,
    pub(crate) word: &'static str,
    pub(crate) path: String,
    pub(crate) who: Option<String>,
    // a diff may be offered for this row
    pub(crate) mark: Option<bool>,
}

fn root_or_clean(p: &RelPath) -> String {
    if p.is_root() {
        "/".to_owned()
    } else {
        clean_path(p.as_str())
    }
}

// a git claim notice carries the holder's name where other notices carry a path
fn notice_path(k: NoticeKind, p: &RelPath) -> String {
    match k {
        NoticeKind::GitClaimed if p.is_root() => ".git is held by another session".to_owned(),
        NoticeKind::GitClaimed => format!(".git is held by {}", clean_path(p.as_str())),
        NoticeKind::GitHeld => ".git claim held by this session".to_owned(),
        NoticeKind::GitReleased => ".git claim is free".to_owned(),
        NoticeKind::GitMode => ".git is writable through a claim".to_owned(),
        NoticeKind::GitRelease => ".git claim release requested".to_owned(),
        _ => root_or_clean(p),
    }
}

fn notice_row(ts: u64, n: &Notice) -> FeedRow {
    FeedRow {
        id: 0,
        ts,
        rgb: notice_rgb(n.kind),
        word: notice_word(n.kind),
        path: notice_path(n.kind, &n.path),
        who: None,
        mark: None,
    }
}

pub(crate) fn entry_row(e: &Entry) -> FeedRow {
    let (word, rgb) = match e.what {
        What::Added => ("added", theme::OK),
        What::Modified if e.merged => ("merged", theme::VIOLET),
        What::Modified => ("modified", theme::INFO),
        What::Changed => ("changed", theme::INFO),
        What::Removed => ("removed", theme::ERR),
        What::Renamed => ("renamed", theme::ACCENT),
        What::DirAdded => ("dir added", theme::OK),
        What::DirRemoved => ("dir gone", theme::WARN),
        What::Link => ("link", theme::DIM),
        What::Burst(_) => ("burst", theme::WARN),
        What::Notice(k) => (notice_word(k), notice_rgb(k)),
    };
    let here = match e.what {
        What::Notice(k) => notice_path(k, &e.path),
        _ => root_or_clean(&e.path),
    };
    let path = match (e.what, &e.from) {
        (What::Burst(n), _) => format!("{} changes not listed", fmt_count(u64::from(n))),
        (What::Renamed, Some(from)) => format!("{} → {here}", clean_path(from.as_str())),
        _ => here,
    };
    let who = match &e.by {
        By::Host | By::Remote => "host".to_owned(),
        By::Local => "you".to_owned(),
        By::Guest { name, .. } => clean(name.as_str(), 10),
    };
    FeedRow {
        id: e.id,
        ts: e.ts_ms,
        rgb,
        word,
        path,
        who: Some(who),
        mark: Some(feed::offer(e, true)),
    }
}

fn pad_to(s: &str, width: usize) -> String {
    let mut out = mid_trunc(s, width);
    out.extend(std::iter::repeat_n(
        ' ',
        width.saturating_sub(str_width(&out)),
    ));
    out
}

fn draw_row(buf: &mut Buffer, inner: Rect, y: u16, row: &FeedRow, selected: bool, vs: &ViewState) {
    let t = &vs.theme;
    let r = inner.right();
    if selected {
        buf.set_style(Rect::new(inner.x, y, inner.width, 1), t.sel);
    }
    let age = fresh(row.ts, vs.now_ms)
        .then(|| vs.now_ms.saturating_sub(row.ts) as f32 / NOTICE_FADE_MS as f32);
    let glow = age.map_or(0.0, |p| 1.0 - anim::ease_out(p));
    let base = t.tone_rgb(row.rgb);
    let (white, text) = (t.tone_rgb(theme::WHITE), t.tone_rgb(theme::TEXT));
    let kind_style = t.fg(base.mix(white, glow * 0.6));
    let path_style = match age {
        Some(p) => t.fg(base.mix(white, 0.5).mix(text, anim::ease_out(p))),
        None => t.text,
    };
    let x = put(buf, inner.x, y, &fmt_utc(row.ts), r, t.faint);
    let x = put(buf, x, y, "  ", r, Style::new());
    let x = put(buf, x, y, "▍", r, t.fg(row.rgb));
    let x = put(buf, x, y, &pad_to(row.word, 10), r, kind_style);
    let iw = usize::from(inner.width);
    let who_w: u16 = if row.who.is_some() && iw >= 52 { 11 } else { 0 };
    let mark_w: u16 = if row.mark.is_some() && iw >= 24 { 2 } else { 0 };
    let tail_x = r.saturating_sub(who_w + mark_w);
    let gap = usize::from(who_w + mark_w > 0);
    let room = usize::from(tail_x.saturating_sub(x)).saturating_sub(gap);
    let x2 = put(buf, x, y, &mid_trunc(&row.path, room), tail_x, path_style);
    if glow > 0.05 && !t.mono() {
        for cx in x..x2 {
            buf[(cx, y)].modifier.insert(Modifier::BOLD);
        }
    }
    if let (Some(who), true) = (&row.who, who_w > 0) {
        put(buf, tail_x, y, &format!(" {}", pad_to(who, 10)), r, t.dim);
    }
    if let (Some(offered), true) = (row.mark, mark_w > 0) {
        let mx = tail_x + who_w;
        put(buf, mx, y, " ", r, Style::new());
        let (glyph, style) = if offered {
            ("›", t.accent)
        } else {
            ("·", t.faint)
        };
        put(buf, mx + 1, y, glyph, r, style);
    }
}

struct Split {
    hints: Vec<(bool, String)>,
    hint_rows: usize,
    // rows left for the list once the hints have theirs
    rows: usize,
}

// hints are the only channel for some faults, so they get rows before the list does
fn activity_split(s: &UiSnapshot, inner: Rect) -> Split {
    let rows = usize::from(inner.height);
    let hint_w = usize::from(inner.width.saturating_sub(2));
    let hints: Vec<(bool, String)> = s
        .hints
        .iter()
        .copied()
        .chain(s.alerts.iter().map(String::as_str))
        .flat_map(|h| {
            wrap(h, hint_w)
                .into_iter()
                .enumerate()
                .map(|(i, l)| (i == 0, l))
        })
        .collect();
    let hint_rows = hints.len().min(rows.saturating_sub(1).max(1));
    Split {
        hints,
        hint_rows,
        rows: rows.saturating_sub(hint_rows),
    }
}

fn activity_meta(vs: &ViewState, live: bool) -> String {
    let mut parts = Vec::new();
    if live && !vs.feed.follow {
        parts.push("paused".to_owned());
    }
    if vs.feed.on && vs.feed.len > 0 {
        parts.push(format!("{}/{FEED_MAX}", vs.feed.len));
    }
    parts.push("utc".to_owned());
    parts.join(" · ")
}

fn activity(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState, live: bool) -> Hits {
    let t = &vs.theme;
    let buf = f.buffer_mut();
    let focused = live && feed_focused(s, vs);
    let inner = boxed(
        buf,
        area,
        "Activity",
        None,
        &activity_meta(vs, live),
        focused,
        t,
    );
    let mut hits = Hits::default();
    if inner.height == 0 || inner.width == 0 {
        return hits;
    }
    let r = inner.right();
    let sp = activity_split(s, inner);
    let list: Vec<FeedRow> = if vs.feed.on {
        vs.feed.rows.iter().take(sp.rows).map(entry_row).collect()
    } else {
        s.notices
            .iter()
            .rev()
            .take(sp.rows)
            .map(|(ts, n)| notice_row(*ts, n))
            .collect()
    };
    let mut y = inner.y;
    for row in &list {
        let selected = live && row.id != 0 && vs.feed.anchor == Some(row.id);
        draw_row(buf, inner, y, row, selected, vs);
        y += 1;
    }
    if live && vs.feed.on {
        hits = Hits {
            rows: Rect::new(inner.x, inner.y, inner.width, list.len() as u16),
            ids: list.iter().map(|row| row.id).collect(),
            diff: None,
        };
    }
    if list.is_empty() && sp.rows > 0 {
        put(buf, inner.x, y, "no activity yet", r, t.faint);
        y += 1;
    }
    for (first, l) in sp.hints.iter().take(sp.hint_rows) {
        if y >= inner.bottom() {
            return hits;
        }
        put(
            buf,
            inner.x,
            y,
            if *first { "› " } else { "  " },
            r,
            t.accent,
        );
        put(
            buf,
            inner.x + 2,
            y,
            l,
            r,
            t.dim.add_modifier(Modifier::ITALIC),
        );
        y += 1;
    }
    hits
}

fn stat(buf: &mut Buffer, x: u16, y: u16, right: u16, item: (&str, &str, Style), t: &Theme) -> u16 {
    let (k, v, style) = item;
    let x = put(buf, x, y, k, right, t.dim);
    let x = put(buf, x, y, " ", right, Style::new());
    let x = put(buf, x, y, v, right, style);
    put(buf, x, y, "   ", right, Style::new())
}

fn counters(buf: &mut Buffer, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let y = area.y;
    let r = area.right().saturating_sub(1);
    let (tx, rx) = vs.rates.total();
    let flow = format!("↓ {}  ↑ {}", fmt_rate(rx), fmt_rate(tx));
    let fw = str_width(&flow) as u16;
    let spark_w: u16 = if area.width >= 90 { 16 } else { 0 };
    let flow_x = r.saturating_sub(fw + spark_w + u16::from(spark_w > 0));
    let mut x = area.x + 1;
    let refused = vs.num(N_REFUSED);
    let mut items: Vec<(&str, String, Style)> = vec![
        ("files", fmt_count(vs.num(N_FILES)), t.text),
        ("commits", fmt_count(vs.num(N_COMMITS)), t.text),
        ("merged", fmt_count(vs.num(N_MERGED)), t.text),
        (
            "refused",
            fmt_count(refused),
            if refused > 0 { t.err } else { t.text },
        ),
    ];
    if s.stats.hash_pending > 0 {
        items.push((
            "hashing",
            fmt_count(u64::from(s.stats.hash_pending)),
            t.text,
        ));
    }
    if s.stats.skew_ms.unsigned_abs() >= 1000 {
        items.push(("clock skew", format!("{} ms", s.stats.skew_ms), t.err));
    }
    let need: usize = items
        .iter()
        .map(|(k, v, _)| str_width(k) + 1 + str_width(v) + 3)
        .sum();
    // on a narrow line the clipped end must be the least important counter
    if need.saturating_sub(3) > usize::from(flow_x.saturating_sub(x)) {
        items.sort_by_key(|(k, _, _)| match *k {
            "files" => 0,
            "refused" => 1,
            "clock skew" => 2,
            "hashing" => 3,
            "commits" => 4,
            _ => 5,
        });
    }
    for (k, v, style) in &items {
        x = stat(buf, x, y, flow_x, (*k, v.as_str(), *style), t);
    }
    {
        let fx = put(
            buf,
            flow_x,
            y,
            &flow,
            r,
            if tx + rx > 0.0 { t.text } else { t.faint },
        );
        if spark_w > 0 {
            let h = &vs.rates.total.sum;
            widgets::spark(
                buf,
                Rect::new(fx + 1, y, spark_w.min(r.saturating_sub(fx + 1)), 1),
                h,
                h.max(),
                t,
                None,
            );
        }
    }
}

fn card(f: &mut Frame, area: Rect, w: u16, h: u16, title: &str, vs: &ViewState) -> Rect {
    super::widgets::card(f, area, w, h, title, &vs.theme)
}

fn centre(buf: &mut Buffer, area: Rect, y: u16, s: &str, style: Style) {
    let w = (str_width(s) as u16).min(area.width);
    put(
        buf,
        area.x + (area.width - w) / 2,
        y,
        s,
        area.right(),
        style,
    );
}

fn centre_keys(buf: &mut Buffer, area: Rect, y: u16, items: &[(&str, &str)], t: &Theme) {
    let w: usize = items
        .iter()
        .map(|(k, v)| str_width(k) + 1 + str_width(v))
        .sum::<usize>()
        + 4 * items.len().saturating_sub(1);
    let x0 = area.x + area.width.saturating_sub(w as u16) / 2;
    keys(
        buf,
        Rect::new(
            x0.saturating_sub(1),
            y,
            area.right().saturating_sub(x0.saturating_sub(1)),
            1,
        ),
        items,
        t,
    );
}

// a context line never widens a card past this
const FACT_COLS: usize = 72;

struct Pairing<'a> {
    who: &'a str,
    name: &'a str,
    // None: nothing to compare, the card asks a plain question
    code: Option<String>,
    title: &'a str,
    // a dim line under the name: fingerprint, role and who vouched
    detail: Option<String>,
    // dim context lines under the detail, shown only as far as the card has room beside the code
    facts: Vec<String>,
    expires_ms: Option<u64>,
    keys: &'a [(&'a str, &'a str)],
    hint: &'a str,
}

fn pairing_card(f: &mut Frame, area: Rect, p: &Pairing<'_>, vs: &ViewState) {
    let t = &vs.theme;
    let code = p.code.clone();
    let big = code
        .as_deref()
        .and_then(big_width)
        .filter(|w| w + 6 <= area.width && area.height >= 14);
    let detail_w = p.detail.as_deref().map_or(0, str_width) as u16;
    let facts_w = p
        .facts
        .iter()
        .map(String::as_str)
        .map(str_width)
        .max()
        .unwrap_or(0)
        .min(FACT_COLS) as u16;
    let inner_w = big
        .map_or(34, |w| w.max(44))
        .max(str_width(p.hint) as u16)
        .max(detail_w)
        .max(facts_w);
    let hint_lines = wrap(
        p.hint,
        usize::from((inner_w + 6).min(area.width).saturating_sub(6)),
    );
    let hint_rows = hint_lines.len() as u16;
    let detail_rows = u16::from(p.detail.is_some());
    let h = if big.is_some() { 12 } else { 10 }
        - u16::from(p.expires_ms.is_none())
        - 2 * u16::from(code.is_none())
        + detail_rows
        + p.facts.len() as u16
        + hint_rows.saturating_sub(1);
    let inner = card(f, area, inner_w + 6, h, p.title, vs);
    // on a short card the blank rows go first, then the countdown, then the hint; the key row always stays
    let code_rows = match (&code, big) {
        (None, _) => 0,
        (Some(_), Some(_)) => BIG_ROWS,
        (Some(_), None) => 1,
    };
    let mut l = [
        1,
        u16::from(code.is_some()),
        1,
        u16::from(p.expires_ms.is_some()),
        hint_rows,
    ];
    for i in [2, 0, 1, 3, 4] {
        if 2 + detail_rows + code_rows + l.iter().sum::<u16>() <= inner.height {
            break;
        }
        l[i] = 0;
    }
    let kept = 2 + detail_rows + code_rows + l.iter().sum::<u16>();
    let fact_rows = (p.facts.len() as u16).min(inner.height.saturating_sub(kept));
    let [gap_name, gap_code, gap_keys, exp_rows, hint_rows] = l;
    let buf = f.buffer_mut();
    let r = inner.right();
    let mut y = inner.y;
    let x = put(buf, inner.x, y, p.who, r, t.dim);
    let x = put(buf, x, y, "  ", r, Style::new());
    put(
        buf,
        x,
        y,
        &mid_trunc(&clean(p.name, NAME_COLS), usize::from(r.saturating_sub(x))),
        r,
        t.bold,
    );
    y += 1;
    let bottom = inner.bottom();
    if let Some(d) = p.detail.as_deref()
        && y < bottom
    {
        put(
            buf,
            inner.x,
            y,
            &mid_trunc(d, usize::from(inner.width)),
            r,
            t.dim,
        );
        y += 1;
    }
    for fact in p.facts.iter().take(usize::from(fact_rows)) {
        if y >= bottom {
            break;
        }
        put(
            buf,
            inner.x,
            y,
            &mid_trunc(fact, usize::from(inner.width)),
            r,
            t.dim,
        );
        y += 1;
    }
    y += gap_name;
    let shine = (vs.t.saturating_duration_since(vs.epoch).as_secs_f32() / 2.4).fract() * 1.6 - 0.3;
    match (code.as_deref(), big) {
        _ if y >= bottom => return,
        (None, _) => {}
        (Some(code), Some(w)) => {
            let x = inner.x + inner.width.saturating_sub(w) / 2;
            big_text(buf, x, y, code, t, shine);
            y += BIG_ROWS + gap_code;
        }
        (Some(code), None) => {
            let spaced: String = code.chars().flat_map(|c| [c, ' ']).collect();
            let w = (str_width(spaced.trim_end()) as u16).min(inner.width);
            gradient(
                buf,
                inner.x + (inner.width - w) / 2,
                y,
                spaced.trim_end(),
                r,
                t,
                t.bold,
            );
            y += 1 + gap_code;
        }
    }
    for line in hint_lines.iter().take(usize::from(hint_rows)) {
        if y >= bottom {
            break;
        }
        centre(buf, inner, y, line, t.dim);
        y += 1;
    }
    if let Some(exp) = p.expires_ms.filter(|_| exp_rows > 0 && y < bottom) {
        let left = exp.saturating_sub(vs.now_ms);
        let label = format!(" {}", fmt_secs(left.div_ceil(1000)));
        let lw = str_width(&label) as u16;
        let bw = inner.width.saturating_sub(lw);
        let fill = if left < 20_000 {
            Fill::Solid(theme::WARN)
        } else {
            Fill::Gradient
        };
        widgets::bar(
            buf,
            Rect::new(inner.x, y, bw, 1),
            left as f64 / PAIR_WINDOW_MS as f64,
            t,
            &fill,
        );
        put(
            buf,
            inner.x + bw,
            y,
            &label,
            r,
            if left < 20_000 { t.warn } else { t.dim },
        );
        y += 1;
    }
    y += gap_keys;
    if y < bottom {
        centre_keys(buf, inner, y, p.keys, t);
    }
}

fn revoke_card(f: &mut Frame, area: Rect, s: &UiSnapshot, id: u64, vs: &ViewState) {
    let t = &vs.theme;
    let name = s
        .peers
        .iter()
        .find(|p| p.id == id)
        .map(|p| clean(p.name.as_str(), NAME_COLS))
        .unwrap_or_default();
    let inner = card(f, area, 50, 7, "Revoke guest", vs);
    let buf = f.buffer_mut();
    let r = inner.right();
    let x = put(buf, inner.x, inner.y, "forget ", r, t.text);
    let x = put(
        buf,
        x,
        inner.y,
        &mid_trunc(&name, usize::from(r.saturating_sub(x + 1))),
        r,
        t.bold,
    );
    put(buf, x, inner.y, "?", r, t.text);
    put(
        buf,
        inner.x,
        inner.y + 1,
        "it will have to pair again to connect",
        r,
        t.dim,
    );
    centre_keys(
        buf,
        inner,
        inner.y + 3,
        &[("y", "revoke"), ("any key", "cancel")],
        t,
    );
}

fn draw_host(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) -> Hits {
    let [head, gs, act, count, key] = host_areas(area, s);
    if area.height < COMPACT_H {
        header_compact(f.buffer_mut(), head, s, vs);
    } else {
        header(f, head, s, vs);
    }
    let hits = host_body(f, [gs, act, count], s, vs);
    keys(f.buffer_mut(), key, &host_keys(s, vs), &vs.theme);
    host_modal(f, area, s, vs);
    node_modal(f, area, s, vs);
    hits
}

fn host_body(f: &mut Frame, [gs, act, count]: [Rect; 3], s: &UiSnapshot, vs: &ViewState) -> Hits {
    guests(f, gs, s, vs);
    let hits = activity(f, act, s, vs, feed_live(s, vs));
    counters(f.buffer_mut(), count, s, vs);
    hits
}

fn host_keys(s: &UiSnapshot, vs: &ViewState) -> Vec<(&'static str, &'static str)> {
    let live = feed_live(s, vs);
    if vs.quitting {
        QUIT_AGAIN.to_vec()
    } else if vs.confirm_revoke.is_some() {
        vec![("y", "revoke"), ("any key", "cancel")]
    } else if let Some(p) = &s.pairing {
        match &p.relay {
            Some(_) => vec![
                ("a", "approve"),
                ("v", "as viewer"),
                ("r", "reject"),
                ("d", "deny"),
                ("q", "quit"),
            ],
            None => vec![("a", "accept"), ("r", "reject"), ("q", "quit")],
        }
    } else if live && vs.feed.focus == Focus::Activity {
        vec![
            ("q", "quit"),
            ("↑↓", "select"),
            ("enter", "diff"),
            ("end", "follow"),
            ("esc", "back"),
            ("shift-drag", "to select text"),
        ]
    } else {
        let mut keys = vec![("q", "quit"), ("↑↓", "select"), ("x", "revoke guest")];
        if s.listen.is_some() {
            keys.push((
                "o",
                if s.online() {
                    "go offline"
                } else {
                    "go online"
                },
            ));
        }
        if live {
            keys.push(("tab", "activity"));
            keys.push(("shift-drag", "to select text"));
        }
        keys
    }
}

fn host_modal(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    if let Some(id) = vs.confirm_revoke {
        revoke_card(f, area, s, id, vs);
    } else if let Some(p) = &s.pairing {
        pairing_card(f, area, &host_pairing(p), vs);
    }
}

const RELAY_KEYS: &[(&str, &str)] = &[
    ("a", "approve"),
    ("v", "as viewer"),
    ("r", "reject"),
    ("d", "deny"),
];

fn host_pairing(p: &PairPrompt) -> Pairing<'_> {
    let expires_ms = (p.expires_ms > 0).then_some(p.expires_ms);
    let Some(r) = &p.relay else {
        return Pairing {
            who: "guest",
            name: p.name.as_str(),
            code: p.sas.as_ref().map(sas_text),
            title: "Pairing request",
            detail: None,
            facts: Vec::new(),
            expires_ms,
            keys: &[("a", "accept"), ("r", "reject")],
            hint: "accept only if the guest shows the same code",
        };
    };
    let role = crate::tui::ceiling_word(r.role);
    let fpr = fpr_text(&r.fpr);
    let (title, detail, hint) = match &r.kind {
        AskKind::Approve => (
            "Approve machine",
            format!("{fpr}  roster role {role}"),
            "approve only if the machine shows the same code",
        ),
        AskKind::Raise { from } => (
            "Raise access",
            format!(
                "{fpr}  approved as {}, the roster now grants {role}",
                crate::tui::ceiling_word(*from)
            ),
            "a raises this machine to the roster role; r keeps it as it is",
        ),
        AskKind::Vouch { by } => (
            "Sandbox for a guest",
            format!(
                "{fpr}  a sandbox {} is creating, as {role}",
                clean(by.as_str(), NAME_COLS)
            ),
            "approve only if that guest is creating a sandbox now; a guest may vouch only for its own sandboxes",
        ),
    };
    Pairing {
        who: "machine",
        name: p.name.as_str(),
        code: p.sas.as_ref().map(sas_text),
        title,
        detail: Some(detail),
        facts: Vec::new(),
        expires_ms,
        keys: RELAY_KEYS,
        hint,
    }
}

fn hosts(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let buf = f.buffer_mut();
    let inner = boxed(buf, area, "Hosts on this network", None, "", false, t);
    if s.discovering {
        let right = area.right().saturating_sub(2);
        let b = Badge {
            glyph: vs.spin(),
            text: "scanning".into(),
            rgb: theme::ACCENT,
        };
        let bx = right.saturating_sub(badge_width(&b) + 2);
        put(buf, bx, area.y, " ", right, Style::new());
        let x = draw_badge(buf, bx + 1, area.y, right, &b, t);
        put(buf, x, area.y, " ", right, Style::new());
    }
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let r = inner.right();
    if s.hosts.is_empty() {
        let mid = inner.y + inner.height.saturating_sub(2) / 2;
        let msg = if s.discovering {
            "looking for proj hosts"
        } else {
            "starting"
        };
        let w = str_width(msg) as u16;
        let x0 = inner.x + inner.width.saturating_sub(w) / 2;
        let sweep_at = vs.t.saturating_duration_since(vs.epoch).as_secs_f32() / 1.8;
        let n = msg.chars().count().max(2) as f32;
        let mut x = x0;
        let mut b = [0u8; 4];
        for (i, c) in msg.chars().enumerate() {
            let d = ((i as f32 / n) - (sweep_at.fract() * 1.4 - 0.2)).abs();
            let rgb = t
                .tone_rgb(theme::DIM)
                .mix(t.grad_at(i as f32 / n), 1.0 - (d * 4.0).min(1.0));
            x = put(buf, x, mid, c.encode_utf8(&mut b), r, t.fg(rgb));
        }
        if inner.height > 2 {
            centre(
                buf,
                inner,
                mid + 1,
                "start one on the Mac with  proj host",
                t.faint,
            );
        }
        return;
    }
    let wide = inner.width >= 70;
    let fpr_w = if wide { 18 } else { 0 };
    let tag_w = 8u16;
    let longest = s
        .hosts
        .iter()
        .map(|h| str_width(&h.addr.to_string()))
        .max()
        .unwrap_or(0) as u16;
    // an ipv6 address with scope and port is wider than the usual column, so it may take room from the name
    let addr_w = longest
        .max(22)
        .min(inner.width.saturating_sub(fpr_w + tag_w + 3 + 16).max(22));
    let name_w = inner
        .width
        .saturating_sub(addr_w + fpr_w + tag_w + 3)
        .max(4);
    let head_y = inner.y;
    put(buf, inner.x + 2, head_y, "host", r, t.faint);
    let ax = inner.x + name_w + 1;
    put(buf, ax, head_y, "address", r, t.faint);
    if wide {
        put(buf, ax + addr_w + 1, head_y, "fingerprint", r, t.faint);
    }
    let rows = usize::from(inner.height.saturating_sub(1));
    let sel = vs.sel.min(s.hosts.len() - 1);
    let skip = (sel + 1).saturating_sub(rows);
    for (i, h) in s.hosts.iter().enumerate().skip(skip).take(rows) {
        let y = inner.y + 1 + (i - skip) as u16;
        let on = i == sel;
        if on {
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), t.sel);
        }
        let x = put(buf, inner.x, y, if on { "› " } else { "  " }, r, t.accent);
        let label = mid_trunc(
            &clean(h.label.as_str(), NAME_COLS),
            usize::from(name_w.saturating_sub(2)),
        );
        put(buf, x, y, &label, ax, if on { t.bold } else { t.text });
        put(
            buf,
            ax,
            y,
            &mid_trunc(&h.addr.to_string(), usize::from(addr_w)),
            (ax + addr_w).min(r),
            t.text,
        );
        let mut tx = ax + addr_w + 1;
        if wide {
            put(buf, tx, y, &fpr_text(&h.fpr), (tx + fpr_w).min(r), t.dim);
            tx += fpr_w + 1;
        }
        let (g, word, style) = if h.paired {
            ("●", " paired", t.ok)
        } else {
            ("○", " new", t.dim)
        };
        let x = put(buf, tx, y, g, r, style);
        put(buf, x, y, word, r, style);
    }
}

const STEPS: [&str; 5] = ["connect", "pair", "snapshot", "mount", "warm"];

fn step_index(p: Phase) -> usize {
    match p {
        Phase::Pick | Phase::Connect => 0,
        Phase::Pair => 1,
        Phase::Snapshot => 2,
        Phase::Mount => 3,
        Phase::Warm => 4,
        Phase::Live | Phase::Offline => 5,
    }
}

fn stepper(buf: &mut Buffer, area: Rect, cur: usize, vs: &ViewState) {
    let t = &vs.theme;
    let full: usize = STEPS.iter().map(|s| 2 + s.len()).sum::<usize>() + 4 * 4;
    let labels_all = full <= usize::from(area.width);
    let link = if labels_all { " ── " } else { " " };
    let r = area.right();
    let mut x = area.x;
    for (i, name) in STEPS.iter().enumerate() {
        if i > 0 {
            let style = if i <= cur { t.ok } else { t.faint };
            x = put(buf, x, area.y, link, r, style);
        }
        let (g, style) = match i.cmp(&cur) {
            std::cmp::Ordering::Less => ("●", t.ok),
            std::cmp::Ordering::Equal => (vs.spin(), t.accent),
            std::cmp::Ordering::Greater => ("○", t.faint),
        };
        x = put(buf, x, area.y, g, r, style);
        if labels_all || i == cur {
            let ls = match i.cmp(&cur) {
                std::cmp::Ordering::Equal => t.bold,
                std::cmp::Ordering::Less => t.text,
                std::cmp::Ordering::Greater => t.faint,
            };
            x = put(buf, x, area.y, " ", r, Style::new());
            x = put(buf, x, area.y, name, r, ls);
        }
    }
}

fn setup(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let ph = phase(s);
    let buf = f.buffer_mut();
    let inner = boxed(buf, area, "Joining", None, "", false, t);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let r = inner.right();
    stepper(
        buf,
        Rect::new(inner.x, inner.y, inner.width, 1),
        step_index(ph),
        vs,
    );
    if inner.height < 3 {
        return;
    }
    let y = inner.y + 2;
    let (done, total) = match s.peers.first().map(|p| &p.state) {
        Some(ConnState::Syncing { done, total }) => (*done, *total),
        _ => (0, 0),
    };
    if ph == Phase::Snapshot && total > 0 {
        let pct = format!(" {:>3.0}%", vs.bar(BAR_SNAPSHOT) * 100.0);
        let bw = inner.width.saturating_sub(str_width(&pct) as u16);
        widgets::bar(
            buf,
            Rect::new(inner.x, y, bw, 1),
            vs.bar(BAR_SNAPSHOT),
            t,
            &Fill::Gradient,
        );
        put(buf, inner.x + bw, y, &pct, r, t.text);
    } else {
        let sweep_at = vs.t.saturating_duration_since(vs.epoch).as_secs_f32() / 1.6;
        widgets::sweep(buf, Rect::new(inner.x, y, inner.width, 1), sweep_at, t);
    }
    if inner.height < 4 {
        return;
    }
    let addr = s.host_addr.clone().unwrap_or_else(|| "the host".to_owned());
    let detail = match ph {
        Phase::Pick | Phase::Connect => format!("connecting to {addr}"),
        Phase::Pair => "confirm the pairing code".into(),
        Phase::Snapshot if total > 0 => format!(
            "receiving the file tree  {} / {}",
            fmt_count(done),
            fmt_count(total)
        ),
        Phase::Snapshot => "receiving the file tree".into(),
        Phase::Mount => {
            let m = s
                .mount
                .as_ref()
                .map_or_else(String::new, |m| clean_path(&m.to_string_lossy()));
            format!("mounting at {m}")
        }
        Phase::Warm | Phase::Live | Phase::Offline => "warming the cache".into(),
    };
    put(
        buf,
        inner.x,
        y + 1,
        &mid_trunc(&detail, usize::from(inner.width)),
        r,
        t.dim,
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Row {
    Banner,
    Link,
    Cache,
    Ram,
    Store,
    Fetch,
    Edits,
    Git,
    Files,
    Data,
    Warm,
    Skew,
}

// the macos injector reports its faults only as hints, so the hint text is the signal
fn inject_fault(s: &UiSnapshot) -> bool {
    #[cfg(target_os = "macos")]
    {
        use crate::guest::inject::{ROOT_HINT, UNSEEN_HINT};
        s.hints.iter().any(|h| *h == UNSEEN_HINT || *h == ROOT_HINT)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = s;
        false
    }
}

fn row_rank(r: Row) -> u8 {
    match r {
        Row::Banner => 0,
        Row::Skew => 1,
        Row::Link => 2,
        Row::Git => 3,
        Row::Files => 4,
        Row::Data => 5,
        Row::Edits => 6,
        Row::Warm => 7,
        Row::Cache => 8,
        Row::Fetch => 9,
        Row::Store => 10,
        Row::Ram => 11,
    }
}

// keeps the most important rows when they do not all fit, one slot short so a marker can say how many went
fn fit_rows(rows: Vec<Row>, cap: usize) -> (Vec<Row>, usize) {
    if rows.len() <= cap {
        return (rows, 0);
    }
    let keep = if cap <= 1 { cap } else { cap - 1 };
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|&i| row_rank(rows[i]));
    let mut kept = vec![false; rows.len()];
    for &i in order.iter().take(keep) {
        kept[i] = true;
    }
    let shown = rows
        .iter()
        .zip(&kept)
        .filter(|(_, k)| **k)
        .map(|(r, _)| *r)
        .collect();
    (shown, rows.len() - keep)
}

fn offline_reason(s: &UiSnapshot) -> Option<&str> {
    match s.peers.first().map(|p| &p.state) {
        Some(ConnState::Disconnected {
            reason: Some(r), ..
        }) => Some(r.as_str()),
        _ => None,
    }
}

fn live_rows(s: &UiSnapshot) -> Vec<Row> {
    let mut rows = Vec::with_capacity(10);
    if phase(s) == Phase::Offline {
        rows.push(Row::Banner);
    }
    rows.extend([
        Row::Link,
        Row::Cache,
        Row::Store,
        Row::Fetch,
        Row::Edits,
        Row::Files,
        Row::Data,
    ]);
    if phase(s) == Phase::Warm {
        rows.insert(rows.len() - 3, Row::Warm);
    }
    if s.guest.ram_cap > 0
        && let Some(at) = rows.iter().position(|r| *r == Row::Store)
    {
        rows.insert(at, Row::Ram);
    }
    if s.git != GitUi::Off
        && let Some(at) = rows.iter().position(|r| *r == Row::Files)
    {
        rows.insert(at, Row::Git);
    }
    if s.stats.skew_ms.unsigned_abs() >= 1000 {
        rows.push(Row::Skew);
    }
    rows
}

fn live_row(buf: &mut Buffer, area: Rect, row: Row, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let (x0, y, r) = (area.x, area.y, area.right());
    let label = |buf: &mut Buffer, k: &str| put(buf, x0, y, &format!("{k:<8}"), r, t.dim);
    let st = &s.stats;
    let g = &s.guest;
    match row {
        Row::Banner => {
            let rgb = breathing(theme::ERR, vs);
            let x = put(buf, x0, y, "●", r, t.fg(rgb));
            let x = put(buf, x, y, " host unreachable, reconnecting ", r, t.fg(rgb));
            let x = put(buf, x, y, vs.spin(), r, t.err);
            let x = match offline_reason(s) {
                Some(why) if r.saturating_sub(x) > 6 => {
                    let room = usize::from(r.saturating_sub(x));
                    let why = mid_trunc(&clean(why, NAME_COLS), room - 4);
                    put(buf, x, y, &format!("  ({why})"), r, t.err)
                }
                _ => x,
            };
            put(buf, x, y, "  cached files stay readable", r, t.dim);
        }
        Row::Link => {
            let x = label(buf, "link");
            let x = match s.peers.first() {
                Some(p) => {
                    draw_chip(buf, x, y, r, p, vs);
                    let x = x + badge_width(&chip(&p.state, vs)).max(10) + 2;
                    let x = put(buf, x, y, &fmt_rtt(p.rtt_us), r, t.text);
                    x + 2
                }
                None => put(buf, x, y, "-", r, t.faint),
            };
            let w = r.saturating_sub(x).min(30);
            if w >= 6 {
                widgets::spark(
                    buf,
                    Rect::new(x, y, w, 1),
                    &vs.rtt,
                    vs.rtt.max(),
                    t,
                    Some(theme::INFO),
                );
            }
        }
        Row::Cache => {
            let x = label(buf, "cache");
            let hits = vs.num(N_HITS);
            let misses = vs.num(N_MISSES);
            let bw = r.saturating_sub(x).saturating_sub(30).clamp(6, 24);
            widgets::bar(
                buf,
                Rect::new(x, y, bw, 1),
                vs.bar(BAR_HITS),
                t,
                &Fill::Gradient,
            );
            let x = x + bw + 1;
            let pct = if hits + misses == 0 {
                "no reads yet".to_owned()
            } else {
                format!("{:.0}% hits", vs.bar(BAR_HITS) * 100.0)
            };
            let x = put(buf, x, y, &pct, r, t.text);
            put(
                buf,
                x,
                y,
                &format!("  {} / {}", fmt_count(hits), fmt_count(misses)),
                r,
                t.dim,
            );
        }
        Row::Ram => {
            let x = label(buf, "ram");
            let total = g.ram_hits + g.ram_misses;
            let rate = if total == 0 {
                "no reads yet".to_owned()
            } else {
                format!("{:.0}% hits", g.ram_hits as f64 * 100.0 / total as f64)
            };
            let x = put(buf, x, y, &rate, r, t.text);
            let held = format!("   {} of {}", fmt_bytes(g.ram_bytes), fmt_bytes(g.ram_cap));
            put(buf, x, y, &held, r, t.dim);
        }
        Row::Store => {
            let x = label(buf, "store");
            let used = ratio(st.cached_bytes, st.cache_cap);
            let bw = r.saturating_sub(x).saturating_sub(30).clamp(6, 24);
            widgets::bar(
                buf,
                Rect::new(x, y, bw, 1),
                used,
                t,
                &Fill::Solid(theme::INFO),
            );
            let v = format!(
                "{} of {}",
                fmt_bytes(st.cached_bytes),
                fmt_bytes(st.cache_cap)
            );
            put(buf, x + bw + 1, y, &v, r, t.text);
        }
        Row::Fetch => {
            let x = label(buf, "fetch");
            if g.inflight > 0 {
                let x = put(buf, x, y, vs.spin(), r, t.accent);
                put(
                    buf,
                    x + 1,
                    y,
                    &format!("{} in flight", g.inflight),
                    r,
                    t.text,
                );
            } else {
                put(buf, x, y, "idle", r, t.faint);
            }
        }
        Row::Edits => {
            let mut x = label(buf, "edits");
            let refused = vs.num(N_REFUSED);
            for (k, v, style) in [
                ("commits", vs.num(N_COMMITS), t.text),
                ("merged", vs.num(N_MERGED), t.text),
                ("refused", refused, if refused > 0 { t.err } else { t.text }),
            ] {
                x = stat(buf, x, y, r, (k, &fmt_count(v), style), t);
            }
        }
        Row::Git => {
            let x = label(buf, "git");
            match &s.git {
                GitUi::Held => {
                    let x = put(buf, x, y, "claim held by this session", r, t.accent);
                    put(buf, x, y, "   g releases it", r, t.dim);
                }
                GitUi::Busy(who) => {
                    let who = clean(who, NAME_COLS);
                    put(buf, x, y, &format!("claim held by {who}"), r, t.warn);
                }
                GitUi::Free | GitUi::Off => {
                    put(buf, x, y, "claim free", r, t.dim);
                }
            }
        }
        Row::Files => {
            let x = label(buf, "files");
            let x = put(buf, x, y, &fmt_count(vs.num(N_FILES)), r, t.text);
            let (txt, style) = if inject_fault(s) {
                ("   host changes are not replayed".to_owned(), t.warn)
            } else if st.inject_backlog > 0 {
                (format!("   {} events queued", st.inject_backlog), t.warn)
            } else {
                match g.inval {
                    "injected" => ("   events in sync".to_owned(), t.dim),
                    "native" => ("   changes reach the kernel natively".to_owned(), t.dim),
                    "off" => ("   kernel is not told of host changes".to_owned(), t.dim),
                    "probing" => ("   checking how changes reach the kernel".to_owned(), t.dim),
                    _ => (String::new(), t.dim),
                }
            };
            put(buf, x, y, &txt, r, style);
        }
        Row::Data => {
            let x = label(buf, "data");
            let v = if g.passthrough {
                "kernel passthrough"
            } else {
                "served by proj"
            };
            let x = put(buf, x, y, v, r, t.dim);
            if !g.backend.is_empty() {
                let how = format!("   {} backend, inval {}", g.backend, g.inval);
                put(buf, x, y, &how, r, t.dim);
            }
        }
        Row::Warm => {
            let x = label(buf, "warm");
            let pct = format!(" {:>3.0}%", vs.bar(BAR_WARM) * 100.0);
            let bw = r
                .saturating_sub(x)
                .saturating_sub(str_width(&pct) as u16 + 18)
                .max(6);
            widgets::bar(
                buf,
                Rect::new(x, y, bw, 1),
                vs.bar(BAR_WARM),
                t,
                &Fill::Gradient,
            );
            let x = put(buf, x + bw, y, &pct, r, t.text);
            put(
                buf,
                x,
                y,
                &format!(
                    "  {} / {}",
                    fmt_count(g.prefetch_done),
                    fmt_count(g.prefetch_total)
                ),
                r,
                t.dim,
            );
        }
        Row::Skew => {
            let msg = format!(
                "clock skew {} ms: build tools comparing mtimes may misbehave",
                st.skew_ms
            );
            put(buf, x0, y, &msg, r, t.err);
        }
    }
}

fn live(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let buf = f.buffer_mut();
    let inner = boxed(buf, area, "Session", None, "", false, t);
    let two = inner.width >= 100;
    let lines = usize::from(inner.height);
    let (rows, more) = fit_rows(live_rows(s), if two { lines * 2 } else { lines });
    let slots = rows.len() + usize::from(more > 0);
    let per = if two { slots.div_ceil(2) } else { slots };
    let half = inner.width / 2;
    for i in 0..slots {
        let (col, line) = (i / per.max(1), i % per.max(1));
        let y = inner.y + line as u16;
        if y >= inner.bottom() {
            continue;
        }
        let rect = if two {
            Rect::new(inner.x + col as u16 * half, y, half.saturating_sub(2), 1)
        } else {
            Rect::new(inner.x, y, inner.width, 1)
        };
        match rows.get(i) {
            Some(row) => live_row(buf, rect, *row, s, vs),
            None => {
                put(
                    buf,
                    rect.x,
                    rect.y,
                    &format!("+{more} more"),
                    rect.right(),
                    t.faint,
                );
            }
        }
    }
}

pub fn live_height(s: &UiSnapshot, width: u16) -> u16 {
    let n = live_rows(s).len();
    let n = if width.saturating_sub(4) >= 100 {
        n.div_ceil(2)
    } else {
        n
    };
    n as u16 + 2
}

fn draw_guest(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) -> Hits {
    let [head, main, act, key] = guest_areas(area, s);
    if area.height < COMPACT_H {
        header_compact(f.buffer_mut(), head, s, vs);
    } else {
        header(f, head, s, vs);
    }
    let hits = guest_body(f, [main, act], s, vs);
    keys(f.buffer_mut(), key, &guest_keys(s, vs), &vs.theme);
    guest_modal(f, area, s, vs);
    node_modal(f, area, s, vs);
    hits
}

fn guest_body(f: &mut Frame, [main, act]: [Rect; 2], s: &UiSnapshot, vs: &ViewState) -> Hits {
    match phase(s) {
        Phase::Pick => hosts(f, main, s, vs),
        Phase::Connect | Phase::Pair | Phase::Snapshot | Phase::Mount => setup(f, main, s, vs),
        _ => live(f, main, s, vs),
    }
    if act.height > 0 {
        return activity(f, act, s, vs, feed_live(s, vs));
    }
    Hits::default()
}

fn guest_keys(s: &UiSnapshot, vs: &ViewState) -> Vec<(&'static str, &'static str)> {
    let interactive = feed_live(s, vs);
    let prompt = guest_prompt(s);
    let mut items: Vec<(&'static str, &'static str)> = if vs.quitting {
        QUIT_AGAIN.to_vec()
    } else if prompt.is_some() {
        vec![("y", "codes match"), ("n", "they differ"), ("q", "quit")]
    } else if phase(s) == Phase::Pick {
        vec![("↑↓", "select"), ("enter", "join"), ("q", "quit")]
    } else if interactive {
        vec![
            ("q", "unmount, wipe and quit"),
            ("↑↓", "select"),
            ("enter", "diff"),
            ("esc", "back"),
            ("shift-drag", "to select text"),
        ]
    } else {
        vec![("q", "unmount, wipe and quit")]
    };
    if s.git == GitUi::Held && !vs.quitting && prompt.is_none() {
        items.insert(0, ("g", "release git claim"));
    }
    items
}

fn guest_modal(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    if let Some((name, sas)) = &guest_prompt(s) {
        let pr = Pairing {
            who: "host",
            name,
            code: Some(sas_text(sas)),
            title: "Pairing request",
            detail: None,
            facts: Vec::new(),
            expires_ms: s
                .pairing
                .as_ref()
                .filter(|p| p.expires_ms > 0)
                .map(|p| p.expires_ms),
            keys: &[("y", "codes match"), ("n", "they differ")],
            hint: "compare with the code shown on the host",
        };
        pairing_card(f, area, &pr, vs);
    }
}

fn short_hash(h: Option<&[u8; 32]>) -> String {
    h.map_or_else(
        || "none".to_owned(),
        |h| format!("{:02x}{:02x}..{:02x}", h[0], h[1], h[31]),
    )
}

fn diff_unavailable(buf: &mut Buffer, inner: Rect, d: &OpenDiff, v: &DiffView, t: &Theme) {
    let iw = usize::from(inner.width);
    let why = v.unavailable.as_deref().unwrap_or_default();
    let mut lines: Vec<(String, Style)> = wrap(&format!("no diff: {why}"), iw)
        .into_iter()
        .map(|l| (l, t.text))
        .collect();
    if let Some(detail) = &v.detail {
        lines.extend(wrap(detail, iw).into_iter().map(|l| (l, t.dim)));
    }
    if d.entry.old.is_some() || d.entry.new.is_some() {
        let hashes = format!(
            "{} -> {}",
            short_hash(d.entry.old.as_ref()),
            short_hash(d.entry.new.as_ref())
        );
        lines.push((hashes, t.dim));
    }
    for (y, (l, style)) in (inner.y..inner.bottom()).zip(&lines) {
        put(buf, inner.x, y, l, inner.right(), *style);
    }
}

fn diff_lines(buf: &mut Buffer, inner: Rect, d: &OpenDiff, v: &DiffView, t: &Theme) {
    let h = usize::from(inner.height);
    let r = inner.right();
    let top = d.scroll.min(diff_total(v).saturating_sub(h));
    for (y, line) in (inner.y..inner.bottom()).zip(v.lines.iter().skip(top)) {
        let (prefix, style) = match line.kind {
            Kind::Add => ("+", t.ok),
            Kind::Del => ("-", t.err),
            Kind::Context => (" ", t.text),
            Kind::Hunk => ("", t.accent),
        };
        let x = put(buf, inner.x, y, prefix, r, style);
        put(buf, x, y, &line.text, r, style);
    }
    if let Some(cut) = &v.cut
        && v.lines.len() >= top
        && v.lines.len() - top < h
    {
        let y = inner.y + (v.lines.len() - top) as u16;
        put(buf, inner.x, y, cut, r, t.faint);
    }
}

fn draw_diff(f: &mut Frame, area: Rect, s: &UiSnapshot, vs: &ViewState) -> Hits {
    let head_h = if area.height < COMPACT_H { 1 } else { 4 };
    let [head, body, key] = Layout::vertical([
        Constraint::Length(head_h),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    if area.height < COMPACT_H {
        header_compact(f.buffer_mut(), head, s, vs);
    } else {
        header(f, head, s, vs);
    }
    let hits = diff_body(f, body, vs);
    keys(f.buffer_mut(), key, &diff_keys(vs), &vs.theme);
    hits
}

fn diff_keys(vs: &ViewState) -> Vec<(&'static str, &'static str)> {
    if vs.quitting {
        QUIT_AGAIN.to_vec()
    } else {
        vec![
            ("esc", "close"),
            ("↑↓ pgup pgdn", "scroll"),
            ("q", "quit"),
            ("shift-drag", "to select text"),
        ]
    }
}

fn diff_body(f: &mut Frame, body: Rect, vs: &ViewState) -> Hits {
    let t = &vs.theme;
    let mut hits = Hits::default();
    let Some(d) = &vs.feed.diff else {
        return hits;
    };
    let ready = match &d.body {
        DiffBody::Ready(v) => Some(v),
        DiffBody::Loading => None,
    };
    let path = if d.entry.path.is_root() {
        "/".to_owned()
    } else {
        clean_path(d.entry.path.as_str())
    };
    let inner = Panel::inner(body);
    let mut meta = ready.map_or("", |v| v.label).to_owned();
    if let Some(v) = ready.filter(|v| v.unavailable.is_none() && diff_total(v) > 0) {
        let total = diff_total(v);
        let top = d
            .scroll
            .min(total.saturating_sub(usize::from(inner.height)));
        let last = (top + usize::from(inner.height)).min(total);
        let range = format!("{}-{last}/{total}", top + 1);
        meta = if meta.is_empty() {
            range
        } else {
            format!("{meta} · {range}")
        };
    }
    let title = mid_trunc(&path, usize::from(body.width).saturating_sub(28).max(8));
    let mut panel = Panel::new(&title).meta(&meta);
    if let Some(v) = ready.filter(|v| v.unavailable.is_none()) {
        panel = panel.count(format!("+{} -{}", v.added, v.removed));
    }
    let buf = f.buffer_mut();
    panel.draw(buf, body, t);
    if inner.width > 0 && inner.height > 0 {
        hits.diff = Some(inner);
        match ready {
            None => {
                put(
                    buf,
                    inner.x,
                    inner.y,
                    "fetching... (esc to cancel)",
                    inner.right(),
                    t.dim,
                );
            }
            Some(v) if v.unavailable.is_some() => diff_unavailable(buf, inner, d, v, t),
            Some(v) => diff_lines(buf, inner, d, v, t),
        }
    }
    hits
}

pub(crate) fn draw_tiny(buf: &mut Buffer, area: Rect, s: &UiSnapshot, vs: &ViewState) {
    let t = &vs.theme;
    let r = area.right();
    let mut y = area.y;
    let mut line = |buf: &mut Buffer, f: &dyn Fn(&mut Buffer, u16)| {
        if y < area.bottom() {
            f(buf, y);
            y += 1;
        }
    };
    line(buf, &|buf, y| {
        let x = wordmark(buf, area.x, y, r, s, t);
        put(buf, x + 1, y, &project(s), r, t.bold);
    });
    line(buf, &|buf, y| {
        draw_badge(buf, area.x, y, r, &badge(s, vs), t);
    });
    let prompt = guest_prompt(s);
    if let Some((_, sas)) = &prompt {
        line(buf, &|buf, y| {
            let x = put(buf, area.x, y, "code ", r, t.dim);
            gradient(buf, x, y, &sas_text(sas), r, t, t.bold);
        });
    }
    let host_ask = s
        .pairing
        .as_ref()
        .filter(|_| s.role == Role::Host)
        .map(|p| match p.relay {
            Some(_) => "a approve  v viewer  r reject  d deny",
            None => "a accept  r reject",
        });
    let hint = match (s.role, &prompt, vs.confirm_revoke, host_ask) {
        _ if vs.quitting => "press q again to force quit",
        (_, _, Some(_), _) => "y revoke, any key cancels",
        (Role::Host, _, _, Some(h)) => h,
        (Role::Guest, Some(_), _, _) => "y match  n differ",
        (Role::Guest, None, None, _) if s.git == GitUi::Held => "g release git  q quit",
        (Role::Host, ..) if s.listen.is_some() && s.online() => "o go offline  q quit",
        (Role::Host, ..) if s.listen.is_some() => "o go online  q quit",
        _ => "q quit",
    };
    line(buf, &|buf, y| {
        put(buf, area.x, y, hint, r, t.dim);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vouch_prompt_says_it_is_for_a_sandbox_the_guest_creates() {
        use crate::proto::{Name, hs::Ceiling};
        use crate::tui::RelayAsk;
        let p = PairPrompt {
            peer: 3,
            name: Name::new("vouched-abcd").unwrap(),
            sas: None,
            expires_ms: 0,
            relay: Some(RelayAsk {
                fpr: [0xab; 8],
                role: Ceiling::Editor,
                kind: AskKind::Vouch {
                    by: Name::new("alice").unwrap(),
                },
            }),
        };
        let card = host_pairing(&p);
        assert_eq!(card.title, "Sandbox for a guest");
        let detail = card.detail.unwrap();
        assert!(detail.contains("a sandbox alice is creating"), "{detail}");
        assert!(card.hint.contains("creating a sandbox"), "{}", card.hint);
        assert!(card.keys.contains(&("d", "deny")));
    }
    use crate::proto::{Name, Notice, RelPath};
    use crate::tui::{FoundHost, PeerIo, PeerView};
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::Duration;

    #[test]
    fn clean_strips_terminal_escapes_and_bidi() {
        assert_eq!(clean("a\x1b[2Jb\x07c\u{202e}d\r\n", 50), "a[2Jbcd");
        assert_eq!(clean("\u{9b}31m", 50), "31m");
        assert_eq!(clean("abcdef", 4), "abc…");
        assert_eq!(clean("abcd", 4), "abcd");
        assert_eq!(sas_text(b"ABCD\x1bFGH"), "ABCD-?FGH");
    }

    #[test]
    fn arabic_marks_line_separators_and_tag_characters_are_hidden() {
        for c in [
            '\u{061c}',
            '\u{2028}',
            '\u{2029}',
            '\u{e0000}',
            '\u{e0001}',
            '\u{e0041}',
            '\u{e007f}',
        ] {
            assert!(is_hidden_char(c), "{:x}", c as u32);
        }
        assert_eq!(
            clean("a\u{061c}b\u{2028}c\u{2029}d\u{e0041}\u{e007f}e", 50),
            "abcde"
        );
        assert!(
            !is_hidden_char('\u{0627}')
                && !is_hidden_char('\u{e0080}')
                && !is_hidden_char('\u{2027}')
        );
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(fmt_count(1_234_567), "1,234,567");
        assert_eq!(fmt_count(12), "12");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1536), "1.5 KiB");
        assert_eq!(fmt_rtt(1500), "1.5 ms");
        assert_eq!(fmt_rtt(25_000), "25 ms");
        assert_eq!(fmt_utc(3_723_000), "01:02:03");
    }

    #[test]
    fn a_git_claim_notice_names_its_holder_without_terminal_escapes() {
        let held = |p: RelPath| Notice {
            kind: NoticeKind::GitClaimed,
            path: p,
        };
        let row = notice_row(1, &held(RelPath::new("alice").unwrap()));
        assert_eq!(row.word, "git busy");
        assert_eq!(row.path, ".git is held by alice");
        let anon = notice_row(1, &held(RelPath::root()));
        assert_eq!(anon.path, ".git is held by another session");
        let plain = notice_row(1, &notice("src/a.rs"));
        assert_eq!(plain.path, "src/a.rs");
    }

    const EVIL: &str = "vm\x1b[31m\u{202e}\x07";

    fn notice(path: &str) -> Notice {
        Notice {
            kind: NoticeKind::Refused,
            path: RelPath::new(path).unwrap(),
        }
    }

    fn peer(id: u64, state: ConnState) -> PeerView {
        PeerView {
            id,
            name: Name::new(EVIL).unwrap(),
            fpr: [1; 8],
            state,
            rtt_us: 300,
        }
    }

    fn snaps() -> Vec<UiSnapshot> {
        let mut out = Vec::new();
        let mut host = UiSnapshot::new(Role::Host);
        host.project = Some(Name::new("proj\x1b]0;pwn\x07").unwrap());
        host.root = Some("/Users/someone/Projects/\x1b[2Jdeep/nested/code".into());
        host.listen = Some("127.0.0.1:47480".parse().unwrap());
        out.push(host.clone());
        host.peers.push(peer(1, ConnState::Live));
        host.peers
            .push(peer(2, ConnState::Syncing { done: 5, total: 9 }));
        host.io.push(PeerIo {
            id: 1,
            tx: 10,
            rx: 20,
            pending: 2,
        });
        host.push_notice(5_000, notice("src/\x1b[2Jmain.rs"));
        host.hint("pairing is disabled (--no-pair): only trusted guests can connect");
        out.push(host.clone());
        host.pairing = Some(PairPrompt {
            peer: 2,
            name: Name::new(EVIL).unwrap(),
            sas: Some(*b"AB3D7FGH"),
            expires_ms: 60_000,
            relay: None,
        });
        out.push(host);
        let mut guest = UiSnapshot::new(Role::Guest);
        guest.discovering = true;
        out.push(guest.clone());
        guest.hosts.push(FoundHost {
            label: Name::new(EVIL).unwrap(),
            addr: "10.0.0.2:47480".parse().unwrap(),
            fpr: [2; 8],
            paired: true,
        });
        out.push(guest.clone());
        guest.discovering = false;
        guest.host_addr = Some("10.0.0.2:47480".parse().unwrap());
        guest.mount = Some("/home/\x1b[2Jme/proj".into());
        out.push(guest.clone());
        for st in [
            ConnState::Pairing { sas: *b"Z9Y8X7W6" },
            ConnState::Syncing { done: 3, total: 7 },
            ConnState::Live,
            ConnState::Disconnected {
                since_ms: 1_000,
                reason: None,
            },
        ] {
            guest.peers = vec![peer(9, st)];
            out.push(guest.clone());
        }
        guest.mounted = true;
        guest.guest.prefetch_total = 10;
        guest.guest.prefetch_done = 4;
        guest.guest.inflight = 3;
        guest.stats.skew_ms = 4000;
        guest.peers = vec![peer(9, ConnState::Live)];
        guest.push_notice(5_000, notice("a\u{202e}b"));
        out.push(guest);
        out
    }

    fn render(s: &UiSnapshot, vs: &mut ViewState, w: u16, h: u16) -> Buffer {
        render_hits(s, vs, w, h).0
    }

    fn render_hits(s: &UiSnapshot, vs: &mut ViewState, w: u16, h: u16) -> (Buffer, Hits) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        vs.observe(s, vs.t, 6_000);
        let mut hits = Hits::default();
        term.draw(|f| hits = draw(f, s, vs)).unwrap();
        (term.backend().buffer().clone(), hits)
    }

    fn entry(id: u64, what: What, by: By, path: &str) -> Entry {
        Entry {
            id,
            ts_ms: 5_000 + id,
            what,
            by,
            path: if path.is_empty() {
                RelPath::root()
            } else {
                RelPath::new(path).unwrap()
            },
            from: None,
            size: 10,
            old: Some([id as u8; 32]),
            new: Some([9; 32]),
            ver: 1,
            merged: false,
        }
    }

    // newest first, as the feed's window gives them
    fn feed_rows_sample() -> Vec<Entry> {
        let guest = By::Guest {
            id: 2,
            name: Name::new(EVIL).unwrap(),
        };
        let mut renamed = entry(7, What::Renamed, By::Host, "new/name.rs");
        renamed.from = Some(RelPath::new("old/name.rs").unwrap());
        let mut merged = entry(5, What::Modified, By::Local, "lib/x.rs");
        merged.merged = true;
        vec![
            entry(
                9,
                What::Notice(NoticeKind::Refused),
                By::Local,
                "a\u{202e}b",
            ),
            entry(8, What::Burst(40), By::Host, ""),
            renamed,
            entry(6, What::Link, By::Host, "ln"),
            merged,
            entry(4, What::DirAdded, By::Remote, "docs"),
            entry(3, What::Removed, guest, "src/\x1b[2Jmain.rs"),
            entry(2, What::Added, By::Host, "docs/a.md"),
            entry(1, What::Modified, By::Host, "src/main.rs"),
        ]
    }

    fn sample_diff() -> DiffView {
        let line = |kind, text: &str| crate::tui::diff::DiffLine {
            kind,
            text: text.to_owned(),
        };
        DiffView {
            label: "working tree vs git HEAD",
            added: 2,
            removed: 1,
            lines: vec![
                line(Kind::Hunk, "@@ -1,3 +1,4 @@"),
                line(Kind::Context, "fn main() {"),
                line(Kind::Del, "    old();"),
                line(Kind::Add, "    new();"),
                line(Kind::Add, "    日本語();"),
                line(Kind::Context, "}"),
            ],
            cut: Some("diff cut at 2000 lines".to_owned()),
            unavailable: None,
            detail: None,
        }
    }

    fn binary_diff() -> DiffView {
        DiffView {
            label: "this change",
            added: 0,
            removed: 0,
            lines: Vec::new(),
            cut: None,
            unavailable: Some("binary file".to_owned()),
            detail: Some("old 1.2 MiB, new 1.3 MiB".to_owned()),
        }
    }

    fn open_diff(f: &mut FeedUi, body: DiffBody) {
        f.diff = Some(OpenDiff {
            req: 1,
            entry: f.rows[f.rows.len() - 1].clone(),
            body,
            scroll: 0,
        });
    }

    fn feed_ui() -> FeedUi {
        let mut f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        f.set_rows(feed_rows_sample(), 9, 20, 1);
        f
    }

    // snapshots paired with the feed state they are drawn with; the feed lives in the view state
    fn feed_states() -> Vec<(UiSnapshot, FeedUi)> {
        let all = snaps();
        let (host, guest) = (all[1].clone(), all[all.len() - 1].clone());
        let mut out = Vec::new();
        for s in [host, guest] {
            let plain = feed_ui();
            let mut selected = feed_ui();
            selected.select(3);
            selected.focus = Focus::Activity;
            let mut ready = feed_ui();
            open_diff(&mut ready, DiffBody::Ready(sample_diff()));
            if let Some(d) = &mut ready.diff {
                d.scroll = 2;
            }
            let mut loading = feed_ui();
            open_diff(&mut loading, DiffBody::Loading);
            let mut binary = feed_ui();
            open_diff(&mut binary, DiffBody::Ready(binary_diff()));
            let empty = FeedUi {
                on: true,
                ..FeedUi::default()
            };
            for f in [plain, selected, ready, loading, binary, empty] {
                out.push((s.clone(), f));
            }
        }
        out
    }

    #[test]
    fn every_state_lays_out_at_every_size_without_escapes() {
        let now = Instant::now();
        let sizes = (1..=200u16)
            .step_by(7)
            .flat_map(|w| (1..=60u16).step_by(5).map(move |h| (w, h)));
        let plain = snaps().into_iter().map(|s| (s, FeedUi::default()));
        for depth in [Depth::True, Depth::Mono] {
            for (s, feed) in plain.clone().chain(feed_states()) {
                for (w, h) in sizes.clone().chain([(60, 16), (80, 24), (200, 60), (1, 1)]) {
                    let mut vs = ViewState::new(depth, now);
                    vs.feed = feed.clone();
                    let buf = render(&s, &mut vs, w, h);
                    for c in &buf.content {
                        assert!(
                            !c.symbol().chars().any(is_hidden_char),
                            "{:?} {w}x{h}: {:?}",
                            s.role,
                            c.symbol()
                        );
                    }
                }
            }
        }
    }

    fn text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn exec_prompt(argv: Vec<String>) -> ExecPrompt {
        ExecPrompt {
            id: 1,
            caller: Name::new("laptop").unwrap(),
            fpr: [0xab; 8],
            role: crate::proto::hs::Ceiling::Editor,
            cmd: ExecCmd::Argv(argv),
            cwd: "project/sub".into(),
            env: vec!["RUST_LOG".into()],
            pty: false,
            stdin: false,
            limits: "wall 60s".into(),
            expires_ms: 0,
            truncated: false,
        }
    }

    #[test]
    fn an_exec_card_shows_the_whole_command_escaped_with_its_facts_and_keys() {
        let mut s = snaps()[1].clone();
        let argv = vec![
            "cargo".into(),
            "build".into(),
            "with space".into(),
            "esc\u{1b}[2J".into(),
        ];
        s.exec_asks.push(exec_prompt(argv));
        let mut vs = ViewState::new(Depth::True, Instant::now());
        assert!(prompt_open(&s, &vs));
        let t = text(&render(&s, &mut vs, 120, 36));
        assert!(t.contains("Run a command here?"), "{t}");
        assert!(
            t.contains("cargo build 'with space' 'esc\\u{1b}[2J'"),
            "{t}"
        );
        assert!(t.contains("in project/sub"), "{t}");
        assert!(t.contains("env RUST_LOG  pty no"), "{t}");
        assert!(t.contains("limits wall 60s"), "{t}");
        assert!(t.contains("allow and remember"), "{t}");
        assert!(t.contains("abababababababab"), "{t}");
        let keys: Vec<&str> = key_hints(&s, &vs).iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["a", "A", "r", "d", "q"]);
    }

    #[test]
    fn a_command_too_long_for_the_card_says_how_much_is_not_shown() {
        let mut s = snaps()[1].clone();
        let argv: Vec<String> = (0..400).map(|i| format!("argument-{i}")).collect();
        s.exec_asks.push(exec_prompt(argv));
        s.exec_asks[0].stdin = true;
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 80, 24));
        // the start and the end show, with how many bytes between them are not
        assert!(t.contains("argument-0 "), "{t}");
        assert!(t.contains("argument-399"), "{t}");
        let hidden = t
            .split('[')
            .nth(1)
            .and_then(|r| r.split(" bytes hidden]").next())
            .and_then(|n| n.parse::<usize>().ok());
        assert!(hidden.is_some_and(|n| n > 1000), "{t}");
        assert!(t.contains("remember (A) is off"), "{t}");
        assert!(t.contains("stdin open"), "{t}");
        let keys: Vec<&str> = key_hints(&s, &vs).iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["a", "r", "d", "q"]);
        // with room for all of it, everything shows and remember is back
        let t = text(&render(&s, &mut vs, 200, 200));
        assert!(!t.contains("bytes hidden"), "{t}");
        let keys: Vec<&str> = key_hints(&s, &vs).iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["a", "A", "r", "d", "q"]);
    }

    #[test]
    fn head_and_tail_split_what_does_not_fit_around_one_marker_row() {
        let lines: Vec<String> = (0..10).map(|i| format!("{i:03}")).collect();
        assert_eq!(head_and_tail(&lines, 10), (10, None, 0));
        assert_eq!(head_and_tail(&lines, 6), (3, Some(15), 2));
        assert_eq!(head_and_tail(&lines, 1), (0, Some(30), 0));
        assert_eq!(head_and_tail(&lines, 0), (0, Some(30), 0));
    }

    #[test]
    fn a_code_compare_with_another_machine_uses_the_pairing_card() {
        let mut s = snaps()[1].clone();
        s.peer_asks.push(PeerPrompt {
            id: 1 << 40,
            name: Name::new("buildbox").unwrap(),
            fpr: [0xcd; 8],
            sas: *b"ABCDEFGH",
            role: crate::proto::hs::Ceiling::Viewer,
            unverified: true,
            incoming: true,
            expires_ms: 0,
            machine: String::new(),
            os: String::new(),
            arch: String::new(),
            ephemeral: false,
            sandbox: false,
            project: String::new(),
            via: String::new(),
        });
        let mut vs = ViewState::new(Depth::True, Instant::now());
        assert!(prompt_open(&s, &vs));
        let t = text(&render(&s, &mut vs, 120, 30));
        assert!(t.contains("Machine opens a session"), "{t}");
        assert!(t.contains("buildbox"), "{t}");
        assert!(t.contains("cdcdcdcdcdcdcdcd"), "{t}");
        assert!(t.contains("as viewer"), "{t}");
        assert!(t.contains("unverified (from the server)"), "{t}");
        let keys: Vec<&str> = key_hints(&s, &vs).iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["a", "e", "r", "q"]);
        s.peer_asks[0].incoming = false;
        let keys: Vec<&str> = key_hints(&s, &vs).iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["a", "v", "r", "q"]);
    }

    #[test]
    fn a_code_compare_card_says_which_machine_asks_in_which_project_and_what_accepting_allows() {
        let mut s = snaps()[1].clone();
        s.peer_asks.push(PeerPrompt {
            id: 1 << 40,
            name: Name::new("mxci-builder").unwrap(),
            fpr: [0xcd; 8],
            sas: *b"ABCDEFGH",
            role: crate::proto::hs::Ceiling::Editor,
            unverified: false,
            incoming: false,
            expires_ms: 0,
            machine: "m_42".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            ephemeral: true,
            sandbox: true,
            project: "web".into(),
            via: "local".into(),
        });
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 120, 40));
        assert!(
            t.contains("machine m_42  linux x86_64  sandbox  ephemeral"),
            "{t}"
        );
        assert!(t.contains("project web"), "{t}");
        assert!(
            t.contains("approved here locally; it has not approved this machine"),
            "{t}"
        );
        assert!(t.contains("as editor it may also run commands"), "{t}");
        s.peer_asks[0].incoming = true;
        let t = text(&render(&s, &mut vs, 120, 40));
        assert!(
            !t.contains("approved here locally"),
            "a machine that asks this one has no earlier approval to show: {t}"
        );
    }

    #[test]
    fn host_text_keeps_one_column_of_padding_inside_borders() {
        let s = &snaps()[1];
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let buf = render(s, &mut vs, 80, 24);
        for y in 0..24u16 {
            let row: Vec<&str> = (0..80).map(|x| buf[(x, y)].symbol()).collect();
            if row[0] == "│" {
                assert_eq!(
                    row[1],
                    " ",
                    "row {y} touches the left border: {}",
                    text(&buf)
                );
                assert_eq!(row[78], " ", "row {y} touches the right border");
            }
        }
        let t = text(&buf);
        assert!(
            t.contains("proj host") && t.contains("Guests") && t.contains("Activity"),
            "{t}"
        );
        assert!(t.contains("[2Jmain.rs") && t.contains("refused"), "{t}");
    }

    #[test]
    fn pairing_code_is_shown_large_and_keys_are_offered() {
        let s = &snaps()[2];
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(s, &mut vs, 100, 30));
        assert!(t.contains("Pairing request"), "{t}");
        assert!(t.contains("a accept") && t.contains("r reject"), "{t}");
        assert!(t.matches(['█', '▀', '▄']).count() > 80, "{t}");
        let small = text(&render(s, &mut vs, 40, 12));
        assert!(small.contains("A B 3 D - 7 F G H"), "{small}");
        let tiny = text(&render(s, &mut vs, 30, 6));
        assert!(
            tiny.contains("AB3D-7FGH") && tiny.contains("a accept"),
            "{tiny}"
        );
    }

    #[test]
    fn guest_phases_map_to_scenes() {
        let all = snaps();
        let vs = ViewState::new(Depth::True, Instant::now());
        let area = Rect::new(0, 0, 80, 24);
        let scenes: Vec<Scene> = all[3..].iter().map(|s| scene(s, &vs, area)).collect();
        assert_eq!(
            scenes,
            [
                Scene::GuestPick,
                Scene::GuestPick,
                Scene::GuestSetup,
                Scene::GuestPrompt,
                Scene::GuestSetup,
                Scene::GuestSetup,
                Scene::GuestLive,
                Scene::GuestLive,
            ]
        );
        assert_eq!(phase(&all[8]), Phase::Mount);
        assert_eq!(phase(&all[10]), Phase::Warm);
        assert_eq!(scene(&all[0], &vs, Rect::new(0, 0, 20, 20)), Scene::Tiny);
    }

    #[test]
    fn flows_sample_while_busy_and_go_quiet_after() {
        let t0 = Instant::now();
        let mut f = Flow::default();
        f.observe(t0, 0, 0);
        assert_eq!(f.due(), None);
        f.observe(t0 + Duration::from_secs(60), 0, 4096);
        assert_eq!(f.rates(), (0.0, 4096.0));
        let mut ticks = 0;
        while let Some(d) = f.due() {
            f.observe(d, 0, 4096);
            ticks += 1;
            assert!(ticks <= anim::HISTORY, "never went idle");
        }
        assert_eq!(ticks, anim::HISTORY);
        assert_eq!(f.rates(), (0.0, 0.0));
    }

    #[test]
    fn idle_live_host_has_no_deadline_but_animations_do() {
        let t0 = Instant::now();
        let mut s = snaps()[1].clone();
        s.peers.truncate(1);
        let mut vs = ViewState::new(Depth::True, t0);
        vs.observe(&s, t0, 10_000);
        assert!(vs.deadline(&s).is_some(), "a new guest should pulse");
        let later = t0 + Duration::from_secs(3);
        vs.observe(&s, later, 13_000);
        assert_eq!(vs.deadline(&s), None);
        s.stats.commits += 5;
        vs.observe(&s, later, 13_000);
        assert_eq!(vs.deadline(&s), Some(later + FRAME));
        vs.observe(&s, later + Duration::from_secs(1), 14_000);
        assert_eq!(vs.deadline(&s), None);
        s.push_notice(14_000, notice("x"));
        assert!(vs.deadline(&s).is_some());
        vs.observe(&s, later + Duration::from_secs(2), 15_100);
        assert_eq!(vs.deadline(&s), None);
        s.peers.clear();
        vs.observe(&s, later + Duration::from_secs(3), 16_000);
        let d = vs.deadline(&s).expect("waiting host spins");
        assert!(d <= vs.t + anim::SPIN);
    }

    #[test]
    fn unfocused_sleeps_and_long_idle_slows_the_spinner() {
        let t0 = Instant::now();
        let s = UiSnapshot::new(Role::Host);
        let mut vs = ViewState::new(Depth::True, t0);
        let t1 = t0 + Duration::from_secs(5);
        vs.observe(&s, t1, 5_000);
        let d = vs.deadline(&s).expect("waiting host spins");
        assert!(d > t1 && d <= t1 + SPIN, "{d:?}");
        vs.focused = false;
        assert_eq!(vs.deadline(&s), None);
        vs.focused = true;
        let t2 = t0 + IDLE_AFTER + Duration::from_millis(10);
        vs.observe(&s, t2, 40_000);
        let d = vs.deadline(&s).unwrap();
        assert!(d > t2 + SPIN && d <= t2 + SPIN_IDLE, "{:?}", d - t2);
        assert_eq!(d.saturating_duration_since(t0).as_millis() % 500, 0);
        vs.touch(t2);
        let d = vs.deadline(&s).unwrap();
        assert!(d <= t2 + SPIN);
        let mut busy = s.clone();
        busy.stats.commits = 3;
        vs.observe(&busy, t2 + Duration::from_secs(40), 80_000);
        vs.observe(&busy, t2 + Duration::from_secs(41), 81_000);
        assert!(vs.spin_period() == SPIN_IDLE);
        vs.focused = false;
        busy.stats.commits = 4;
        vs.observe(&busy, t2 + Duration::from_secs(42), 82_000);
        assert_eq!(
            vs.deadline(&busy),
            None,
            "tweens do not wake an unfocused terminal"
        );
    }

    #[test]
    fn hints_keep_their_rows_when_notices_fill_the_activity_panel() {
        let mut s = UiSnapshot::new(Role::Host);
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        for i in 0..60u64 {
            s.push_notice(i * 10, notice(&format!("dir/file{i}.rs")));
        }
        s.hint("injector fault: host changes are not replayed");
        let mut vs = ViewState::new(Depth::True, Instant::now());
        for (w, h) in [(80, 24), (100, 14), (60, 40)] {
            let t = text(&render(&s, &mut vs, w, h));
            assert!(t.contains("injector fault"), "{w}x{h}\n{t}");
            assert!(t.contains("file59.rs"), "{w}x{h}\n{t}");
        }
    }

    #[test]
    fn hints_follow_the_notices_when_there_is_room() {
        let mut s = UiSnapshot::new(Role::Host);
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        s.push_notice(10, notice("dir/file0.rs"));
        s.push_notice(20, notice("dir/file1.rs"));
        s.hint("injector fault: host changes are not replayed");
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 80, 24));
        let (newest, oldest, hint) = (
            t.find("file1.rs").unwrap(),
            t.find("file0.rs").unwrap(),
            t.find("injector fault").unwrap(),
        );
        assert!(newest < oldest && oldest < hint, "{t}");
    }

    #[test]
    fn long_paths_keep_their_filename_when_truncated() {
        let deep = "dd/".repeat(70);
        let mut s = UiSnapshot::new(Role::Host);
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        s.root = Some(format!("/{deep}keepme-root").as_str().into());
        s.push_notice(10, notice(&format!("{deep}keepme-final-name.rs")));
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 80, 24));
        assert!(t.contains("keepme-root"), "{t}");
        assert!(t.contains("keepme-final-name.rs"), "{t}");
        assert_eq!(clean_path("a\x1b[2Jb\u{202e}c"), "a[2Jbc");
    }

    fn live_guest() -> UiSnapshot {
        let mut g = snaps().pop().unwrap();
        g.stats.skew_ms = 0;
        g.guest.prefetch_total = 0;
        g
    }

    #[test]
    fn the_ram_row_shows_only_when_the_tier_is_on_and_reports_its_hit_rate() {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let mut s = live_guest();
        assert!(!live_rows(&s).contains(&Row::Ram));
        s.guest.ram_cap = 8 << 30;
        assert!(live_rows(&s).contains(&Row::Ram));
        let t = text(&render(&s, &mut vs, 90, 40));
        let ram_line = |t: &str| t.lines().find(|l| l.contains(" ram ")).map(str::to_owned);
        assert!(
            ram_line(&t).is_some_and(|l| l.contains("no reads yet")),
            "{t}"
        );
        s.guest.ram_hits = 75;
        s.guest.ram_misses = 25;
        s.guest.ram_bytes = 3 << 20;
        let t = text(&render(&s, &mut vs, 90, 40));
        let l = ram_line(&t).unwrap_or_default();
        assert!(l.contains("75% hits") && l.contains("of 8"), "{t}");
    }

    #[test]
    fn small_session_panels_keep_the_critical_rows_and_count_the_rest() {
        let s = snaps().pop().unwrap();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 80, 12));
        for want in ["clock skew", "link", "files", "data", "+5 more"] {
            assert!(t.contains(want), "{want}\n{t}");
        }
        let wide = text(&render(&s, &mut vs, 200, 60));
        assert!(
            wide.contains("clock skew") && !wide.contains("more"),
            "{wide}"
        );
    }

    #[test]
    fn the_git_claim_row_shows_held_busy_and_free_and_is_absent_without_a_claim() {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let mut s = live_guest();
        let t = text(&render(&s, &mut vs, 120, 40));
        assert!(
            !t.contains("claim held") && !t.contains("claim free"),
            "{t}"
        );
        assert!(!live_rows(&s).contains(&Row::Git));
        s.git = GitUi::Held;
        let t = text(&render(&s, &mut vs, 120, 40));
        assert!(t.contains("claim held by this session"), "{t}");
        assert!(t.contains("release git claim"), "{t}");
        s.git = GitUi::Busy("bob".into());
        let t = text(&render(&s, &mut vs, 120, 40));
        assert!(t.contains("claim held by bob"), "{t}");
        assert!(!t.contains("release git claim"), "{t}");
        s.git = GitUi::Free;
        let t = text(&render(&s, &mut vs, 120, 40));
        assert!(t.contains("claim free"), "{t}");
    }

    #[test]
    fn dropped_rows_are_the_least_important_ones() {
        let rows = live_rows(&snaps().pop().unwrap());
        assert_eq!(rows.len(), 9);
        let (shown, more) = fit_rows(rows.clone(), 5);
        assert_eq!(more, 5);
        assert_eq!(shown, [Row::Link, Row::Files, Row::Data, Row::Skew]);
        assert_eq!(fit_rows(rows.clone(), 9), (rows.clone(), 0));
        let (one, more) = fit_rows(rows.clone(), 1);
        assert_eq!((one, more), (vec![Row::Skew], 8));
        assert_eq!(fit_rows(rows, 0), (Vec::new(), 9));
    }

    #[test]
    fn narrow_counters_clip_the_least_important_ones_first() {
        let mut s = UiSnapshot::new(Role::Host);
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        s.stats.refused = 5;
        s.stats.skew_ms = 4000;
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 44, 24));
        assert!(t.contains("refused") && t.contains("clock skew"), "{t}");
        assert!(!t.contains("merged"), "{t}");
        let wide = text(&render(&s, &mut vs, 120, 24));
        let (merged, refused, skew) = (
            wide.find("merged").unwrap(),
            wide.find("refused").unwrap(),
            wide.find("clock skew").unwrap(),
        );
        assert!(merged < refused && refused < skew, "{wide}");
    }

    fn files_line(s: &UiSnapshot) -> String {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(s, &mut vs, 90, 30));
        t.lines()
            .find(|l| l.contains("files  "))
            .unwrap_or_else(|| panic!("no files row\n{t}"))
            .to_owned()
    }

    #[test]
    fn the_files_row_claims_sync_only_where_an_injector_runs() {
        let mut g = live_guest();
        let bare = files_line(&g);
        assert!(
            !bare.contains("in sync") && !bare.contains("queued"),
            "{bare}"
        );
        g.guest.backend = "fskit";
        g.guest.inval = "injected";
        assert!(files_line(&g).contains("events in sync"));
        g.stats.inject_backlog = 3;
        assert!(files_line(&g).contains("3 events queued"));
        g.stats.inject_backlog = 0;
        g.guest.inval = "native";
        let native = files_line(&g);
        assert!(
            native.contains("natively") && !native.contains("in sync"),
            "{native}"
        );
        g.guest.inval = "off";
        assert!(files_line(&g).contains("not told"));
        g.guest.inval = "probing";
        assert!(files_line(&g).contains("checking"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_files_row_does_not_claim_sync_after_an_injector_fault() {
        let mut g = live_guest();
        g.guest.backend = "fskit";
        g.guest.inval = "injected";
        for hint in [
            crate::guest::inject::UNSEEN_HINT,
            crate::guest::inject::ROOT_HINT,
        ] {
            g.hints = vec![hint];
            let line = files_line(&g);
            assert!(line.contains("not replayed"), "{line}");
            assert!(!line.contains("in sync"), "{line}");
        }
        g.hints = vec!["mdns advertising failed: guests must join by address"];
        assert!(files_line(&g).contains("events in sync"));
    }

    #[test]
    fn ipv6_host_addresses_keep_scope_and_port() {
        use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
        let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x1234, 0x5678, 0x9abc, 0xdef0);
        let mut s = UiSnapshot::new(Role::Guest);
        s.discovering = true;
        s.hosts.push(FoundHost {
            label: Name::new("lab").unwrap(),
            addr: SocketAddr::V6(SocketAddrV6::new(ip, 47480, 0, 12)),
            fpr: [2; 8],
            paired: false,
        });
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 100, 24));
        assert!(t.contains("fe80::1234:5678:9abc:def0%12]:47480"), "{t}");
        let narrow = text(&render(&s, &mut vs, 60, 24));
        assert!(
            narrow.contains('…') && narrow.contains("]:47480"),
            "{narrow}"
        );
    }

    #[test]
    fn quitting_says_how_to_force_it() {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let host = snaps()[1].clone();
        let guest = snaps().pop().unwrap();
        for s in [&host, &guest] {
            let calm = text(&render(s, &mut vs, 80, 24));
            assert!(!calm.contains("force quit"), "{calm}");
        }
        vs.quitting = true;
        for s in [&host, &guest] {
            let t = text(&render(s, &mut vs, 80, 24));
            assert!(t.contains("press q again to force quit"), "{t}");
        }
        let tiny = text(&render(&host, &mut vs, 30, 6));
        assert!(tiny.contains("press q again to force quit"), "{tiny}");
    }

    #[test]
    fn a_busy_flow_does_not_turn_a_drawing_gap_into_one_huge_sample() {
        let t0 = Instant::now();
        let mut f = Flow::default();
        f.observe(t0, 0, 0);
        f.observe(t0 + Duration::from_secs(1), 0, 1000);
        assert_eq!(f.rates(), (0.0, 1000.0));
        f.observe(t0 + Duration::from_secs(31), 0, 31_000);
        assert_eq!(f.rates(), (0.0, 1000.0));
        f.observe(t0 + Duration::from_secs(32), 0, 32_000);
        assert_eq!(f.rates(), (0.0, 1000.0));
        f.observe(t0 + Duration::from_secs(33), 0, 34_000);
        assert_eq!(f.rates(), (0.0, 2000.0));
    }

    #[test]
    fn progress_never_reads_above_a_hundred_percent() {
        let over = ConnState::Syncing {
            done: 20,
            total: 10,
        };
        assert_eq!(state_text(&over, 0), "syncing 100%");
        assert_eq!(
            state_text(&ConnState::Syncing { done: 5, total: 10 }, 0),
            "syncing 50%"
        );
        let vs = ViewState::new(Depth::True, Instant::now());
        assert_eq!(chip(&over, &vs).text, "sync 100%");
    }

    #[test]
    fn the_pairing_card_wraps_its_hint_and_keeps_the_key_row_when_short() {
        let s = &snaps()[2];
        let mut vs = ViewState::new(Depth::True, Instant::now());
        for h in [8, 9, 10, 12] {
            let t = text(&render(s, &mut vs, 40, h));
            assert!(t.contains("a accept") && t.contains("r reject"), "{h}\n{t}");
            assert!(t.contains("A B 3 D - 7 F G H"), "{h}\n{t}");
            assert!(t.contains("same code"), "{h}\n{t}");
        }
        let wide = text(&render(s, &mut vs, 100, 30));
        assert!(
            wide.contains("accept only if the guest shows the same code"),
            "{wide}"
        );
    }

    fn offline_guest(reason: Option<&str>) -> UiSnapshot {
        let mut g = live_guest();
        g.peers = vec![peer(
            9,
            ConnState::Disconnected {
                since_ms: 1_000,
                reason: reason.map(str::to_owned),
            },
        )];
        g
    }

    #[test]
    fn the_reconnect_banner_names_why_the_link_dropped() {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(
            &offline_guest(Some("connection timed out")),
            &mut vs,
            100,
            30,
        ));
        assert!(
            t.contains("reconnecting") && t.contains("(connection timed out)"),
            "{t}"
        );
        let bare = text(&render(&offline_guest(None), &mut vs, 100, 30));
        assert!(
            bare.contains("reconnecting") && !bare.contains("timed out"),
            "{bare}"
        );
    }

    #[test]
    fn a_long_or_hostile_reason_is_cut_to_the_row_and_cleaned() {
        let why = format!("protocol error: {}\x1b[2J\u{202e}", "x".repeat(200));
        let s = offline_guest(Some(&why));
        for (w, h) in [(30, 12), (60, 16), (80, 24), (200, 60)] {
            let mut vs = ViewState::new(Depth::True, Instant::now());
            let buf = render(&s, &mut vs, w, h);
            for c in &buf.content {
                assert!(!c.symbol().chars().any(is_hidden_char), "{w}x{h}");
            }
        }
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 80, 24));
        let row = t.lines().find(|l| l.contains("host unreachable")).unwrap();
        assert!(row.contains("protocol error") && row.contains('…'), "{row}");
    }

    #[test]
    fn hashing_shows_on_the_host_counters_only_while_files_are_pending() {
        let mut s = UiSnapshot::new(Role::Host);
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        let mut vs = ViewState::new(Depth::True, Instant::now());
        assert!(!text(&render(&s, &mut vs, 120, 24)).contains("hashing"));
        s.stats.hash_pending = 1234;
        s.stats.refused = 5;
        s.stats.skew_ms = 4000;
        let wide = text(&render(&s, &mut vs, 120, 24));
        let (refused, hashing, skew) = (
            wide.find("refused").unwrap(),
            wide.find("hashing 1,234").unwrap(),
            wide.find("clock skew").unwrap(),
        );
        assert!(refused < hashing && hashing < skew, "{wide}");
        let narrow = text(&render(&s, &mut vs, 44, 24));
        assert!(
            narrow.contains("clock skew") && !narrow.contains("hashing"),
            "{narrow}"
        );
    }

    #[test]
    fn byte_columns_appear_only_once_a_peer_has_counters() {
        let mut s = snaps()[1].clone();
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let with = text(&render(&s, &mut vs, 100, 30));
        assert!(with.contains("traffic") && with.contains("queue"), "{with}");
        s.io[0].tx = 0;
        s.io[0].rx = 0;
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let without = text(&render(&s, &mut vs, 100, 30));
        assert!(!without.contains("traffic"), "{without}");
        assert!(
            without.contains("queue") && without.contains("rtt"),
            "{without}"
        );
        let cols: Vec<Col> = guest_cols(100, false, false)
            .iter()
            .map(|(c, _)| *c)
            .collect();
        assert!(cols == [Col::Name, Col::Fpr, Col::State, Col::Rtt, Col::Pending]);
        let cols: Vec<Col> = guest_cols(100, false, true)
            .iter()
            .map(|(c, _)| *c)
            .collect();
        assert!(
            cols == [
                Col::Name,
                Col::Fpr,
                Col::State,
                Col::Rtt,
                Col::Via,
                Col::Pending
            ],
            "a cloud session shows its path"
        );
    }

    #[test]
    fn cloud_guests_show_the_carrier_they_run_on() {
        let mut s = snaps()[1].clone();
        let fpr = s.peers[0].fpr;
        s.paths.push(crate::tui::PeerPath {
            id: 1,
            peer: Some(fpr),
            via: Some(crate::tui::Via::Direct),
            rtt_us: 900,
            relay_up: true,
            direct_up: true,
            upgradable: true,
            since_ms: 0,
        });
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let t = text(&render(&s, &mut vs, 100, 30));
        assert!(t.contains("path") && t.contains("direct"), "{t}");
        s.paths[0].via = None;
        let t = text(&render(&s, &mut vs, 100, 30));
        assert!(t.contains("down"), "{t}");
    }

    #[test]
    fn sixteen_colour_terminals_keep_fixed_accent_roles_while_breathing() {
        use ratatui::style::Color;
        let mut vs = ViewState::new(Depth::Ansi16, Instant::now());
        let s = &snaps()[2];
        let buf = render(s, &mut vs, 100, 30);
        assert!(
            buf.content.iter().any(|c| c.fg == Color::Yellow),
            "pairing badge should stay yellow"
        );
    }

    fn host_with(feed: FeedUi) -> (UiSnapshot, ViewState) {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        vs.feed = feed;
        (snaps()[1].clone(), vs)
    }

    // ids newest..=newest-n+1, newest first
    fn ring(newest: u64, n: u64) -> Vec<Entry> {
        (0..n)
            .map(|i| {
                entry(
                    newest - i,
                    What::Modified,
                    By::Host,
                    &format!("f{}", newest - i),
                )
            })
            .collect()
    }

    #[test]
    fn feed_rows_show_kind_who_and_marker_and_report_their_hits() {
        let (s, mut vs) = host_with(feed_ui());
        let (buf, hits) = render_hits(&s, &mut vs, 100, 30);
        let t = text(&buf);
        for want in [
            "modified",
            "merged",
            "added",
            "removed",
            "dir added",
            "burst",
            "refused",
            "old/name.rs → new/name.rs",
            "9/256",
            "docs/a.md",
        ] {
            assert!(t.contains(want), "{want}\n{t}");
        }
        assert!(t.contains('›') && t.contains('·'), "{t}");
        assert!(t.contains("[2Jmain.rs"), "{t}");
        assert_eq!(hits.ids, [9, 8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(hits.row_at(hits.rows.x, hits.rows.y), Some(9));
        assert_eq!(hits.row_at(hits.rows.x + 3, hits.rows.y + 8), Some(1));
        assert_eq!(hits.row_at(hits.rows.x, hits.rows.y + 9), None);
        assert_eq!(hits.row_at(hits.rows.right(), hits.rows.y), None);
        assert_eq!(hits.diff, None);
    }

    #[test]
    fn the_fetched_window_is_as_tall_as_the_rows_drawn() {
        let mut f = feed_ui();
        f.set_rows(ring(100, 100), 100, 100, 1);
        let (s, mut vs) = host_with(f);
        for (w, h) in [(100, 30), (80, 24), (60, 12), (120, 50)] {
            let area = Rect::new(0, 0, w, h);
            let (_, hits) = render_hits(&s, &mut vs, w, h);
            assert_eq!(hits.ids.len(), feed_rows(&s, area), "{w}x{h}");
            assert!(!hits.ids.is_empty(), "{w}x{h}");
        }
        assert_eq!(feed_rows(&s, Rect::new(0, 0, 10, 4)), 0);
    }

    #[test]
    fn the_selected_row_is_highlighted_and_the_title_says_paused() {
        let mut f = feed_ui();
        f.select(3);
        f.focus = Focus::Activity;
        let (s, mut vs) = host_with(f);
        let (buf, hits) = render_hits(&s, &mut vs, 100, 30);
        let i = hits.ids.iter().position(|&id| id == 3).unwrap();
        let y = hits.rows.y + i as u16;
        let bg = vs.theme.sel.bg.expect("rich themes tint the selection");
        assert_eq!(buf[(hits.rows.x + 2, y)].bg, bg);
        assert_ne!(buf[(hits.rows.x + 2, y - 1)].bg, bg);
        assert!(text(&buf).contains("paused"));
        assert!(text(&buf).contains("enter diff"));
    }

    #[test]
    fn with_the_feed_off_notices_are_listed_and_nothing_is_clickable() {
        let mut vs = ViewState::new(Depth::True, Instant::now());
        let s = snaps()[1].clone();
        let (buf, hits) = render_hits(&s, &mut vs, 100, 30);
        assert!(text(&buf).contains("refused"));
        assert!(!text(&buf).contains("shift-drag"));
        assert_eq!(hits, Hits::default());
    }

    #[test]
    fn an_empty_feed_keeps_the_empty_state_text() {
        let f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        let (s, mut vs) = host_with(f);
        let t = text(&render(&s, &mut vs, 100, 30));
        assert!(t.contains("no activity yet"), "{t}");
        assert!(
            t.contains("pairing is disabled"),
            "hints keep their rows\n{t}"
        );
    }

    #[test]
    fn the_diff_scene_shows_prefixes_range_and_keys() {
        let mut f = feed_ui();
        open_diff(&mut f, DiffBody::Ready(sample_diff()));
        let (s, mut vs) = host_with(f);
        assert_eq!(
            scene(&s, &vs, Rect::new(0, 0, 80, 24)),
            Scene::Diff,
            "an open diff replaces the host scene"
        );
        let (buf, hits) = render_hits(&s, &mut vs, 80, 24);
        let t = text(&buf);
        for want in [
            "src/main.rs",
            "working tree vs git HEAD",
            "+2",
            "-1",
            "@@ -1,3 +1,4 @@",
            "+    new();",
            "-    old();",
            "diff cut at 2000 lines",
            "1-7/7",
            "esc close",
            "shift-drag to select text",
        ] {
            assert!(t.contains(want), "{want}\n{t}");
        }
        assert!(hits.diff.is_some());
        assert!(hits.ids.is_empty());
    }

    #[test]
    fn a_scrolled_diff_starts_at_its_offset() {
        let mut f = feed_ui();
        open_diff(&mut f, DiffBody::Ready(sample_diff()));
        if let Some(d) = &mut f.diff {
            d.scroll = 2;
        }
        let (s, mut vs) = host_with(f);
        let t = text(&render(&s, &mut vs, 60, 9));
        assert!(t.contains("-    old();") && t.contains("3-7/7"), "{t}");
        assert!(!t.contains("fn main()"), "{t}");
    }

    #[test]
    fn loading_and_unavailable_diffs_say_why() {
        let mut f = feed_ui();
        open_diff(&mut f, DiffBody::Loading);
        let (s, mut vs) = host_with(f);
        let t = text(&render(&s, &mut vs, 80, 24));
        assert!(t.contains("fetching... (esc to cancel)"), "{t}");
        assert!(t.contains("esc close"), "{t}");

        let mut f = feed_ui();
        open_diff(&mut f, DiffBody::Ready(binary_diff()));
        let (s, mut vs) = host_with(f);
        let t = text(&render(&s, &mut vs, 80, 24));
        for want in [
            "no diff: binary file",
            "old 1.2 MiB, new 1.3 MiB",
            "0101..01 -> 0909..09",
            "this change",
        ] {
            assert!(t.contains(want), "{want}\n{t}");
        }
        assert!(
            !t.contains("+0"),
            "no counts for a diff that is not shown\n{t}"
        );
    }

    #[test]
    fn a_pairing_request_takes_the_screen_from_an_open_diff() {
        let mut f = feed_ui();
        open_diff(&mut f, DiffBody::Ready(sample_diff()));
        let (mut s, vs) = host_with(f);
        s.pairing = Some(PairPrompt {
            peer: 2,
            name: Name::new("g").unwrap(),
            sas: Some(*b"AB3D7FGH"),
            expires_ms: 0,
            relay: None,
        });
        assert_eq!(scene(&s, &vs, Rect::new(0, 0, 80, 24)), Scene::HostPair(2));
        assert!(!feed_live(&s, &vs));
    }

    #[test]
    fn selecting_pins_the_view_so_arrivals_do_not_push_the_row_away() {
        let mut f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        f.set_rows(ring(30, 10), 30, 10, 1);
        f.select(25);
        assert_eq!(f.view, Some(21), "the oldest visible row is the pin");
        assert!(!f.follow);
        f.set_rows(ring(30, 10), 30, 10, 2);
        assert!(!f.needs(10, 2));
        assert!(f.needs(10, 3));
        assert!(f.needs(9, 2));
    }

    #[test]
    fn stepping_past_the_visible_rows_scrolls_and_stepping_back_does_not() {
        let mut f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        f.set_rows(ring(30, 10), 30, 10, 1);
        f.step(true, 1);
        assert_eq!(f.anchor, Some(30), "the first step takes the top row");
        f.step(true, 9);
        assert_eq!((f.anchor, f.view), (Some(21), Some(21)));
        f.step(true, 1);
        assert_eq!(
            (f.anchor, f.view),
            (Some(20), Some(20)),
            "bottom row scrolls the list"
        );
        f.set_rows(ring(29, 10), 30, 10, 2);
        f.step(false, 1);
        assert_eq!(
            (f.anchor, f.view),
            (Some(21), Some(20)),
            "moving up stays in view"
        );
    }

    #[test]
    fn an_anchor_that_left_the_ring_is_pulled_back_to_the_nearest_row() {
        let mut f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        f.set_rows(ring(30, 10), 10, 10, 1);
        f.anchor = Some(5);
        f.set_rows(ring(31, 10), 10, 10, 2);
        assert_eq!(f.anchor, Some(22), "evicted: the oldest row");
        f.anchor = Some(99);
        f.set_rows(ring(31, 10), 10, 10, 3);
        assert_eq!(f.anchor, Some(31), "unknown newer: the newest row");
    }

    #[test]
    fn scrolling_back_pauses_and_scrolling_forward_past_the_newest_follows_again() {
        let mut f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        f.set_rows(ring(100, 10), 100, 10, 1);
        f.scroll(true, 3);
        assert_eq!((f.view, f.follow), (Some(88), false));
        f.set_rows(ring(97, 10), 100, 10, 2);
        f.scroll(false, 50);
        f.set_rows(ring(100, 10), 100, 10, 3);
        assert_eq!((f.view, f.follow), (None, true));
    }

    #[test]
    fn a_short_list_cannot_be_scrolled() {
        let mut f = FeedUi {
            on: true,
            ..FeedUi::default()
        };
        f.set_rows(ring(5, 5), 5, 10, 1);
        f.scroll(true, 3);
        assert_eq!((f.view, f.follow), (None, true));
    }

    #[test]
    fn a_diff_result_counts_only_for_the_request_still_open() {
        let mut f = feed_ui();
        f.select(2);
        assert!(f.open().is_some());
        let first = f.req;
        assert!(f.close_diff());
        f.select(3);
        assert!(f.open().is_some());
        assert_ne!(f.req, first);
        assert!(!f.finish(first, sample_diff()), "superseded");
        assert!(matches!(f.diff.as_ref().unwrap().body, DiffBody::Loading));
        assert!(f.finish(f.req, sample_diff()));
        assert!(matches!(f.diff.as_ref().unwrap().body, DiffBody::Ready(_)));
        assert!(
            !f.finish(f.req, binary_diff()),
            "only the first answer counts"
        );
        f.close_diff();
        assert!(!f.finish(f.req, sample_diff()), "closed");
    }

    #[test]
    fn diff_scrolling_stays_inside_the_diff() {
        let mut f = feed_ui();
        open_diff(&mut f, DiffBody::Ready(sample_diff()));
        f.hits.diff = Some(Rect::new(0, 0, 40, 3));
        f.scroll_diff(true, 1);
        assert_eq!(f.diff.as_ref().unwrap().scroll, 1);
        f.scroll_diff(true, usize::MAX);
        assert_eq!(f.diff.as_ref().unwrap().scroll, 4, "7 rows, 3 visible");
        f.scroll_diff(false, 100);
        assert_eq!(f.diff.as_ref().unwrap().scroll, 0);
    }
}
