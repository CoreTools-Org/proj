use crate::{
    proto::{Notice, NoticeKind},
    settings::Motion,
    tui::{
        ConnState, GitUi, PeerPath, UiSnapshot, Via,
        anim::{Hist, SAMPLE},
        app::{
            input::{Out, TextInput},
            nav::ListNav,
        },
        ds::{
            Col, GUTTER, INSET, KvRow, TableView, Txt, col_layout, empty, fit, gauge2, glyphs,
            list_edges, put, rows_table, spark, str_width, table,
        },
        feed::{By, Entry, What},
        theme::Theme,
        view::{self, clean, fmt_bytes, fmt_count, fmt_rate, fmt_rtt, fmt_utc},
    },
};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::Style,
};
use std::{collections::VecDeque, time::Instant};

pub const EVENTS_MAX: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lvl {
    Info,
    Warn,
    Err,
}

impl Lvl {
    pub fn word(self) -> &'static str {
        match self {
            Lvl::Info => "info",
            Lvl::Warn => "warn",
            Lvl::Err => "error",
        }
    }

    fn style(self, t: &Theme) -> Style {
        match self {
            Lvl::Info => t.dim,
            Lvl::Warn => t.warn,
            Lvl::Err => t.err,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub ts_ms: u64,
    pub lvl: Lvl,
    // who it is about: a peer, or the project for session-wide events
    pub src: String,
    // the verb a ledger shows in its own column
    pub kind: &'static str,
    pub text: String,
    // assigned on push, never reused
    pub seq: u64,
}

impl Event {
    // the text without a leading repeat of the kind, for a column that already shows it
    pub fn detail(&self) -> &str {
        match self.text.strip_prefix(self.kind) {
            Some(rest) if rest.starts_with(' ') => rest.trim_start(),
            _ => &self.text,
        }
    }

    // one line for a place without a kind column
    fn sentence(&self) -> String {
        if matches!(self.kind, "peer" | "session") || self.text.starts_with(self.kind) {
            self.text.clone()
        } else {
            format!("{} {}", self.kind, self.text)
        }
    }
}

// one connection as the telemetry remembers it between snapshots
#[derive(Clone, Debug)]
pub struct Line {
    pub id: u64,
    pub fpr: [u8; 8],
    pub name: String,
    pub rtt: Hist,
    rtt_at: Option<Instant>,
    state: ConnState,
    pub via: Option<Via>,
    pub switches: u32,
    // when and why the carrier last changed
    pub switched: Option<(u64, String)>,
}

// the session counters a metric strip shows, in this order
pub const METRICS: [&str; 7] = [
    "files", "sent", "received", "fetches", "commits", "merged", "refused",
];

// the counters sampled once a second: files as a level, every other counter as what it grew by since the last sample
#[derive(Default)]
pub struct Metrics {
    pub hist: [Hist; 7],
    last: Option<[u64; 7]>,
    at: Option<Instant>,
}

impl Metrics {
    pub fn values(s: &UiSnapshot) -> [u64; 7] {
        let st = &s.stats;
        [
            st.files, st.tx, st.rx, st.fetches, st.commits, st.merged, st.refused,
        ]
    }

    fn observe(&mut self, s: &UiSnapshot, now: Instant) {
        if self
            .at
            .is_some_and(|t| now.saturating_duration_since(t) < SAMPLE)
        {
            return;
        }
        let v = Self::values(s);
        for (i, h) in self.hist.iter_mut().enumerate() {
            match self.last {
                _ if i == 0 => h.push(v[0] as f32),
                Some(prev) => h.push(v[i].saturating_sub(prev[i]) as f32),
                None => {}
            }
        }
        self.last = Some(v);
        self.at = Some(now);
    }
}

#[derive(Default)]
pub struct Telemetry {
    pub lines: Vec<Line>,
    pub events: VecDeque<Event>,
    pub rates: view::Rates,
    pub metrics: Metrics,
    last_notice: Option<(u64, Notice)>,
    git: Option<GitUi>,
    claim: Option<Option<String>>,
    hints: Vec<&'static str>,
    started: bool,
    // bumped whenever an event is added, so a log can follow without diffing
    pub version: u64,
}

fn switch_why(from: Option<Via>, to: Option<Via>, p: &PeerPath) -> &'static str {
    match (from, to) {
        (_, Some(Via::Direct)) => "direct path up",
        (Some(Via::Direct), Some(_)) if !p.direct_up => "direct path lost",
        (Some(Via::Direct), Some(_)) => "direct path idle",
        (None, Some(_)) => "carrier up",
        (Some(_), None) => "no carrier, reconnecting",
        _ => "carrier changed",
    }
}

fn notice_lvl(k: NoticeKind) -> Lvl {
    match k {
        NoticeKind::Refused => Lvl::Err,
        NoticeKind::Discarded | NoticeKind::GitClaimed => Lvl::Warn,
        _ => Lvl::Info,
    }
}

pub fn state_word(st: &ConnState) -> &'static str {
    match st {
        ConnState::Waiting | ConnState::Discovering | ConnState::Handshaking => "connecting",
        ConnState::Pairing { .. } => "pairing",
        ConnState::Syncing { .. } => "syncing",
        ConnState::Live => "live",
        ConnState::Disconnected { .. } => "offline",
    }
}

impl Telemetry {
    fn push(&mut self, ts_ms: u64, lvl: Lvl, src: &str, kind: &'static str, text: String) {
        while self.events.len() >= EVENTS_MAX {
            self.events.pop_front();
        }
        self.version += 1;
        self.events.push_back(Event {
            ts_ms,
            lvl,
            src: clean(src, 40),
            kind,
            text,
            seq: self.version,
        });
    }

    // folds one snapshot in: samples, then turns every change since the last snapshot into an event
    pub fn observe(&mut self, s: &UiSnapshot, now: Instant, wall_ms: u64) {
        self.rates.observe(s, now);
        self.metrics.observe(s, now);
        let project = s
            .project
            .as_ref()
            .map_or_else(|| "session".to_owned(), |p| clean(p.as_str(), 40));
        if !self.started {
            self.started = true;
            let what = match s.role {
                crate::proto::hs::Role::Host => "hosting",
                crate::proto::hs::Role::Guest | crate::proto::hs::Role::Peer => "joined",
            };
            let via = s
                .host_addr
                .as_deref()
                .map(|a| format!(" via {}", clean(a, 60)))
                .unwrap_or_default();
            self.push(
                wall_ms,
                Lvl::Info,
                &project,
                "session",
                format!("{what} {project}{via}"),
            );
        }
        self.peers(s, now, wall_ms);
        self.notices(s, &project);
        self.claims(s, wall_ms, &project);
        for h in &s.hints {
            if !self.hints.contains(h) {
                self.push(wall_ms, Lvl::Warn, &project, "hint", (*h).to_owned());
            }
        }
        self.hints.clone_from(&s.hints);
    }

    fn peers(&mut self, s: &UiSnapshot, now: Instant, wall_ms: u64) {
        let gone: Vec<String> = self
            .lines
            .iter()
            .filter(|l| !s.peers.iter().any(|p| p.id == l.id))
            .map(|l| l.name.clone())
            .collect();
        for name in &gone {
            self.push(wall_ms, Lvl::Info, name, "peer", "left".into());
        }
        self.lines.retain(|l| s.peers.iter().any(|p| p.id == l.id));
        for p in &s.peers {
            let name = clean(p.name.as_str(), 40);
            let path = s.path_of(&p.fpr).copied();
            let i = match self.lines.iter().position(|l| l.id == p.id) {
                Some(i) => i,
                None => {
                    self.push(
                        wall_ms,
                        Lvl::Info,
                        &name,
                        "peer",
                        format!("connected, {}", state_word(&p.state)),
                    );
                    self.lines.push(Line {
                        id: p.id,
                        fpr: p.fpr,
                        name: name.clone(),
                        rtt: Hist::default(),
                        rtt_at: None,
                        state: p.state.clone(),
                        via: path.and_then(|x| x.via),
                        switches: 0,
                        switched: None,
                    });
                    self.lines.len() - 1
                }
            };
            let old = std::mem::replace(&mut self.lines[i].state, p.state.clone());
            if std::mem::discriminant(&old) != std::mem::discriminant(&p.state) {
                let (lvl, kind, text) = match &p.state {
                    ConnState::Disconnected { reason, .. } => (
                        Lvl::Warn,
                        "peer",
                        format!(
                            "disconnected{}",
                            reason
                                .as_deref()
                                .map(|r| format!(": {}", clean(r, 80)))
                                .unwrap_or_default()
                        ),
                    ),
                    ConnState::Pairing { sas } => (
                        Lvl::Warn,
                        "pairing",
                        format!(
                            "asks to pair; verify {} on both screens",
                            view::sas_text(sas)
                        ),
                    ),
                    st => (Lvl::Info, "peer", state_word(st).to_owned()),
                };
                self.push(wall_ms, lvl, &name, kind, text);
            }
            if let Some(pp) = path {
                let from = self.lines[i].via;
                if from != pp.via {
                    let why = switch_why(from, pp.via, &pp);
                    let word = |v: Option<Via>| v.map_or("none", Via::word);
                    let lvl = if pp.via.is_none() {
                        Lvl::Warn
                    } else {
                        Lvl::Info
                    };
                    self.push(
                        wall_ms,
                        lvl,
                        &name,
                        "path",
                        format!("path {} → {} ({why})", word(from), word(pp.via)),
                    );
                    let l = &mut self.lines[i];
                    l.via = pp.via;
                    l.switches += 1;
                    l.switched = Some((wall_ms, why.to_owned()));
                }
            }
            let l = &mut self.lines[i];
            if p.rtt_us > 0
                && l.rtt_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= SAMPLE)
            {
                l.rtt.push(p.rtt_us as f32);
                l.rtt_at = Some(now);
            }
        }
    }

    fn notices(&mut self, s: &UiSnapshot, project: &str) {
        let start = match &self.last_notice {
            Some(last) => s
                .notices
                .iter()
                .rposition(|n| n == last)
                .map_or(0, |i| i + 1),
            None => 0,
        };
        let fresh: Vec<(u64, Notice)> = s.notices.iter().skip(start).cloned().collect();
        for (ts, n) in fresh {
            let path = if n.path.is_root() {
                "/".to_owned()
            } else {
                clean(n.path.as_str(), 200)
            };
            self.push(
                ts,
                notice_lvl(n.kind),
                project,
                view::notice_word(n.kind),
                path,
            );
            self.last_notice = Some((ts, n));
        }
    }

    fn claims(&mut self, s: &UiSnapshot, wall_ms: u64, project: &str) {
        if self.git.as_ref() != Some(&s.git) {
            if self.git.is_some() || s.git != GitUi::Off {
                let text = match &s.git {
                    GitUi::Off => "git claim off".to_owned(),
                    GitUi::Free => "git claim free".to_owned(),
                    GitUi::Held => "git claim held by this session".to_owned(),
                    GitUi::Busy(who) => format!("git claim held by {}", clean(who, 40)),
                };
                self.push(wall_ms, Lvl::Info, project, "claim", text);
            }
            self.git = Some(s.git.clone());
        }
        if self.claim.as_ref() != Some(&s.claim_by) {
            if let Some(prev) = &self.claim
                && prev != &s.claim_by
            {
                let (who, text) = match &s.claim_by {
                    Some(who) => (
                        clean(who, 40),
                        format!("git claim taken by {}", clean(who, 40)),
                    ),
                    None => (project.to_owned(), "git claim released".to_owned()),
                };
                self.push(wall_ms, Lvl::Info, &who, "claim", text);
            }
            self.claim = Some(s.claim_by.clone());
        }
    }

    pub fn line(&self, id: u64) -> Option<&Line> {
        self.lines.iter().find(|l| l.id == id)
    }

    pub fn due(&self) -> Option<Instant> {
        self.rates.due()
    }
}

// ---- the network sections ----

pub fn upgrade_word(p: &PeerPath) -> (&'static str, bool) {
    match (p.upgradable, p.via, p.relay_up, p.direct_up) {
        (false, ..) => ("not offered", false),
        (true, Some(Via::Direct), ..) => ("upgraded", true),
        (true, _, _, true) => ("direct up, idle", true),
        (true, _, true, false) => ("probing", false),
        _ => ("waiting for a carrier", false),
    }
}

// rows the connections table needs: a header and one per peer, or an empty state
pub fn connections_height(s: &UiSnapshot) -> u16 {
    if s.peers.is_empty() {
        2
    } else {
        s.peers.len() as u16 + 1
    }
}

// one row per connection: state, carrier, latency now and over time, throughput now and over time, queue
pub fn draw_connections(
    buf: &mut Buffer,
    r: Rect,
    s: &UiSnapshot,
    tel: &Telemetry,
    nav: Option<(&ListNav, bool)>,
    now: Instant,
    t: &Theme,
) -> usize {
    if s.peers.is_empty() {
        let (a, b) = match s.role {
            crate::proto::hs::Role::Host => (
                "No guests connected",
                "guests show here with their path, latency and traffic",
            ),
            crate::proto::hs::Role::Guest | crate::proto::hs::Role::Peer => (
                "Not connected to a host yet",
                "the host connection shows here once it is up",
            ),
        };
        empty(buf, r, a, b, t);
        return 0;
    }
    let cols = [
        Col::flex("PEER", 8),
        Col::fixed("STATE", 10, 0),
        Col::fixed("PATH", 6, 1),
        Col::fixed("RTT", 8, 1).right(),
        Col::fixed("LATENCY", 14, 4),
        Col::fixed("RATE", 10, 2).right(),
        Col::fixed("TRAFFIC", 14, 5),
        Col::fixed("QUEUE", 5, 3).right(),
    ];
    let rows: Vec<Vec<Txt>> = s
        .peers
        .iter()
        .map(|p| {
            let (via, vst) = view::path_word(s.path_of(&p.fpr), t);
            let (tx, rx) = tel.rates.peer(p.id);
            let q = s.io.iter().find(|x| x.id == p.id).map_or(0, |x| x.pending);
            let st = match &p.state {
                ConnState::Live => t.ok,
                ConnState::Disconnected { .. } => t.err,
                ConnState::Pairing { .. } => t.warn,
                _ => t.info,
            };
            vec![
                Txt::new(clean(p.name.as_str(), 40), t.text),
                Txt::new(state_word(&p.state), st),
                Txt::new(via, vst),
                Txt::new(fmt_rtt(p.rtt_us), t.text),
                Txt::new("", t.text),
                Txt::new(
                    fmt_rate(tx + rx),
                    if tx + rx > 0.0 { t.text } else { t.faint },
                ),
                Txt::new("", t.text),
                Txt::new(
                    fmt_count(u64::from(q)),
                    if q > 0 { t.warn } else { t.faint },
                ),
            ]
        })
        .collect();
    let (top, bar, focused) = match nav {
        Some((n, f)) => (n.top_at(now), Some(n.bar(now)), f),
        None => (0, None, false),
    };
    let shown = table(
        buf,
        r,
        &cols,
        &rows,
        TableView {
            top,
            bar_row: bar,
            focused,
        },
        t,
    );
    for &(i, x, w) in &col_layout(&cols, r.width) {
        if !matches!(i, 4 | 6) || w < 3 {
            continue;
        }
        for k in 0..shown {
            let p = &s.peers[top + k];
            let cell = Rect::new(r.x + x, r.y + 1 + k as u16, w, 1);
            match (i, tel.line(p.id)) {
                (4, Some(l)) => spark(
                    buf,
                    cell,
                    &l.rtt,
                    l.rtt.max(),
                    t,
                    Some(crate::tui::theme::INFO),
                ),
                (6, _) => match tel.rates.flow(p.id) {
                    Some(f) => spark(buf, cell, &f.sum, f.sum.max(), t, None),
                    None => spark(buf, cell, &Hist::default(), 0.0, t, None),
                },
                _ => spark(buf, cell, &Hist::default(), 0.0, t, None),
            }
        }
    }
    let sel = nav.map(|(n, _)| n.sel);
    list_edges(
        buf,
        Rect::new(r.x, r.y + 1, r.width, r.height.saturating_sub(1)),
        top,
        shown,
        rows.len(),
        sel,
        t,
    );
    shown
}

pub fn paths_height(s: &UiSnapshot) -> u16 {
    if s.paths.is_empty() {
        2
    } else {
        s.paths.len() as u16 + 1
    }
}

// per connection: the carrier, both carriers' state, the direct upgrade, and the last switch with its reason
pub fn draw_paths(buf: &mut Buffer, r: Rect, s: &UiSnapshot, tel: &Telemetry, t: &Theme) {
    if s.paths.is_empty() {
        let hint = if s.host_addr.is_some() || s.listen.is_some() {
            "this session runs on the local network: one direct tcp connection"
        } else {
            ""
        };
        empty(buf, r, "Direct on the local network", hint, t);
        return;
    }
    let g = glyphs(t);
    let rows: Vec<Vec<Txt>> = s
        .paths
        .iter()
        .map(|p| {
            let who = match p.peer {
                Some(f) => s.peers.iter().find(|x| x.fpr == f).map_or_else(
                    || view::fpr_text(&f)[..8].to_owned(),
                    |x| clean(x.name.as_str(), 40),
                ),
                None => s
                    .peers
                    .first()
                    .map_or_else(|| "host".to_owned(), |x| clean(x.name.as_str(), 40)),
            };
            let line = match p.peer {
                Some(f) => tel.lines.iter().find(|l| l.fpr == f),
                None => tel.lines.first(),
            };
            let (via, vst) = view::path_word(Some(p), t);
            let (up, good) = upgrade_word(p);
            let last = line.and_then(|l| l.switched.as_ref()).map_or_else(
                || "-".to_owned(),
                |(ts, why)| format!("{} {why}", fmt_utc(*ts)),
            );
            vec![
                Txt::new(who, t.text),
                Txt::new(via, vst),
                Txt::new(
                    if p.relay_up { g.on } else { g.off },
                    if p.relay_up { t.ok } else { t.faint },
                ),
                Txt::new(
                    if p.direct_up { g.on } else { g.off },
                    if p.direct_up { t.ok } else { t.faint },
                ),
                Txt::new(up, if good { t.ok } else { t.dim }),
                Txt::new(line.map_or(0, |l| l.switches).to_string(), t.dim),
                Txt::new(last, t.dim),
            ]
        })
        .collect();
    let cols = [
        Col::flex("PEER", 8),
        Col::fixed("CARRIER", 7, 0),
        Col::fixed("RELAY", 5, 2),
        Col::fixed("DIRECT", 6, 2),
        Col::fixed("UPGRADE", 15, 1),
        Col::fixed("SWITCHES", 8, 4).right(),
        Col::fixed("LAST SWITCH", 30, 3),
    ];
    table(
        buf,
        r,
        &cols,
        &rows,
        TableView {
            top: 0,
            bar_row: None,
            focused: false,
        },
        t,
    );
}

// `label  value` rows in two columns when there is room
fn facts(buf: &mut Buffer, r: Rect, items: &[(&str, String, Style)], t: &Theme) {
    if r.height == 0 || items.is_empty() {
        return;
    }
    let two = r.width >= 64 && items.len() > usize::from(r.height);
    let per = if two {
        items.len().div_ceil(2)
    } else {
        items.len()
    };
    let colw = if two { (r.width - 3) / 2 } else { r.width };
    let lw = items
        .iter()
        .map(|(k, _, _)| str_width(k))
        .max()
        .unwrap_or(0)
        .min(18);
    for (i, (k, v, st)) in items.iter().enumerate() {
        let (c, row) = (i / per.max(1), i % per.max(1));
        if row >= usize::from(r.height) {
            continue;
        }
        let x = r.x + c as u16 * (colw + 3);
        crate::tui::widgets::kv(
            buf,
            x,
            r.y + row as u16,
            x + colw,
            KvRow {
                label: k,
                label_w: lw,
                value: v,
                style: *st,
            },
            t,
        );
    }
}

pub fn queue_items(s: &UiSnapshot, t: &Theme) -> Vec<(&'static str, String, Style)> {
    let pending: u64 = s.io.iter().map(|p| u64::from(p.pending)).sum();
    let busiest =
        s.io.iter()
            .max_by_key(|p| p.pending)
            .filter(|p| p.pending > 0)
            .and_then(|p| s.peers.iter().find(|x| x.id == p.id))
            .map(|p| clean(p.name.as_str(), 24));
    let warn = |n: u64| if n > 0 { t.warn } else { t.text };
    let mut v = vec![(
        "peer queues",
        match busiest {
            Some(b) => format!("{} pending, most on {b}", fmt_count(pending)),
            None => format!("{} pending", fmt_count(pending)),
        },
        warn(pending),
    )];
    v.push((
        "inject backlog",
        format!("{} events", fmt_count(u64::from(s.stats.inject_backlog))),
        warn(u64::from(s.stats.inject_backlog)),
    ));
    if s.role == crate::proto::hs::Role::Host {
        v.push((
            "hashing",
            format!("{} files", fmt_count(u64::from(s.stats.hash_pending))),
            t.text,
        ));
    } else {
        v.push(("fetches", format!("{} in flight", s.guest.inflight), t.text));
        if s.guest.prefetch_total > 0 {
            v.push((
                "prefetch",
                format!(
                    "{} of {}",
                    fmt_count(s.guest.prefetch_done),
                    fmt_count(s.guest.prefetch_total)
                ),
                t.text,
            ));
        }
    }
    v.push(("sent", fmt_bytes(s.stats.tx), t.text));
    v.push(("received", fmt_bytes(s.stats.rx), t.text));
    v
}

pub fn draw_queues(buf: &mut Buffer, r: Rect, s: &UiSnapshot, t: &Theme) {
    facts(buf, r, &queue_items(s, t), t);
}

fn hit_rate(hits: u64, misses: u64) -> String {
    match hits + misses {
        0 => "no reads yet".to_owned(),
        n => format!("{:.0}% hits", hits as f64 * 100.0 / n as f64),
    }
}

pub fn caches_height(s: &UiSnapshot) -> u16 {
    if s.guest.ram_cap > 0 { 5 } else { 2 }
}

// the blob cache and, when on, the memory read tier: fill, bytes and hit rates
pub fn draw_caches(buf: &mut Buffer, r: Rect, s: &UiSnapshot, t: &Theme) {
    let st = &s.stats;
    let g = &s.guest;
    let ratio = |a: u64, b: u64| {
        if b == 0 {
            0.0
        } else {
            (a as f64 / b as f64).clamp(0.0, 1.0)
        }
    };
    let blob = match s.role {
        crate::proto::hs::Role::Guest | crate::proto::hs::Role::Peer => format!(
            "{} of {} · {}",
            fmt_bytes(st.cached_bytes),
            fmt_bytes(st.cache_cap),
            hit_rate(g.hits, g.misses)
        ),
        crate::proto::hs::Role::Host => format!(
            "{} of {}",
            fmt_bytes(st.cached_bytes),
            fmt_bytes(st.cache_cap)
        ),
    };
    gauge2(
        buf,
        Rect::new(r.x, r.y, r.width, 2.min(r.height)),
        "blob cache",
        ratio(st.cached_bytes, st.cache_cap),
        &blob,
        t,
    );
    if g.ram_cap > 0 && r.height >= 5 {
        let ram = format!(
            "{} of {} · {} · {} evicted",
            fmt_bytes(g.ram_bytes),
            fmt_bytes(g.ram_cap),
            hit_rate(g.ram_hits, g.ram_misses),
            fmt_count(g.ram_evictions)
        );
        gauge2(
            buf,
            Rect::new(r.x, r.y + 3, r.width, 2),
            "ram tier",
            ratio(g.ram_bytes, g.ram_cap),
            &ram,
            t,
        );
    }
}

pub fn claim_text(s: &UiSnapshot, t: &Theme) -> (String, Style) {
    if let Some(who) = &s.claim_by {
        return (format!("held by {}", clean(who, 40)), t.warn);
    }
    match &s.git {
        GitUi::Off => ("no claim: commits are made on the host".to_owned(), t.dim),
        GitUi::Free => ("free".to_owned(), t.ok),
        GitUi::Held => ("held by this session · g releases it".to_owned(), t.accent),
        GitUi::Busy(who) => (format!("held by {}", clean(who, 40)), t.warn),
    }
}

// ---- the ledger: session events and file changes in one list ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    // identifies the row across rebuilds, so a paused selection stays on it
    pub key: String,
    pub ts_ms: u64,
    pub lvl: Lvl,
    pub peer: String,
    pub kind: &'static str,
    pub text: String,
    pub extra: String,
    // the file change behind the row, which can open a diff
    pub feed: Option<u64>,
}

// who made a change, by the names the peers strip uses
fn by_name(by: &By, s: &UiSnapshot) -> String {
    match by {
        By::Guest { name, .. } => clean(name.as_str(), 40),
        By::Remote => s
            .peers
            .first()
            .map_or_else(|| "host".to_owned(), |p| clean(p.name.as_str(), 40)),
        By::Host | By::Local => "here".to_owned(),
    }
}

fn feed_row(e: &Entry, s: &UiSnapshot) -> Row {
    let text = match (e.what, &e.from) {
        (What::Burst(n), _) => format!("{} more changes not listed", fmt_count(u64::from(n))),
        (_, Some(from)) => format!(
            "{} → {}",
            clean(from.as_str(), 200),
            clean(e.path.as_str(), 200)
        ),
        _ if e.path.is_root() => "/".to_owned(),
        _ => clean(e.path.as_str(), 200),
    };
    let mut extra = Vec::new();
    if e.what.is_file() && e.size > 0 {
        extra.push(fmt_bytes(e.size));
    }
    if e.merged {
        extra.push("merged".to_owned());
    }
    Row {
        key: format!("f{}", e.id),
        ts_ms: e.ts_ms,
        lvl: Lvl::Info,
        peer: by_name(&e.by, s),
        kind: e.what.word(),
        text,
        extra: extra.join(" · "),
        feed: Some(e.id),
    }
}

// every event and file change, newest first. notices are left out of the feed because the events already carry them
pub fn ledger(tel: &Telemetry, feed: &[Entry], s: &UiSnapshot) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::with_capacity(tel.events.len() + feed.len());
    rows.extend(tel.events.iter().map(|e| Row {
        key: format!("t{}", e.seq),
        ts_ms: e.ts_ms,
        lvl: e.lvl,
        peer: e.src.clone(),
        kind: e.kind,
        text: e.detail().to_owned(),
        extra: String::new(),
        feed: None,
    }));
    let mut changes: Vec<&Entry> = feed
        .iter()
        .filter(|e| !matches!(e.what, What::Notice(_)))
        .collect();
    changes.sort_by_key(|e| e.id);
    rows.extend(changes.into_iter().map(|e| feed_row(e, s)));
    // later arrivals first among equal times, then newest first; the sort is stable
    rows.reverse();
    rows.sort_by_key(|r| std::cmp::Reverse(r.ts_ms));
    rows
}

// ---- the ledger view ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogOut {
    Ignored,
    Handled,
}

// the typing cursor and the clickable parts of the filter bar
pub type BarDraw = (Option<(u16, u16)>, Vec<(Rect, BarHit)>);

// what a click on the filter bar lands on
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarHit {
    Search,
    Level(Option<Lvl>),
    Peer,
    Follow,
}

const LEVELS: [(&str, Option<Lvl>); 4] = [
    ("all", None),
    ("info", Some(Lvl::Info)),
    ("warn", Some(Lvl::Warn)),
    ("error", Some(Lvl::Err)),
];
const FIELD_W: u16 = 24;
const FIELD_MIN: u16 = 10;

pub struct LogView {
    pub level: Option<Lvl>,
    pub peer: Option<String>,
    pub query: TextInput,
    pub searching: bool,
    // the newest row stays selected at the top while following
    pub follow: bool,
    pub nav: ListNav,
    rows: usize,
    seen: Option<u64>,
}

fn keys_of(rows: &[Row], vis: &[usize]) -> Vec<String> {
    vis.iter().map(|&i| rows[i].key.clone()).collect()
}

impl LogView {
    pub fn new(now: Instant) -> Self {
        Self {
            level: None,
            peer: None,
            query: TextInput::single(),
            searching: false,
            follow: true,
            nav: ListNav::new(now),
            rows: 8,
            seen: None,
        }
    }

    fn matches(&self, r: &Row, q: &str) -> bool {
        self.level.is_none_or(|l| r.lvl == l)
            && self.peer.as_ref().is_none_or(|p| &r.peer == p)
            && (q.is_empty()
                || [r.peer.as_str(), r.kind, r.text.as_str(), r.extra.as_str()]
                    .iter()
                    .any(|f| f.to_lowercase().contains(q)))
    }

    // indices into `rows` of what the filters let through, newest first
    pub fn visible(&self, rows: &[Row]) -> Vec<usize> {
        let q = self.query.text().trim().to_lowercase();
        (0..rows.len())
            .filter(|&i| self.matches(&rows[i], &q))
            .collect()
    }

    pub fn selected<'a>(&self, rows: &'a [Row]) -> Option<&'a Row> {
        self.visible(rows).get(self.nav.sel).map(|&i| &rows[i])
    }

    pub fn filtered(&self) -> bool {
        self.level.is_some() || self.peer.is_some() || !self.query.is_empty()
    }

    // once per change of the rows: following keeps the newest selected, paused keeps the same row selected
    pub fn sync(&mut self, rows: &[Row], ver: u64, now: Instant, motion: Motion) {
        if self.seen == Some(ver) {
            return;
        }
        self.seen = Some(ver);
        self.refit(rows, now, motion);
    }

    fn refit(&mut self, rows: &[Row], now: Instant, motion: Motion) {
        let vis = self.visible(rows);
        let h = self.rows.max(1);
        if self.follow {
            self.nav.set(0, vis.len(), h, now, motion);
            self.nav.remember(&keys_of(rows, &vis));
        } else {
            self.nav.restore(&keys_of(rows, &vis), h, now, motion);
        }
    }

    fn moved(&mut self, rows: &[Row], vis: &[usize]) {
        self.nav.remember(&keys_of(rows, vis));
        self.follow = self.nav.sel == 0 && self.nav.top == 0;
    }

    pub fn set_level(&mut self, l: Option<Lvl>, rows: &[Row], now: Instant, motion: Motion) {
        self.level = l;
        self.refit(rows, now, motion);
    }

    pub fn set_peer(&mut self, p: Option<String>, rows: &[Row], now: Instant, motion: Motion) {
        self.peer = p;
        self.refit(rows, now, motion);
    }

    fn cycle_level(&mut self) {
        let i = LEVELS
            .iter()
            .position(|(_, l)| *l == self.level)
            .unwrap_or(0);
        self.level = LEVELS[(i + 1) % LEVELS.len()].1;
    }

    // all, then every peer the ledger names, in order
    pub fn cycle_peer(&mut self, rows: &[Row], now: Instant, motion: Motion) {
        let mut peers: Vec<&str> = rows.iter().map(|r| r.peer.as_str()).collect();
        peers.sort_unstable();
        peers.dedup();
        let next = match &self.peer {
            None => peers.first().map(|p| (*p).to_owned()),
            Some(cur) => peers
                .iter()
                .position(|p| p == cur)
                .and_then(|i| peers.get(i + 1))
                .map(|p| (*p).to_owned()),
        };
        self.set_peer(next, rows, now, motion);
    }

    pub fn toggle_follow(&mut self, rows: &[Row], now: Instant, motion: Motion) {
        self.follow = !self.follow;
        if self.follow {
            self.refit(rows, now, motion);
        }
    }

    pub fn captures_text(&self) -> bool {
        self.searching
    }

    pub fn paste(&mut self, text: &str, rows: &[Row], now: Instant, motion: Motion) -> bool {
        let changed = self.query.paste(text) == Out::Changed;
        if changed {
            self.refit(rows, now, motion);
        }
        changed
    }

    pub fn key(&mut self, k: KeyEvent, rows: &[Row], now: Instant, motion: Motion) -> LogOut {
        if k.kind == KeyEventKind::Release {
            return LogOut::Ignored;
        }
        if self.searching {
            match self.query.key(k) {
                Out::Submit => self.searching = false,
                Out::Cancel => {
                    self.searching = false;
                    self.query.set_text("");
                }
                Out::Changed | Out::Idle => {}
            }
            self.refit(rows, now, motion);
            return LogOut::Handled;
        }
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return LogOut::Ignored;
        }
        let vis = self.visible(rows);
        let (n, h) = (vis.len(), self.rows.max(1));
        match k.code {
            KeyCode::Char('/') => self.searching = true,
            KeyCode::Char('f') => self.toggle_follow(rows, now, motion),
            KeyCode::Char('l') => {
                self.cycle_level();
                self.refit(rows, now, motion);
            }
            KeyCode::Char('p') => self.cycle_peer(rows, now, motion),
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.set_text("");
                self.refit(rows, now, motion);
            }
            KeyCode::Esc if self.level.is_some() || self.peer.is_some() => {
                self.level = None;
                self.peer = None;
                self.refit(rows, now, motion);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.nav.step(-1, n, h, now, motion);
                self.moved(rows, &vis);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.nav.step(1, n, h, now, motion);
                self.moved(rows, &vis);
            }
            KeyCode::PageUp => {
                self.nav.page(false, n, h, now, motion);
                self.moved(rows, &vis);
            }
            KeyCode::PageDown => {
                self.nav.page(true, n, h, now, motion);
                self.moved(rows, &vis);
            }
            KeyCode::Home => {
                self.nav.set(0, n, h, now, motion);
                self.moved(rows, &vis);
            }
            KeyCode::End => {
                self.nav.set(n.saturating_sub(1), n, h, now, motion);
                self.moved(rows, &vis);
            }
            _ => return LogOut::Ignored,
        }
        LogOut::Handled
    }

    pub fn wheel(&mut self, down: bool, rows: &[Row], now: Instant, motion: Motion) {
        let vis = self.visible(rows);
        self.nav.scroll(
            if down { 3 } else { -3 },
            vis.len(),
            self.rows.max(1),
            now,
            motion,
        );
        self.moved(rows, &vis);
    }

    pub fn click(&mut self, index: usize, rows: &[Row], now: Instant, motion: Motion) {
        let vis = self.visible(rows);
        self.nav
            .set(index, vis.len(), self.rows.max(1), now, motion);
        self.moved(rows, &vis);
    }

    pub fn hint_keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.searching {
            return vec![("enter", "keep filter"), ("esc", "clear")];
        }
        vec![
            ("/", "filter"),
            ("l", "level"),
            ("p", "peer"),
            ("f", if self.follow { "pause" } else { "follow" }),
        ]
    }

    pub fn draw_bar(&mut self, buf: &mut Buffer, r: Rect, t: &Theme) -> BarDraw {
        let mut hits = Vec::new();
        if r.height == 0 || r.width <= INSET {
            return (None, hits);
        }
        let (right, y) = (r.right(), r.y);
        let mut x = r.x + INSET;
        let fw = FIELD_W.min((right - x) / 4).max(FIELD_MIN).min(right - x);
        let cursor = if self.searching || !self.query.is_empty() {
            let fx = put(buf, x, y, "/ ", right, t.key);
            self.query.draw(
                buf,
                Rect::new(fx, y, (x + fw).saturating_sub(fx), 1),
                t,
                self.searching,
                "filter events",
            )
        } else {
            put(
                buf,
                x,
                y,
                &fit(t, "/ filter events", usize::from(fw)),
                x + fw,
                t.faint,
            );
            None
        };
        hits.push((Rect::new(x, y, fw, 1), BarHit::Search));
        x += fw + GUTTER;
        for (label, l) in LEVELS {
            if x + str_width(label) as u16 > right {
                break;
            }
            let x0 = x;
            x = put(
                buf,
                x,
                y,
                label,
                right,
                if self.level == l { t.bold } else { t.dim },
            );
            hits.push((Rect::new(x0, y, x - x0, 1), BarHit::Level(l)));
            x += 2;
        }
        x += GUTTER;
        let who = self.peer.as_deref().unwrap_or("all");
        if x + 7 < right {
            let x0 = x;
            x = put(buf, x, y, "peer: ", right, t.dim);
            x = put(
                buf,
                x,
                y,
                &fit(t, who, usize::from(right - x).min(20)),
                right,
                if self.peer.is_some() { t.bold } else { t.text },
            );
            hits.push((Rect::new(x0, y, x - x0, 1), BarHit::Peer));
        }
        let arrow = if t.ascii { "v" } else { "↓" };
        let (long, short, st) = if self.follow {
            (format!("following {arrow} newest"), "following", t.dim)
        } else {
            ("paused · f follows".to_owned(), "paused", t.warn)
        };
        let label = if x + GUTTER + str_width(&long) as u16 <= right {
            long
        } else {
            short.to_owned()
        };
        let lw = str_width(&label) as u16;
        if x + GUTTER + lw <= right {
            put(buf, right - lw, y, &label, right, st);
            hits.push((Rect::new(right - lw, y, lw, 1), BarHit::Follow));
        }
        (cursor.filter(|_| self.searching), hits)
    }

    // `pairing` names the peer whose request can still be answered
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        rows: &[Row],
        pairing: Option<&str>,
        now: Instant,
        focused: bool,
        t: &Theme,
    ) -> (usize, usize) {
        if r.height == 0 {
            return (0, 0);
        }
        self.rows = usize::from(r.height).max(1);
        let vis = self.visible(rows);
        if vis.is_empty() {
            let (a, b) = if rows.is_empty() {
                (
                    "No events yet",
                    "connections, file changes, path switches and refused edits show up here",
                )
            } else {
                (
                    "Nothing matches",
                    "esc clears the filter, l changes the level, p the peer",
                )
            };
            empty(
                buf,
                Rect::new(
                    r.x + INSET.min(r.width),
                    r.y,
                    r.width.saturating_sub(INSET),
                    r.height,
                ),
                a,
                b,
                t,
            );
            return (0, 0);
        }
        let top = self.nav.top_at(now).min(vis.len().saturating_sub(1));
        let end = (top + usize::from(r.height)).min(vis.len());
        let body: Vec<Vec<Txt>> = vis[top..end]
            .iter()
            .map(|&i| {
                let e = &rows[i];
                let extra = if e.kind == "pairing" && pairing == Some(e.peer.as_str()) {
                    "a accept  r reject".to_owned()
                } else {
                    e.extra.clone()
                };
                vec![
                    Txt::new(fmt_utc(e.ts_ms), t.faint),
                    Txt::new(e.lvl.word(), e.lvl.style(t)),
                    Txt::new(e.peer.clone(), t.dim),
                    Txt::new(e.kind, t.text),
                    Txt::new(e.text.clone(), t.text),
                    Txt::new(extra, t.dim),
                ]
            })
            .collect();
        let cols = [
            Col::fixed("TIME", 8, 0),
            Col::fixed("LEVEL", 5, 2),
            Col::fixed("PEER", 12, 1),
            Col::fixed("KIND", 10, 3),
            Col::flex("DETAIL", 12),
            Col::fixed("EXTRA", 18, 4).right(),
        ];
        let bar = self.nav.bar(now) - top as f32;
        let shown = rows_table(
            buf,
            r,
            &cols,
            &body,
            TableView {
                top: 0,
                bar_row: Some(bar),
                focused,
            },
            t,
        );
        list_edges(buf, r, top, shown, vis.len(), Some(self.nav.sel), t);
        (top, shown)
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.nav.moving(now)
    }
}

// the newest events in a few rows, for the overview
pub fn draw_recent(buf: &mut Buffer, r: Rect, tel: &Telemetry, t: &Theme) {
    if tel.events.is_empty() {
        empty(
            buf,
            r,
            "No events yet",
            "connections, path switches and refused edits show up here",
            t,
        );
        return;
    }
    let right = r.right();
    for (i, e) in tel
        .events
        .iter()
        .rev()
        .take(usize::from(r.height))
        .enumerate()
    {
        let y = r.y + i as u16;
        let x = put(buf, r.x, y, &fmt_utc(e.ts_ms), right, t.faint);
        let x = put(
            buf,
            x + 2,
            y,
            &format!("{:<5}", e.lvl.word()),
            right,
            e.lvl.style(t),
        );
        let x = put(buf, x + 2, y, &fit(t, &e.src, 16), right, t.dim);
        put(
            buf,
            x + 2,
            y,
            &fit(t, &e.sentence(), usize::from(right.saturating_sub(x + 2))),
            right,
            t.text,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        proto::{Name, RelPath, hs::Role},
        tui::{PeerView, theme::Depth},
    };
    use std::time::Duration;

    fn peer(id: u64, name: &str, state: ConnState) -> PeerView {
        PeerView {
            id,
            name: Name::new(name).unwrap(),
            fpr: [id as u8; 8],
            state,
            rtt_us: 4000,
        }
    }

    fn path(fpr: Option<[u8; 8]>, via: Option<Via>, direct_up: bool) -> PeerPath {
        PeerPath {
            id: 1,
            peer: fpr,
            via,
            rtt_us: 900,
            relay_up: true,
            direct_up,
            upgradable: true,
            since_ms: 0,
        }
    }

    fn texts(tel: &Telemetry) -> Vec<String> {
        tel.events
            .iter()
            .map(|e| format!("{} {}", e.src, e.text))
            .collect()
    }

    #[test]
    fn changes_between_snapshots_become_time_stamped_events() {
        let t0 = Instant::now();
        let mut tel = Telemetry::default();
        let mut s = UiSnapshot::new(Role::Host);
        s.project = Name::new("site").ok();
        tel.observe(&s, t0, 1_000);
        s.peers
            .push(peer(1, "vm-1", ConnState::Syncing { done: 1, total: 9 }));
        tel.observe(&s, t0, 2_000);
        s.peers[0].state = ConnState::Live;
        tel.observe(&s, t0, 3_000);
        s.peers[0].state = ConnState::Disconnected {
            since_ms: 3_500,
            reason: Some("timed out".into()),
        };
        tel.observe(&s, t0, 4_000);
        s.peers.clear();
        tel.observe(&s, t0, 5_000);
        let all = texts(&tel);
        assert_eq!(
            all,
            [
                "site hosting site",
                "vm-1 connected, syncing",
                "vm-1 live",
                "vm-1 disconnected: timed out",
                "vm-1 left"
            ],
            "{all:?}"
        );
        assert_eq!(tel.events[3].lvl, Lvl::Warn);
        assert_eq!(tel.events[2].ts_ms, 3_000);
        assert_eq!(
            tel.events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            ["session", "peer", "peer", "peer", "peer"]
        );
        assert!(
            tel.events
                .iter()
                .zip(tel.events.iter().skip(1))
                .all(|(a, b)| a.seq < b.seq),
            "every event gets its own rising number"
        );
    }

    #[test]
    fn a_pairing_request_is_a_warning_that_carries_the_code() {
        let t0 = Instant::now();
        let mut tel = Telemetry::default();
        let mut s = UiSnapshot::new(Role::Host);
        s.peers.push(peer(4, "ipad", ConnState::Handshaking));
        tel.observe(&s, t0, 1_000);
        s.peers[0].state = ConnState::Pairing { sas: *b"48219930" };
        tel.observe(&s, t0, 2_000);
        let e = tel.events.back().unwrap();
        assert_eq!(
            (e.lvl, e.kind, e.src.as_str()),
            (Lvl::Warn, "pairing", "ipad")
        );
        assert!(e.text.contains("4821-9930"), "{}", e.text);
    }

    #[test]
    fn a_path_switch_is_marked_with_its_reason_and_counted() {
        let t0 = Instant::now();
        let mut tel = Telemetry::default();
        let mut s = UiSnapshot::new(Role::Guest);
        s.peers.push(peer(1, "host", ConnState::Live));
        s.paths.push(path(None, Some(Via::Relay), false));
        tel.observe(&s, t0, 1_000);
        s.paths[0] = path(None, Some(Via::Direct), true);
        tel.observe(&s, t0, 2_000);
        s.paths[0] = path(None, Some(Via::Relay), false);
        tel.observe(&s, t0, 3_000);
        let all = texts(&tel);
        assert!(
            all.iter()
                .any(|e| e == "host path relay → direct (direct path up)"),
            "{all:?}"
        );
        assert!(
            all.iter()
                .any(|e| e == "host path direct → relay (direct path lost)"),
            "{all:?}"
        );
        let sw = tel.events.iter().find(|e| e.kind == "path").unwrap();
        assert_eq!(
            sw.detail(),
            "relay → direct (direct path up)",
            "the ledger column does not repeat the kind"
        );
        let l = tel.line(1).unwrap();
        assert_eq!(l.switches, 2);
        assert_eq!(l.switched, Some((3_000, "direct path lost".to_owned())));
        assert_eq!(upgrade_word(&s.paths[0]), ("probing", false));
        assert_eq!(
            upgrade_word(&path(None, Some(Via::Direct), true)),
            ("upgraded", true)
        );
    }

    #[test]
    fn notices_are_taken_once_and_claims_and_hints_are_logged() {
        let t0 = Instant::now();
        let mut tel = Telemetry::default();
        let mut s = UiSnapshot::new(Role::Guest);
        s.project = Name::new("site").ok();
        let n = |p: &str| Notice {
            kind: NoticeKind::Refused,
            path: RelPath::new(p).unwrap(),
        };
        s.push_notice(10, n("a.rs"));
        tel.observe(&s, t0, 100);
        tel.observe(&s, t0, 200);
        s.push_notice(20, n("b.rs"));
        s.git = GitUi::Busy("bob".into());
        s.hint("cloud connection lost: retrying");
        tel.observe(&s, t0, 300);
        let all = texts(&tel);
        assert_eq!(
            all.iter().filter(|e| e.ends_with("a.rs")).count(),
            1,
            "{all:?}"
        );
        assert!(all.iter().any(|e| e.ends_with("b.rs")), "{all:?}");
        assert!(
            all.iter().any(|e| e.ends_with("git claim held by bob")),
            "{all:?}"
        );
        assert!(
            all.iter()
                .any(|e| e.ends_with("cloud connection lost: retrying")),
            "{all:?}"
        );
        let refused = tel.events.iter().find(|e| e.text == "a.rs").unwrap();
        assert_eq!(
            (refused.lvl, refused.kind, refused.src.as_str()),
            (Lvl::Err, "refused", "site"),
            "refused edits are errors about the project"
        );
        let before = tel.events.len();
        tel.observe(&s, t0, 400);
        assert_eq!(
            tel.events.len(),
            before,
            "an unchanged snapshot adds nothing"
        );
    }

    #[test]
    fn rtt_is_sampled_once_a_second() {
        let t0 = Instant::now();
        let mut tel = Telemetry::default();
        let mut s = UiSnapshot::new(Role::Host);
        s.peers.push(peer(1, "vm-1", ConnState::Live));
        tel.observe(&s, t0, 0);
        tel.observe(&s, t0 + Duration::from_millis(100), 0);
        assert_eq!(tel.line(1).unwrap().rtt.len(), 1);
        tel.observe(&s, t0 + SAMPLE, 0);
        assert_eq!(tel.line(1).unwrap().rtt.len(), 2);
    }

    #[test]
    fn the_counters_are_sampled_once_a_second_as_levels_and_growth() {
        let t0 = Instant::now();
        let mut tel = Telemetry::default();
        let mut s = UiSnapshot::new(Role::Host);
        s.stats.files = 10;
        s.stats.tx = 1_000;
        tel.observe(&s, t0, 0);
        s.stats.files = 12;
        s.stats.tx = 4_000;
        s.stats.commits = 2;
        tel.observe(&s, t0 + Duration::from_millis(200), 0);
        assert_eq!(
            tel.metrics.hist[0].len(),
            1,
            "inside the second nothing is sampled"
        );
        tel.observe(&s, t0 + SAMPLE, 0);
        let h = &tel.metrics.hist;
        assert_eq!(
            (h[0].last(), h[1].last(), h[4].last()),
            (12.0, 3_000.0, 2.0),
            "files as a level, sent and commits as growth"
        );
        assert_eq!(h[1].len(), 1, "growth needs a previous sample");
        assert_eq!(Metrics::values(&s)[1], 4_000);
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn log_with(n: usize) -> Telemetry {
        let mut tel = Telemetry::default();
        for i in 0..n {
            let lvl = if i % 3 == 0 { Lvl::Warn } else { Lvl::Info };
            let src = if i % 2 == 0 { "vm-1" } else { "vm-2" };
            tel.push(i as u64 * 1000, lvl, src, "peer", format!("event {i}"));
        }
        tel
    }

    fn shown(log: &LogView, rows: &[Row]) -> Vec<String> {
        log.visible(rows)
            .iter()
            .map(|&i| rows[i].text.clone())
            .collect()
    }

    #[test]
    fn the_ledger_merges_file_changes_with_events_newest_first_and_skips_mirrored_notices() {
        let tel = log_with(3);
        let mut s = UiSnapshot::new(Role::Host);
        s.peers.push(peer(1, "linux-box", ConnState::Live));
        let entry = |id: u64, ts: u64, what: What, by: By, p: &str| Entry {
            id,
            ts_ms: ts,
            what,
            by,
            path: RelPath::new(p).unwrap(),
            from: None,
            size: 12_700,
            old: None,
            new: None,
            ver: 0,
            merged: false,
        };
        let mut commit = entry(
            2,
            1_500,
            What::Modified,
            By::Guest {
                id: 1,
                name: Name::new("linux-box").unwrap(),
            },
            "lib/db/schema.ts",
        );
        commit.merged = true;
        let feed = vec![
            entry(
                3,
                2_500,
                What::Notice(NoticeKind::Refused),
                By::Host,
                ".env",
            ),
            commit,
            entry(1, 500, What::Added, By::Host, "src/app/page.tsx"),
        ];
        let rows = ledger(&tel, &feed, &s);
        let got: Vec<(&str, &str, &str)> = rows
            .iter()
            .map(|r| (r.peer.as_str(), r.kind, r.text.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("vm-1", "peer", "event 2"),
                ("linux-box", "modified", "lib/db/schema.ts"),
                ("vm-2", "peer", "event 1"),
                ("here", "added", "src/app/page.tsx"),
                ("vm-1", "peer", "event 0")
            ]
        );
        assert_eq!(rows[1].extra, "12 KiB · merged");
        assert_eq!((rows[1].feed, rows[0].feed), (Some(2), None));
        assert_ne!(rows[0].key, rows[2].key);
    }

    #[test]
    fn the_log_filters_by_level_peer_and_search_and_follows_the_newest_at_the_top() {
        let t0 = Instant::now();
        let s = UiSnapshot::new(Role::Host);
        let mut tel = log_with(30);
        let mut rows = ledger(&tel, &[], &s);
        let mut log = LogView::new(t0);
        assert_eq!(log.visible(&rows).len(), 30);
        log.key(key(KeyCode::Char('l')), &rows, t0, Motion::Off);
        assert_eq!(log.visible(&rows).len(), 20, "info only");
        log.key(key(KeyCode::Char('l')), &rows, t0, Motion::Off);
        assert_eq!(log.visible(&rows).len(), 10, "warnings only");
        log.key(key(KeyCode::Char('l')), &rows, t0, Motion::Off);
        assert!(log.visible(&rows).is_empty(), "no errors");
        log.key(key(KeyCode::Char('l')), &rows, t0, Motion::Off);
        assert_eq!(log.visible(&rows).len(), 30, "back to all");
        log.key(key(KeyCode::Char('p')), &rows, t0, Motion::Off);
        assert_eq!(
            (log.peer.as_deref(), log.visible(&rows).len()),
            (Some("vm-1"), 15)
        );
        log.key(key(KeyCode::Char('p')), &rows, t0, Motion::Off);
        assert_eq!(log.peer.as_deref(), Some("vm-2"));
        log.key(key(KeyCode::Char('p')), &rows, t0, Motion::Off);
        assert_eq!(log.peer, None, "the cycle comes back to every peer");
        log.key(key(KeyCode::Char('/')), &rows, t0, Motion::Off);
        assert!(log.captures_text());
        for c in "event 2".chars() {
            log.key(key(KeyCode::Char(c)), &rows, t0, Motion::Off);
        }
        log.key(key(KeyCode::Enter), &rows, t0, Motion::Off);
        assert!(!log.captures_text());
        assert_eq!(
            shown(&log, &rows),
            [
                "event 29", "event 28", "event 27", "event 26", "event 25", "event 24", "event 23",
                "event 22", "event 21", "event 20", "event 2"
            ]
        );
        log.key(key(KeyCode::Esc), &rows, t0, Motion::Off);
        assert_eq!(log.visible(&rows).len(), 30, "esc clears the search");
        log.sync(&rows, 1, t0, Motion::Off);
        assert_eq!(
            (log.nav.sel, log.selected(&rows).map(|r| r.text.as_str())),
            (0, Some("event 29")),
            "following keeps the newest selected on top"
        );
        for _ in 0..3 {
            log.key(key(KeyCode::Down), &rows, t0, Motion::Off);
        }
        assert!(!log.follow, "moving down pauses");
        tel.push(31_000, Lvl::Info, "vm-1", "peer", "event 30".into());
        rows = ledger(&tel, &[], &s);
        log.sync(&rows, 2, t0, Motion::Off);
        assert_eq!(
            (log.nav.sel, log.selected(&rows).map(|r| r.text.as_str())),
            (4, Some("event 26")),
            "paused, the selection stays on its row"
        );
        log.key(key(KeyCode::Home), &rows, t0, Motion::Off);
        assert!(log.follow && log.nav.sel == 0);
        log.key(key(KeyCode::Char('f')), &rows, t0, Motion::Off);
        assert!(!log.follow, "f pauses");
    }

    #[test]
    fn the_log_and_network_sections_render_inside_their_area_at_every_depth() {
        let now = Instant::now();
        let mut s = UiSnapshot::new(Role::Guest);
        s.peers
            .push(peer(1, "a-host-with-a-rather-long-name", ConnState::Live));
        s.paths.push(path(None, Some(Via::Relay), false));
        s.guest.ram_cap = 1 << 30;
        let mut tel = log_with(40);
        tel.observe(&s, now, 50_000);
        let rows = ledger(&tel, &[], &s);
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            let t = Theme::new(depth);
            for w in [30u16, 60, 120] {
                let area = Rect::new(1, 1, w, 12);
                let mut b = Buffer::empty(Rect::new(0, 0, w + 2, 14));
                let mut log = LogView::new(now);
                log.sync(&rows, 1, now, Motion::Off);
                log.draw_bar(&mut b, Rect::new(1, 1, w, 1), &t);
                log.draw(&mut b, Rect::new(1, 2, w, 11), &rows, None, now, true, &t);
                draw_connections(&mut b, Rect::new(1, 1, w, 3), &s, &tel, None, now, &t);
                draw_paths(&mut b, Rect::new(1, 4, w, 3), &s, &tel, &t);
                draw_caches(&mut b, Rect::new(1, 7, w, 5), &s, &t);
                for y in 0..14u16 {
                    for x in 0..w + 2 {
                        let inside = x >= area.x && x < area.right() && y >= area.y && y < 13;
                        if !inside {
                            assert_eq!(
                                b[(x, y)].symbol(),
                                " ",
                                "{depth:?} {w}: spilled at {x},{y}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_filter_bar_marks_the_level_and_the_rows_line_up_without_a_header() {
        let now = Instant::now();
        let t = Theme::new(Depth::Mono);
        let mut s = UiSnapshot::new(Role::Host);
        s.peers
            .push(peer(4, "ipad", ConnState::Pairing { sas: *b"48219930" }));
        let mut tel = Telemetry::default();
        tel.push(
            51_000,
            Lvl::Warn,
            "ipad",
            "pairing",
            "asks to pair; verify 4821-9930 on both screens".into(),
        );
        let rows = ledger(&tel, &[], &s);
        let mut log = LogView::new(now);
        log.sync(&rows, 1, now, Motion::Off);
        let mut b = Buffer::empty(Rect::new(0, 0, 120, 3));
        let (_, hits) = log.draw_bar(&mut b, Rect::new(0, 0, 120, 1), &t);
        log.draw(
            &mut b,
            Rect::new(0, 1, 120, 2),
            &rows,
            Some("ipad"),
            now,
            true,
            &t,
        );
        let line = |y: u16| (0..120u16).map(|x| b[(x, y)].symbol()).collect::<String>();
        assert!(
            line(0).contains("/ filter events")
                && line(0).contains("all  info  warn  error")
                && line(0).contains("peer: all"),
            "{}",
            line(0)
        );
        assert!(
            line(0).trim_end().ends_with("following ↓ newest"),
            "{}",
            line(0)
        );
        assert!(
            hits.iter()
                .any(|(_, h)| *h == BarHit::Level(Some(Lvl::Err)))
        );
        let r = line(1);
        assert!(
            r.starts_with(
                "▌ 00:00:51  warn   ipad          pairing     asks to pair; verify 4821-9930"
            ),
            "{r}"
        );
        assert!(
            r.trim_end().ends_with("a accept  r reject"),
            "an open request can be answered from its row: {r}"
        );
    }
}
