use super::{
    View,
    common::{ask_folder, online, ratio, session_status, status_of, usage_text},
    telemetry::{self, Telemetry},
};
use crate::{
    git::{
        GitReq, GitResp, Status,
        forge::{ForgeReq, ForgeResp, PrSummary},
    },
    tui::{
        UiSnapshot,
        anim::{FOCUS, FRAME, Glide, Hist, Tween},
        app::{
            attach::CloudStart,
            chrome::HeaderStatus,
            cloud::{CloudReq, CloudResp, Snapshot},
            folder::Purpose,
            msg::{Data, Effect, Fx, Hint, HitId, HitMap, Msg, Toast, Ui},
            route::Route,
            session::{self, State},
        },
        ds::{self, Breakpoint, Enter, Panel, ellipsize, empty, gauge2, put, spark, str_width},
        feed::Entry,
        theme::Theme,
        view::{self, clean, fmt_count, fmt_rtt, fmt_secs},
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    layout::Rect,
    style::Style,
};
use std::time::{Duration, Instant};

const STALE_MS: u64 = 60_000;
const DEBOUNCE: Duration = Duration::from_millis(300);
const CARD_LIST: u8 = 0;

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "Overview",
            "tab",
            "move between the sync, git, builds and cloud sections",
        ),
        ("Overview", "arrows", "move between sections"),
        ("Overview", "enter", "open the focused section's view"),
        (
            "Overview",
            "c / m",
            "host this folder on proj cloud, or mount the project from proj cloud",
        ),
        ("Overview", "r", "refresh git, pull request and cloud data"),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Tile {
    Sync,
    Git,
    Builds,
    Cloud,
    Network,
    Events,
    Activity,
}

const CARDS: [Tile; 4] = [Tile::Sync, Tile::Git, Tile::Builds, Tile::Cloud];

impl Tile {
    fn title(self) -> &'static str {
        match self {
            Tile::Sync => "Sync",
            Tile::Git => "Git",
            Tile::Builds => "Builds",
            Tile::Cloud => "Cloud",
            Tile::Network => "Network",
            Tile::Events => "Events",
            Tile::Activity => "Activity",
        }
    }

    fn route(self) -> Route {
        match self {
            Tile::Sync | Tile::Network | Tile::Events => Route::Sync,
            Tile::Git => Route::Git,
            Tile::Builds => Route::Builds,
            Tile::Cloud => Route::Account,
            Tile::Activity => Route::Sync,
        }
    }
}

// the boxes that tile `area` exactly: the four area sections, the session's network and events while one runs,
// then activity, which takes the height the rest leave. each band is (minimum height, share of the spare)
fn tiles(area: Rect, bp: Breakpoint, session: bool) -> Vec<(Tile, Rect)> {
    let mut bands: Vec<(Vec<Tile>, (u16, u16))> = match bp {
        Breakpoint::Full => vec![(CARDS.to_vec(), (7, 2))],
        Breakpoint::Two => vec![
            (vec![Tile::Sync, Tile::Git], (5, 2)),
            (vec![Tile::Builds, Tile::Cloud], (5, 2)),
        ],
        Breakpoint::Compact => CARDS.iter().map(|c| (vec![*c], (5, 1))).collect(),
    };
    if session {
        if bp == Breakpoint::Compact {
            bands.push((vec![Tile::Network], (5, 1)));
            bands.push((vec![Tile::Events], (5, 1)));
        } else {
            bands.push((vec![Tile::Network, Tile::Events], (6, 2)));
        }
    }
    let activity = if bp == Breakpoint::Compact {
        (4, 2)
    } else {
        (5, 3)
    };
    bands.push((vec![Tile::Activity], activity));
    let heights: Vec<(u16, u16)> = bands.iter().map(|(_, h)| *h).collect();
    bands
        .iter()
        .zip(ds::panel::rows(area, &heights))
        .flat_map(|((row, _), band)| row.iter().copied().zip(ds::panel::even(band, row.len())))
        .collect()
}

pub(super) type Spans = Vec<(String, Style)>;

pub(super) fn put_spans(buf: &mut Buffer, x: u16, y: u16, right: u16, spans: &Spans) {
    let mut x = x;
    let mut room = usize::from(right.saturating_sub(x));
    for (s, st) in spans {
        let e = ellipsize(s, room);
        room = room.saturating_sub(str_width(&e));
        x = put(buf, x, y, &e, right, *st);
    }
}

pub struct OverviewView {
    git: Option<Result<Status, String>>,
    git_asked: bool,
    git_due: Option<Instant>,
    pr: Option<Option<PrSummary>>,
    forge_note: Option<String>,
    remote_known: bool,
    pr_branch: Option<String>,
    pr_at: Option<u64>,
    cloud: Option<Snapshot>,
    signed_out: bool,
    cloud_at: Option<u64>,
    feed: Vec<Entry>,
    focus: usize,
    ring: [Glide; 4],
    files: Tween,
    commits: Tween,
    rtt: Hist,
    rtt_seen: u32,
    primed: bool,
    tel: Telemetry,
    enter: Enter,
    // sections as last laid out, in screen coordinates
    placed: Vec<(Tile, Rect)>,
}

impl OverviewView {
    pub fn new(now: Instant) -> Self {
        Self {
            git: None,
            git_asked: false,
            git_due: None,
            pr: None,
            forge_note: None,
            remote_known: false,
            pr_branch: None,
            pr_at: None,
            cloud: None,
            signed_out: false,
            cloud_at: None,
            feed: Vec::new(),
            focus: 0,
            ring: [
                Glide::new(1.0, now),
                Glide::new(0.0, now),
                Glide::new(0.0, now),
                Glide::new(0.0, now),
            ],
            files: Tween::new(0.0, now),
            commits: Tween::new(0.0, now),
            rtt: Hist::default(),
            rtt_seen: 0,
            primed: false,
            tel: Telemetry::default(),
            enter: Enter::default(),
            placed: Vec::new(),
        }
    }

    pub fn set_feed(&mut self, rows: Vec<Entry>) -> bool {
        if self.feed == rows {
            return false;
        }
        self.feed = rows;
        true
    }

    pub fn git_summary(&self) -> Option<(String, usize)> {
        let Some(Ok(st)) = &self.git else { return None };
        Some((
            st.branch.clone().unwrap_or_else(|| "detached".into()),
            st.dirty(),
        ))
    }

    // the scope's session: this process's, else one another process runs in the scope's folder
    fn snap<'a>(&self, ui: &Ui<'a>) -> Option<&'a UiSnapshot> {
        ui.snap.or(ui.sess.attached())
    }

    fn move_focus(&mut self, to: usize, ui: &Ui) {
        self.ring[self.focus].set_for(0.0, ui.now, FOCUS, ui.motion);
        self.focus = to;
        self.ring[to].set_for(1.0, ui.now, FOCUS, ui.motion);
    }

    fn ask_git(&mut self, fx: &mut Fx) {
        fx.push(Effect::Git(GitReq::Status));
        if !self.git_asked {
            self.git_asked = true;
            fx.push(Effect::Git(GitReq::Remote));
        }
    }

    fn ask_pr(&mut self, ui: &Ui, fx: &mut Fx) {
        let Some(Ok(st)) = &self.git else { return };
        let Some(branch) = st.branch.clone() else {
            return;
        };
        if !self.remote_known {
            return;
        }
        let stale = self
            .pr_at
            .is_none_or(|t| ui.wall_ms.saturating_sub(t) > STALE_MS)
            || self.pr_branch.as_deref() != Some(&branch);
        if stale {
            self.pr_at = Some(ui.wall_ms);
            self.pr_branch = Some(branch.clone());
            fx.push(Effect::Forge(ForgeReq::Current { branch }));
        }
    }

    fn ask_cloud(&mut self, ui: &Ui, fx: &mut Fx) {
        if self.signed_out {
            return;
        }
        if self
            .cloud_at
            .is_none_or(|t| ui.wall_ms.saturating_sub(t) > STALE_MS)
        {
            self.cloud_at = Some(ui.wall_ms);
            fx.push(Effect::Cloud(CloudReq::Overview));
        }
    }

    fn observe(&mut self, s: &UiSnapshot, ui: &Ui) {
        let now = ui.now;
        let (files, commits) = (s.stats.files as f64, s.stats.commits as f64);
        if self.primed {
            self.files.set(files, now);
            self.commits.set(commits, now);
        } else {
            self.files = Tween::new(files, now);
            self.commits = Tween::new(commits, now);
            self.primed = true;
        }
        if let Some(p) = s.peers.first()
            && p.rtt_us > 0
            && p.rtt_us != self.rtt_seen
        {
            self.rtt.push(p.rtt_us as f32);
            self.rtt_seen = p.rtt_us;
        }
        self.tel.observe(s, now, ui.wall_ms);
    }

    // cloud and relay sessions for this project, started from here; without a folder the user is asked for one
    fn cloud_key(&self, c: char, ui: &Ui, fx: &mut Fx) {
        let p = ui.scope.project.as_ref();
        let signed_in = self.cloud.is_some();
        if !signed_in {
            fx.toast(Toast::Warn(
                "sign in to proj cloud first (5, then l)".into(),
            ));
            return;
        }
        match (c, p) {
            ('c', Some(p)) => match ui.scope.root() {
                Some(root) => fx.push(Effect::StartCloud(CloudStart::Host {
                    root: root.to_path_buf(),
                    name: p.name.clone(),
                })),
                None => fx.push(ask_folder(Purpose::Host, p)),
            },
            (_, Some(p)) if p.id.is_some() => fx.push(ask_folder(Purpose::Mount, p)),
            _ => fx.toast(Toast::Warn(
                "this folder is not linked to a cloud project".into(),
            )),
        }
    }

    fn sync_lines(&self, ui: &Ui, t: &Theme, now: Instant) -> Vec<Spans> {
        let Some(s) = self.snap(ui) else {
            let g = ds::glyphs(t);
            let state = ui.sess.state(ui.scope);
            let hosted = ui.sess.presence.hosted(ui.sess.machine_id.as_deref());
            let mut out: Vec<Spans> = Vec::new();
            match &state {
                State::Starting { what } => out.push(vec![
                    (format!("{} ", g.on), t.accent),
                    (clean(what, 60), t.text),
                ]),
                State::Stopped { error: Some(e) } => out.push(vec![
                    (format!("{} ", g.off), t.err),
                    (format!("last session ended: {}", clean(e, 80)), t.err),
                ]),
                _ => {}
            }
            out.push(vec![
                (format!("{} ", g.on), hosted.tone().style(t)),
                (format!("not syncing here · {}", hosted.title()), t.text),
            ]);
            if let Some(o) = ui.sess.background(ui.scope) {
                out.push(vec![(
                    format!(
                        "{} syncs in the background: {}",
                        clean(&o.label(), 40),
                        o.state().detail(ui.wall_ms)
                    ),
                    t.dim,
                )]);
            }
            let mut keys: Spans = vec![("enter".into(), t.key), (" opens Sync".into(), t.dim)];
            if self.cloud.is_some() {
                keys.extend([
                    ("   c".into(), t.key),
                    (" host on cloud   ".into(), t.dim),
                    ("m".into(), t.key),
                    (" mount from cloud".into(), t.dim),
                ]);
            }
            out.push(keys);
            return out;
        };
        let (glyph, word) = match s.role {
            crate::proto::hs::Role::Host => ("host", "guests"),
            crate::proto::hs::Role::Guest | crate::proto::hs::Role::Peer => ("join", "peers"),
        };
        let live = s
            .peers
            .iter()
            .filter(|p| p.state == crate::tui::ConnState::Live)
            .count();
        let state = if let Some(l) = &s.load {
            format!("{} {}", l.step, fmt_count(l.done))
        } else {
            format!("{live} of {} {word} live", s.peers.len())
        };
        let g = ds::glyphs(t);
        let mut l1: Spans = vec![
            (
                format!("{} ", if live > 0 { g.on } else { g.off }),
                if live > 0 { t.ok } else { t.dim },
            ),
            (format!("{glyph} · {state}"), t.text),
        ];
        if ui.snap.is_none() {
            l1.push((" · attached".into(), t.faint));
        }
        let st = match ui.snap {
            Some(_) => ui.sess.state(ui.scope),
            None => session::derive(s, false),
        };
        if !st.is_live() {
            l1.push((format!(" · {}", st.detail(ui.wall_ms)), st.tone().style(t)));
        }
        let rtt = s.peers.first().map_or(0, |p| p.rtt_us);
        let (via, vst) = view::path_word(s.peers.first().and_then(|p| s.path_of(&p.fpr)), t);
        let l2: Spans = vec![
            ("rtt ".into(), t.dim),
            (fmt_rtt(rtt), t.text),
            ("  ".into(), t.dim),
            (via.into(), vst),
        ];
        let l3: Spans = vec![
            (
                format!(
                    "{} files",
                    fmt_count(self.files.value(now).round().max(0.0) as u64)
                ),
                t.text,
            ),
            (
                format!(
                    "  {} commits  {} refused",
                    fmt_count(self.commits.value(now).round().max(0.0) as u64),
                    s.stats.refused
                ),
                t.dim,
            ),
        ];
        let mut out = vec![l1, l2, l3];
        let (claim, cst) = telemetry::claim_text(s, t);
        if s.claim_by.is_some()
            || matches!(s.git, crate::tui::GitUi::Busy(_) | crate::tui::GitUi::Held)
        {
            out.push(vec![("git claim ".into(), t.dim), (claim, cst)]);
        }
        out
    }

    fn git_lines(&self, t: &Theme) -> Vec<Spans> {
        let st = match &self.git {
            None => return vec![vec![("reading the repository…".into(), t.dim)]],
            Some(Err(e)) => return vec![vec![(clean(e, 80), t.dim)]],
            Some(Ok(s)) => s,
        };
        let branch = st.branch.clone().unwrap_or_else(|| "detached".into());
        let mut l1: Spans = vec![(branch, t.accent)];
        if let Some(u) = &st.upstream {
            l1.push((format!(" → {u}"), t.dim));
            l1.push((
                format!("  ↑{} ↓{}", st.ahead, st.behind),
                if st.ahead + st.behind > 0 {
                    t.warn
                } else {
                    t.dim
                },
            ));
        } else {
            l1.push(("  no upstream".into(), t.faint));
        }
        let l2: Spans = vec![(
            format!(
                "{} unstaged  {} staged  {} new",
                st.unstaged.len(),
                st.staged.len(),
                st.untracked.len()
            ),
            if st.conflicted.is_empty() {
                t.text
            } else {
                t.err
            },
        )];
        let l3: Spans = match (&self.pr, &self.forge_note) {
            (Some(Some(p)), _) => {
                let c = &p.checks;
                let (cg, cs) = if c.failed > 0 {
                    ("✗", t.err)
                } else if c.pending > 0 {
                    ("●", t.warn)
                } else if c.total() > 0 {
                    ("✓", t.ok)
                } else {
                    ("·", t.dim)
                };
                vec![
                    (format!("PR #{} ", p.number), t.text),
                    (format!("{cg} {}/{} checks", c.passed, c.total()), cs),
                    (format!("  {} appr.", p.approvals), t.dim),
                ]
            }
            (Some(None), _) => vec![("no pull request for this branch".into(), t.dim)],
            (None, Some(n)) => vec![(clean(n, 80), t.faint)],
            (None, None) => vec![],
        };
        let mut out = vec![l1, l2];
        if !l3.is_empty() {
            out.push(l3);
        }
        out
    }

    fn build_lines(&self, ui: &Ui, t: &Theme) -> Vec<Spans> {
        let runs = ui.runs;
        let active = runs.active();
        let tasks = runs.tasks();
        let last = tasks.iter().find_map(|k| runs.last(&k.id).map(|s| (k, s)));
        let mut out: Vec<Spans> = Vec::new();
        match (active, last) {
            (n, _) if n > 0 => out.push(vec![(format!("{n} running"), t.accent)]),
            (_, Some((k, s))) => {
                let (g, st) = if s.cancelled {
                    ("■", t.warn)
                } else if s.ok {
                    ("✓", t.ok)
                } else {
                    ("✗", t.err)
                };
                out.push(vec![
                    (
                        format!("{} {}  ", clean(&k.group, 12), clean(&k.name, 20)),
                        t.text,
                    ),
                    (format!("{g} {}", fmt_secs(s.elapsed.as_secs())), st),
                ]);
            }
            _ if tasks.is_empty() => out.push(vec![("no tasks detected yet".into(), t.dim)]),
            _ => out.push(vec![(
                format!("{} tasks, none run yet", tasks.len()),
                t.dim,
            )]),
        }
        let (hits, misses) = runs.history().cache_totals();
        if hits + misses > 0 {
            out.push(vec![
                (
                    format!("cache hits {:.0}%", ratio(hits, hits + misses) * 100.0),
                    t.dim,
                ),
                (
                    format!("  {} of {}", fmt_count(hits), fmt_count(hits + misses)),
                    t.faint,
                ),
            ]);
        }
        out
    }

    fn cloud_lines(&self, t: &Theme, unix: u64) -> Vec<Spans> {
        if self.signed_out {
            return vec![vec![("not signed in · 5 to sign in".into(), t.dim)]];
        }
        let Some(s) = &self.cloud else {
            return vec![vec![("asking proj cloud…".into(), t.dim)]];
        };
        let plan =
            s.me.as_ref()
                .and_then(|m| m.plan.name.clone())
                .unwrap_or_else(|| "no plan".into());
        let up = s
            .machines
            .iter()
            .filter(|m| online(m.last_seen_at.as_deref(), unix))
            .count();
        vec![vec![(
            format!("{plan} · {up} of {} machines online", s.machines.len()),
            t.text,
        )]]
    }

    fn lines(&self, tile: Tile, ui: &Ui, t: &Theme) -> Vec<Spans> {
        match tile {
            Tile::Sync => self.sync_lines(ui, t, ui.now),
            Tile::Git => self.git_lines(t),
            Tile::Builds => self.build_lines(ui, t),
            Tile::Cloud => self.cloud_lines(t, ui.wall_ms / 1000),
            Tile::Network | Tile::Events | Tile::Activity => Vec::new(),
        }
    }

    // the text set into a box's top border, right of its title
    fn meta(&self, tile: Tile, ui: &Ui) -> String {
        match tile {
            Tile::Sync => match self.snap(ui).map(|s| s.role) {
                None => "not syncing".to_owned(),
                Some(crate::proto::hs::Role::Host) => "hosting".to_owned(),
                Some(crate::proto::hs::Role::Guest | crate::proto::hs::Role::Peer) => {
                    "joined".to_owned()
                }
            },
            Tile::Git => self
                .git_summary()
                .map(|(_, d)| {
                    if d == 0 {
                        "clean".to_owned()
                    } else {
                        format!("{d} changed")
                    }
                })
                .unwrap_or_default(),
            Tile::Builds => match (ui.runs.active(), ui.runs.tasks().len()) {
                (n, _) if n > 0 => "running".to_owned(),
                (_, 0) => String::new(),
                (_, n) => format!("{n} tasks"),
            },
            Tile::Cloud => self
                .cloud
                .as_ref()
                .and_then(|s| s.me.as_ref())
                .and_then(|m| m.plan.name.clone())
                .unwrap_or_default(),
            Tile::Network => "connections".to_owned(),
            Tile::Events => "logged".to_owned(),
            Tile::Activity => "utc".to_owned(),
        }
    }

    // the count after a box's title, where the box lists things
    fn count(&self, tile: Tile, ui: &Ui) -> Option<usize> {
        match tile {
            Tile::Network => Some(self.snap(ui).map_or(0, |s| s.peers.len())),
            Tile::Events => Some(self.tel.events.len()),
            Tile::Activity => Some(self.feed.len()).filter(|n| *n > 0),
            _ => None,
        }
    }

    fn draw_tile(&self, buf: &mut Buffer, tile: Tile, body: Rect, ui: &Ui) {
        let t = ui.theme;
        if body.height == 0 || body.width == 0 {
            return;
        }
        let right = body.right();
        match tile {
            Tile::Network => {
                if let Some(s) = self.snap(ui) {
                    telemetry::draw_connections(buf, body, s, &self.tel, None, ui.now, &t);
                }
            }
            Tile::Events => telemetry::draw_recent(buf, body, &self.tel, &t),
            Tile::Activity => self.draw_activity(buf, body, &t),
            _ => {
                for (k, spans) in self
                    .lines(tile, ui, &t)
                    .iter()
                    .enumerate()
                    .take(usize::from(body.height))
                {
                    put_spans(buf, body.x, body.y + k as u16, right, spans);
                }
                if tile == Tile::Sync
                    && self.snap(ui).is_some()
                    && body.width > 30
                    && body.height >= 2
                    && self.rtt.any()
                {
                    let w = (body.width / 3).min(20);
                    spark(
                        buf,
                        Rect::new(right - w, body.y + 1, w, 1),
                        &self.rtt,
                        self.rtt.max().max(1.0),
                        &t,
                        Some(crate::tui::theme::INFO),
                    );
                }
                if tile == Tile::Cloud
                    && body.height >= 3
                    && let Some(me) = self.cloud.as_ref().and_then(|s| s.me.as_ref())
                {
                    let u = &me.usage;
                    let h = if body.height >= 5 { 2 } else { 1 };
                    gauge2(
                        buf,
                        Rect::new(body.x, body.y + 1, body.width, h),
                        "storage",
                        ratio(u.storage_bytes, u.storage_quota),
                        &usage_text(u.storage_bytes, u.storage_quota),
                        &t,
                    );
                    if body.height > h * 2 {
                        gauge2(
                            buf,
                            Rect::new(body.x, body.y + 1 + h, body.width, h),
                            "build cache",
                            ratio(u.cache_bytes, u.cache_quota),
                            &usage_text(u.cache_bytes, u.cache_quota),
                            &t,
                        );
                    }
                }
            }
        }
    }

    fn draw_activity(&self, buf: &mut Buffer, r: Rect, t: &Theme) {
        let right = r.right();
        if self.feed.is_empty() {
            empty(
                buf,
                r,
                "nothing has changed yet",
                "edits on this project show here as they sync",
                t,
            );
            return;
        }
        let rows: Vec<view::FeedRow> = self.feed.iter().map(view::entry_row).collect();
        for (k, row) in rows.iter().take(usize::from(r.height)).enumerate() {
            let y = r.y + k as u16;
            let x = put(buf, r.x, y, &view::fmt_utc(row.ts), right, t.faint);
            let x = put(
                buf,
                x + 2,
                y,
                &format!("{:<9}", row.word),
                right,
                t.fg(row.rgb),
            );
            let who_w = row
                .who
                .as_ref()
                .map_or(0, |w| str_width(w) + 2)
                .min(usize::from(r.width) / 3);
            let room = usize::from(right.saturating_sub(x + 1)).saturating_sub(who_w);
            put(
                buf,
                x + 1,
                y,
                &ds::mid_trunc(&row.path, room),
                right,
                t.text,
            );
            if let Some(w) = &row.who {
                let wx = right.saturating_sub(who_w as u16);
                put(
                    buf,
                    wx,
                    y,
                    &ellipsize(w, who_w.saturating_sub(1)),
                    right,
                    t.dim,
                );
            }
        }
    }

    fn focused_tile(&self) -> Tile {
        CARDS[self.focus.min(CARDS.len() - 1)]
    }

    fn spatial(&mut self, dx: i32, dy: i32, ui: &Ui) -> bool {
        let cur = self.focused_tile();
        let Some(r) = self.placed.iter().find(|(t, _)| *t == cur).map(|(_, r)| *r) else {
            return false;
        };
        let c = |r: &Rect| {
            (
                i32::from(r.x) + i32::from(r.width) / 2,
                i32::from(r.y) + i32::from(r.height) / 2,
            )
        };
        let (cx, cy) = c(&r);
        let best = self
            .placed
            .iter()
            .filter(|(t, _)| CARDS.contains(t) && *t != cur)
            .filter(|(_, o)| match (dx, dy) {
                (1, _) => o.x >= r.right(),
                (-1, _) => o.right() <= r.x,
                (_, 1) => o.y >= r.bottom(),
                _ => o.bottom() <= r.y,
            })
            .min_by_key(|(_, o)| {
                let (x, y) = c(o);
                if dx != 0 {
                    ((x - cx).abs(), (y - cy).abs())
                } else {
                    ((y - cy).abs(), (x - cx).abs())
                }
            })
            .map(|(t, _)| *t);
        match best.and_then(|b| CARDS.iter().position(|c| *c == b)) {
            Some(i) => {
                self.move_focus(i, ui);
                true
            }
            None => false,
        }
    }
}

impl View for OverviewView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        match msg {
            Msg::Shown => {
                if ui.scope.root().is_some() {
                    self.ask_git(fx);
                }
                self.ask_cloud(ui, fx);
                if let Some(s) = self.snap(ui) {
                    let s = s.clone();
                    self.observe(&s, ui);
                }
                self.enter.begin(ui.now);
                true
            }
            Msg::Focus(on) => {
                if *on && ui.scope.root().is_some() {
                    self.ask_git(fx);
                }
                *on
            }
            Msg::Key(k) => {
                if k.kind == KeyEventKind::Release
                    || k.modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    return false;
                }
                let n = CARDS.len();
                let (next, prev) = ((self.focus + 1) % n, (self.focus + n - 1) % n);
                let press = k.kind == KeyEventKind::Press;
                match k.code {
                    KeyCode::Tab => self.move_focus(next, ui),
                    KeyCode::BackTab => self.move_focus(prev, ui),
                    KeyCode::Right | KeyCode::Char('l') => {
                        if !self.spatial(1, 0, ui) {
                            self.move_focus(next, ui);
                        }
                    }
                    KeyCode::Left | KeyCode::Char('h') => {
                        if !self.spatial(-1, 0, ui) {
                            self.move_focus(prev, ui);
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !self.spatial(0, 1, ui) {
                            self.move_focus(next, ui);
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if !self.spatial(0, -1, ui) {
                            self.move_focus(prev, ui);
                        }
                    }
                    KeyCode::Enter if press => fx.push(Effect::Go(self.focused_tile().route())),
                    KeyCode::Char(c @ ('c' | 'm'))
                        if press && ui.snap.is_none() && ui.sess.attached().is_none() =>
                    {
                        self.cloud_key(c, ui, fx)
                    }
                    KeyCode::Char('r' | 'R') if press => {
                        self.cloud_at = None;
                        self.pr_at = None;
                        self.ask_git(fx);
                        self.ask_pr(ui, fx);
                        self.ask_cloud(ui, fx);
                    }
                    _ => return false,
                }
                true
            }
            // a click focuses the section under it; enter or a double click (which the shell turns into enter) opens it
            Msg::Mouse(m, id) => match (m.kind, *id) {
                (
                    MouseEventKind::Down(MouseButton::Left),
                    Some(HitId::Row {
                        list: CARD_LIST,
                        index,
                    }),
                ) if index < CARDS.len() => {
                    if index != self.focus {
                        self.ring[self.focus].set_for(0.0, ui.now, FOCUS, ui.motion);
                        self.focus = index;
                        self.ring[index].set_for(1.0, ui.now, FOCUS, ui.motion);
                    }
                    true
                }
                _ => false,
            },
            Msg::Tick => {
                if self.git_due.is_some_and(|d| ui.now >= d) {
                    self.git_due = None;
                    self.ask_git(fx);
                }
                true
            }
            Msg::Data(Data::Snap) => {
                if let Some(s) = ui.snap {
                    let s = s.clone();
                    self.observe(&s, ui);
                }
                true
            }
            Msg::Data(Data::Feed) => {
                if ui.scope.root().is_some() && self.git_due.is_none() {
                    self.git_due = Some(ui.now + DEBOUNCE);
                }
                true
            }
            Msg::Data(Data::Git(_, r)) => match r {
                GitResp::Status(st) => {
                    self.git = Some(Ok(st.clone()));
                    self.ask_pr(ui, fx);
                    true
                }
                GitResp::NotRepo => {
                    self.git = Some(Err("not a git repository".into()));
                    true
                }
                GitResp::Failed { err, .. } => {
                    self.git = Some(Err(err.to_string()));
                    true
                }
                GitResp::Remote(url) => {
                    self.remote_known = url.is_some();
                    self.ask_pr(ui, fx);
                    true
                }
                _ => false,
            },
            Msg::Data(Data::Forge(_, r)) => match r {
                ForgeResp::Current(p) => {
                    self.pr = Some(p.clone());
                    self.forge_note = None;
                    true
                }
                ForgeResp::NoForge(why) => {
                    self.forge_note = Some(why.clone());
                    self.pr = None;
                    true
                }
                ForgeResp::Failed(e) => {
                    self.forge_note = Some(e.clone());
                    true
                }
                _ => false,
            },
            Msg::Data(Data::Cloud(_, r)) => match r {
                CloudResp::Overview(s) => {
                    self.cloud = Some((**s).clone());
                    self.signed_out = false;
                    true
                }
                CloudResp::NotSignedIn => {
                    self.signed_out = true;
                    self.cloud = None;
                    true
                }
                _ => false,
            },
            Msg::Paste(_) | Msg::Hidden | Msg::Data(_) => false,
        }
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let mut map = HitMap::default();
        let t = ui.theme;
        let now = ui.now;
        if let Some(s) = ui.sess.attached().cloned()
            && ui.snap.is_none()
        {
            self.tel.observe(&s, now, ui.wall_ms);
        }
        let size = f.area();
        let bp = Breakpoint::of(size.width, size.height);
        self.placed = tiles(area, bp, self.snap(ui).is_some());
        let buf = f.buffer_mut();
        for (k, (tile, r)) in self.placed.iter().enumerate() {
            let focused = CARDS
                .iter()
                .position(|c| c == tile)
                .is_some_and(|i| self.ring[i].value(now) > 0.5);
            let meta = self.meta(*tile, ui);
            let mut panel = Panel::new(tile.title()).meta(&meta).focused(focused);
            if let Some(n) = self.count(*tile, ui) {
                panel = panel.count(n);
            }
            let body = panel.draw(buf, *r, &t);
            self.draw_tile(buf, *tile, body, ui);
            map.part(*r);
            if let Some(i) = CARDS.iter().position(|c| c == tile) {
                map.push(
                    *r,
                    HitId::Row {
                        list: CARD_LIST,
                        index: i,
                    },
                );
            }
            ds::appear(buf, *r, self.enter.at(k, now, ui.motion), ui.motion, &t);
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        let now = ui.now;
        let mut v = Vec::new();
        let moving = self.ring.iter().any(|g| g.moving(now))
            || self.files.moving(now)
            || self.commits.moving(now)
            || self.enter.moving(self.placed.len().max(1), now, ui.motion);
        if moving {
            v.push(now + FRAME);
        }
        if let Some(d) = self.git_due {
            v.push(d.max(now));
        }
        if self.snap(ui).is_some() {
            v.extend(self.tel.due());
        }
        v.into_iter().min()
    }

    fn hint(&self, ui: &Ui) -> Hint {
        let mut keys = vec![("tab", "focus"), ("enter", "open"), ("r", "refresh")];
        if ui.snap.is_none() && ui.sess.attached().is_none() && self.cloud.is_some() {
            keys.extend([("c", "host on cloud"), ("m", "mount from cloud")]);
        }
        Hint::keys(keys)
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
        config::Dirs,
        git::forge::{ChecksSummary, Decision, Mergeable, PrState},
        proto::{Name, hs::Role},
        settings::{Motion, Theme as ThemePref, UiPrefs},
        tui::anim::TWEEN,
        tui::{
            ConnState, PeerPath, PeerView, UiBus, Via,
            app::{
                route::{ProjectRef, Scope},
                settings::Settings,
            },
            theme::Depth,
        },
    };
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyEvent, KeyEventState},
    };

    struct Env {
        settings: Settings,
        scope: Scope,
        runs: crate::run::RunManager,
        epoch: Instant,
    }

    fn env() -> Env {
        let (ev, _r) = crossbeam_channel::bounded(1);
        let (wk, _w) = crossbeam_channel::bounded(1);
        Env {
            settings: Settings::resolve(
                UiPrefs {
                    motion: Motion::Full,
                    theme: ThemePref::Dark,
                },
                Depth::True,
                None,
                true,
            ),
            scope: Scope {
                project: Some(ProjectRef {
                    id: None,
                    name: "site".into(),
                    root: Some("/src/site".into()),
                    mode: None,
                }),
            },
            runs: crate::run::RunManager::new(
                Dirs::under(&std::env::temp_dir().join("proj-overview-test")),
                ev,
                wk,
            ),
            epoch: Instant::now(),
        }
    }

    fn ui<'a>(e: &'a Env, snap: Option<&'a UiSnapshot>, area: Rect) -> Ui<'a> {
        Ui {
            theme: Theme::new(Depth::True),
            now: e.epoch,
            wall_ms: 1_000_000_000,
            focused: true,
            epoch: e.epoch,
            motion: Motion::Full,
            settings: &e.settings,
            snap,
            sess: &crate::tui::app::session::NONE,
            scope: &e.scope,
            runs: &e.runs,
            area,
        }
    }

    fn key(c: KeyCode) -> Msg {
        Msg::Key(KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    // drawn once the entrance has settled
    fn screen(v: &mut OverviewView, u: &Ui, w: u16, h: u16) -> String {
        let later = Ui {
            now: u.now + Duration::from_secs(2),
            ..*u
        };
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            v.draw(f, Rect::new(0, 0, w, h), &later);
        })
        .unwrap();
        let b = term.backend().buffer();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| b[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn status() -> Status {
        Status {
            branch: Some("main".into()),
            upstream: Some("origin/main".into()),
            ahead: 1,
            unstaged: vec![crate::git::FileEntry {
                path: "a".into(),
                orig: None,
                code: 'M',
            }],
            ..Status::default()
        }
    }

    fn pr() -> PrSummary {
        PrSummary {
            number: 42,
            title: "Faster dial".into(),
            state: PrState::Open,
            draft: false,
            author: "zak".into(),
            head_ref: "feat".into(),
            base_ref: "main".into(),
            head_sha: "abc".into(),
            additions: 1,
            deletions: 1,
            decision: Decision::Approved,
            approvals: 1,
            comments: 0,
            mergeable: Mergeable::Yes,
            checks: ChecksSummary {
                passed: 5,
                failed: 0,
                pending: 0,
                skipped: 0,
            },
            updated: 0,
            url: String::new(),
        }
    }

    fn live_host() -> UiSnapshot {
        let (bus, _rx) = UiBus::new(Role::Host);
        bus.update(|s| {
            s.peers.push(PeerView {
                id: 1,
                name: Name::new("vm-1").unwrap(),
                fpr: [1; 8],
                state: ConnState::Live,
                rtt_us: 4100,
            });
            s.paths.push(PeerPath {
                id: 3,
                peer: Some([1; 8]),
                via: Some(Via::Relay),
                rtt_us: 4100,
                relay_up: true,
                direct_up: false,
                upgradable: true,
                since_ms: 0,
            });
            s.stats.files = 1204;
        });
        bus.read()
    }

    #[test]
    fn shown_asks_git_once_for_status_and_remote_and_the_cloud_when_not_known_signed_out() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 80, 20));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        let kinds: Vec<&str> = fx
            .list
            .iter()
            .map(|x| match x {
                Effect::Git(GitReq::Status) => "status",
                Effect::Git(GitReq::Remote) => "remote",
                Effect::Cloud(CloudReq::Overview) => "cloud",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["status", "remote", "cloud"]);
        fx.list.clear();
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(
            fx.list
                .iter()
                .all(|x| !matches!(x, Effect::Git(GitReq::Remote))),
            "the remote is asked once"
        );
        assert!(
            !fx.list.iter().any(|x| matches!(x, Effect::Cloud(_))),
            "fresh cloud data is not asked again"
        );
    }

    #[test]
    fn a_signed_out_answer_stops_cloud_polling_and_the_card_says_how_to_sign_in() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        v.cloud_at = None;
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(!fx.list.iter().any(|x| matches!(x, Effect::Cloud(_))));
        assert!(screen(&mut v, &u, 100, 24).contains("not signed in · 5 to sign in"));
    }

    #[test]
    fn git_and_pr_data_fill_the_git_card_and_the_pr_is_asked_after_the_remote_is_known() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 120, 30));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Git(1, GitResp::Status(status()))),
            &u,
            &mut fx,
        );
        assert!(fx.list.is_empty(), "no remote yet: no forge request");
        v.update(
            &Msg::Data(Data::Git(
                2,
                GitResp::Remote(Some("git@github.com:o/r.git".into())),
            )),
            &u,
            &mut fx,
        );
        assert!(
            matches!(fx.list.pop(), Some(Effect::Forge(ForgeReq::Current { branch })) if branch == "main")
        );
        v.update(
            &Msg::Data(Data::Forge(3, ForgeResp::Current(Some(pr())))),
            &u,
            &mut fx,
        );
        let s = screen(&mut v, &u, 120, 30);
        for want in [
            "main",
            "origin/main",
            "↑1 ↓0",
            "1 unstaged",
            "PR #42",
            "5/5 checks",
        ] {
            assert!(s.contains(want), "{want}:\n{s}");
        }
        assert_eq!(v.git_summary(), Some(("main".into(), 1)));
    }

    #[test]
    fn a_session_fills_the_sync_section_and_numbers_tween_toward_the_new_value() {
        let (bus, _rx) = UiBus::new(Role::Host);
        bus.update(|s| {
            s.peers.push(PeerView {
                id: 1,
                name: Name::new("vm-1").unwrap(),
                fpr: [0; 8],
                state: ConnState::Live,
                rtt_us: 4100,
            });
            s.stats.files = 1204;
        });
        let snap = bus.read();
        let e = env();
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        let s = screen(&mut v, &u, 100, 24);
        assert!(
            s.contains("1 of 1 guests live") && s.contains("1,204 files") && s.contains("4.1 ms"),
            "{s}"
        );
        bus.update(|s| s.stats.files = 2000);
        let snap2 = bus.read();
        let u2 = ui(&e, Some(&snap2), Rect::new(0, 0, 100, 24));
        v.update(&Msg::Data(Data::Snap), &u2, &mut fx);
        assert!(v.deadline(&u2).is_some(), "a moving number asks for frames");
        let mid = Ui {
            now: e.epoch + TWEEN / 2,
            ..ui(&e, Some(&snap2), Rect::new(0, 0, 100, 24))
        };
        let shown = v.files.value(mid.now);
        assert!(shown > 1204.0 && shown < 2000.0, "{shown}");
        let end = Ui {
            now: e.epoch + TWEEN * 2,
            ..ui(&e, Some(&snap2), Rect::new(0, 0, 100, 24))
        };
        assert_eq!(v.deadline(&end), None);
    }

    #[test]
    fn a_session_adds_the_network_and_events_with_the_path_in_use() {
        let snap = live_host();
        let e = env();
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 120, 40));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        let s = screen(&mut v, &u, 120, 40);
        for want in [
            "Network",
            "Events",
            "relay",
            "vm-1",
            "connected, live",
            "Activity",
        ] {
            assert!(s.contains(want), "{want}\n{s}");
        }
        assert!(s.contains('╭'), "every section is a box:\n{s}");
    }

    #[test]
    fn tab_moves_the_focus_and_enter_goes_to_that_sections_view() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Go(Route::Git))));
        for _ in 0..2 {
            v.update(&key(KeyCode::Tab), &u, &mut fx);
        }
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Go(Route::Account))));
        v.update(&key(KeyCode::BackTab), &u, &mut fx);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Go(Route::Builds))));
        assert!(v.deadline(&u).is_some(), "the focus is easing");
    }

    #[test]
    fn arrows_move_spatially_once_the_grid_is_known() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 120, 30));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        screen(&mut v, &u, 120, 30);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(
            v.focused_tile(),
            Tile::Builds,
            "two columns: below sync is builds"
        );
        v.update(&key(KeyCode::Right), &u, &mut fx);
        assert_eq!(v.focused_tile(), Tile::Cloud);
        v.update(&key(KeyCode::Up), &u, &mut fx);
        assert_eq!(v.focused_tile(), Tile::Git);
    }

    #[test]
    fn a_compact_screen_stacks_the_sections_so_down_walks_them_in_order() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 100, 30));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        screen(&mut v, &u, 100, 30);
        for want in [Tile::Git, Tile::Builds, Tile::Cloud] {
            v.update(&key(KeyCode::Down), &u, &mut fx);
            assert_eq!(v.focused_tile(), want);
        }
    }

    #[test]
    fn a_click_focuses_a_section_enter_opens_it_and_the_wheel_scrolls() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        let m = ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert!(v.update(
            &Msg::Mouse(
                m,
                Some(HitId::Row {
                    list: CARD_LIST,
                    index: 1
                })
            ),
            &u,
            &mut fx
        ));
        assert_eq!(v.focused_tile(), Tile::Git, "the click focuses the section");
        assert!(fx.list.is_empty(), "a single click opens nothing");
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Go(Route::Git))));
        assert!(!v.update(&Msg::Mouse(m, None), &u, &mut fx));
        let map = {
            let later = Ui {
                now: u.now + Duration::from_secs(2),
                ..u
            };
            let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
            let mut map = HitMap::default();
            term.draw(|f| map = v.draw(f, Rect::new(0, 0, 120, 30), &later))
                .unwrap();
            map
        };
        for (i, tile) in CARDS.iter().enumerate() {
            let hit = map
                .regions
                .iter()
                .find(|(_, id)| {
                    *id == HitId::Row {
                        list: CARD_LIST,
                        index: i,
                    }
                })
                .map(|(r, _)| *r)
                .expect("every section is a click target");
            assert_eq!(hit, placed(&v, *tile), "{tile:?}");
        }
    }

    #[test]
    fn signed_in_c_and_m_start_cloud_sessions_and_explain_when_they_cannot() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&key(KeyCode::Char('c')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Toast(Toast::Warn(w))) if w.contains("sign in"))
        );
        v.cloud = Some(Snapshot {
            who: crate::tui::app::cloud::AccountInfo {
                email: "a@b".into(),
                url: "https://proj.sh".into(),
                machine_id: "m".into(),
            },
            me: None,
            machines: Vec::new(),
            projects: Vec::new(),
            invites: Vec::new(),
            errors: Vec::new(),
        });
        v.update(&key(KeyCode::Char('c')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::StartCloud(CloudStart::Host { name, .. })) if name == "site")
        );
        v.update(&key(KeyCode::Char('m')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Toast(Toast::Warn(w))) if w.contains("not linked"))
        );
    }

    #[test]
    fn a_cloud_project_without_a_folder_asks_where_to_host_or_mount_instead_of_failing() {
        let mut e = env();
        e.scope = Scope {
            project: Some(ProjectRef {
                id: Some("p1".into()),
                name: "test-project".into(),
                root: None,
                mode: Some("relay".into()),
            }),
        };
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        v.cloud = Some(Snapshot {
            who: crate::tui::app::cloud::AccountInfo {
                email: "a@b".into(),
                url: "https://proj.sh".into(),
                machine_id: "m".into(),
            },
            me: None,
            machines: Vec::new(),
            projects: Vec::new(),
            invites: Vec::new(),
            errors: Vec::new(),
        });
        let mut fx = Fx::new(1);
        v.update(&key(KeyCode::Char('c')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(crate::tui::app::msg::Modal::Folder(ask))) => {
                assert_eq!(ask.title(), "Host test-project from which folder?");
                assert_eq!(ask.choices[0].0, "Use the current directory");
            }
            _ => panic!("c without a folder opens the folder prompt"),
        }
        v.update(&key(KeyCode::Char('m')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(crate::tui::app::msg::Modal::Folder(ask))) if ask.title() == "Mount test-project where?")
        );
    }

    #[test]
    fn feed_changes_refresh_git_after_a_debounce_and_only_then() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Data(Data::Feed), &u, &mut fx);
        v.update(&Msg::Data(Data::Feed), &u, &mut fx);
        assert!(fx.list.is_empty());
        assert_eq!(v.deadline(&u), Some(e.epoch + DEBOUNCE));
        let later = Ui {
            now: e.epoch + DEBOUNCE,
            ..ui(&e, None, Rect::new(0, 0, 100, 24))
        };
        v.update(&Msg::Tick, &later, &mut fx);
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Git(GitReq::Status)))
        );
        assert_eq!(v.deadline(&later), None);
    }

    #[test]
    fn the_boxes_tile_the_body_exactly_at_every_breakpoint() {
        for (w, h, bp) in [
            (100u16, 30u16, Breakpoint::Compact),
            (109, 24, Breakpoint::Compact),
            (110, 26, Breakpoint::Two),
            (135, 26, Breakpoint::Two),
            (200, 39, Breakpoint::Two),
            (160, 40, Breakpoint::Full),
            (200, 50, Breakpoint::Full),
        ] {
            assert_eq!(Breakpoint::of(w, h), bp);
            for session in [false, true] {
                let area = Rect::new(2, 3, w, h);
                let all = tiles(area, bp, session);
                let covered: u32 = all
                    .iter()
                    .map(|(_, r)| u32::from(r.width) * u32::from(r.height))
                    .sum();
                assert_eq!(
                    covered,
                    u32::from(w) * u32::from(h),
                    "{w}x{h} {bp:?} {session}: no gap"
                );
                for (i, (_, a)) in all.iter().enumerate() {
                    assert_eq!(a.intersection(area), *a, "{w}x{h}: inside the body");
                    for (_, b) in &all[i + 1..] {
                        assert_eq!(
                            a.intersection(*b).area(),
                            0,
                            "{w}x{h}: {a:?} overlaps {b:?}"
                        );
                    }
                }
                let has = |t: Tile| all.iter().any(|(x, _)| *x == t);
                assert!(has(Tile::Activity));
                assert_eq!(has(Tile::Network) && has(Tile::Events), session);
            }
        }
    }

    #[test]
    fn the_layout_is_a_grid_of_two_a_row_of_four_or_a_single_column() {
        let at = |w, h, bp| {
            tiles(Rect::new(0, 0, w, h), bp, false)
                .into_iter()
                .filter(|(t, _)| CARDS.contains(t))
                .map(|(_, r)| r)
                .collect::<Vec<_>>()
        };
        let two = at(135, 26, Breakpoint::Two);
        assert_eq!(two[0].y, two[1].y);
        assert_eq!(two[2].y, two[0].bottom());
        assert_eq!(two[1].x, two[0].right());
        assert_eq!(two[0].height, two[1].height);
        assert!(two[0].width.abs_diff(two[1].width) <= 1, "equal boxes");
        let four = at(160, 40, Breakpoint::Full);
        assert!(
            four.iter()
                .all(|r| r.y == four[0].y && r.height == four[0].height)
        );
        assert_eq!(four[3].right(), 160);
        let one = at(100, 30, Breakpoint::Compact);
        assert!(one.iter().all(|r| r.x == 0 && r.width == 100));
        assert!(one.windows(2).all(|p| p[1].y == p[0].bottom()));
    }

    #[test]
    fn every_size_and_depth_lays_out_inside_the_area_and_long_text_ends_in_an_ellipsis() {
        let snap = live_host();
        let e = env();
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            for (w, h) in [
                (80u16, 24u16),
                (100, 30),
                (120, 40),
                (160, 50),
                (220, 60),
                (36, 6),
                (50, 10),
            ] {
                for s in [None, Some(&snap)] {
                    let mut u = ui(&e, s, Rect::new(0, 0, w, h));
                    u.theme = Theme::new(depth);
                    let mut v = OverviewView::new(e.epoch);
                    v.git = Some(Err(
                        "a very long reason the repository could not be read that goes on and on past the edge of any box"
                            .into(),
                    ));
                    let later = Ui {
                        now: e.epoch + Duration::from_secs(2),
                        ..u
                    };
                    let mut term = Terminal::new(TestBackend::new(w + 2, h + 2)).unwrap();
                    term.draw(|f| {
                        v.draw(f, Rect::new(1, 1, w, h), &later);
                    })
                    .unwrap();
                    let b = term.backend().buffer();
                    for y in 0..h + 2 {
                        for x in 0..w + 2 {
                            if x == 0 || y == 0 || x == w + 1 || y == h + 1 {
                                assert_eq!(
                                    b[(x, y)].symbol(),
                                    " ",
                                    "{depth:?} {w}x{h} spilled at {x},{y}"
                                );
                            }
                        }
                    }
                    if w == 80 && h == 24 {
                        let text: String = (0..h + 2)
                            .map(|y| (0..w + 2).map(|x| b[(x, y)].symbol()).collect::<String>())
                            .collect();
                        assert!(
                            text.contains('…'),
                            "{depth:?}: a long line is cut with an ellipsis"
                        );
                    }
                }
            }
        }
        let u = ui(&e, None, Rect::new(0, 0, 100, 30));
        let mut v = OverviewView::new(e.epoch);
        assert!(screen(&mut v, &u, 100, 30).contains("nothing has changed yet"));
    }

    fn placed(v: &OverviewView, tile: Tile) -> Rect {
        v.placed
            .iter()
            .find(|(t, _)| *t == tile)
            .map(|(_, r)| *r)
            .expect("the section is laid out")
    }

    #[test]
    fn the_two_column_grid_has_equal_boxes_with_their_meta_in_the_border_and_activity_below() {
        let e = env();
        let (w, h) = (135u16, 26u16);
        let u = ui(&e, None, Rect::new(0, 0, w, h));
        let mut v = OverviewView::new(e.epoch);
        let s = screen(&mut v, &u, w, h);
        let (sync, git) = (placed(&v, Tile::Sync), placed(&v, Tile::Git));
        let (builds, cloud) = (placed(&v, Tile::Builds), placed(&v, Tile::Cloud));
        let act = placed(&v, Tile::Activity);
        assert_eq!((sync.y, git.y), (0, 0));
        assert_eq!((builds.y, cloud.y), (sync.bottom(), sync.bottom()));
        assert_eq!(act.y, builds.bottom(), "activity follows the grid:\n{s}");
        assert_eq!(act.bottom(), h, "activity takes the rest:\n{s}");
        assert_eq!(act.width, w);
        let top = s.lines().next().unwrap();
        assert!(
            top.starts_with("╭─ Sync") && top.contains("not syncing") && top.contains("Git"),
            "titles and meta sit in the top border:\n{s}"
        );
        assert!(
            s.lines()
                .any(|l| l.contains("Activity") && l.contains("utc")),
            "{s}"
        );
    }

    #[test]
    fn a_short_box_keeps_its_first_lines_and_nothing_scrolls() {
        let e = env();
        let mut v = OverviewView::new(e.epoch);
        v.git = Some(Ok(status()));
        v.pr = Some(Some(pr()));
        let u = ui(&e, None, Rect::new(0, 0, 60, 21));
        let s = screen(&mut v, &u, 60, 21);
        assert!(
            s.contains("main → origin/main"),
            "the first line stays:\n{s}"
        );
        assert!(
            v.placed.iter().all(|(_, r)| r.bottom() <= 21),
            "{:?}",
            v.placed
        );
    }

    #[test]
    fn the_focused_box_takes_the_accent_border() {
        let e = env();
        let u = ui(&e, None, Rect::new(0, 0, 120, 30));
        let mut v = OverviewView::new(e.epoch);
        let later = Ui {
            now: e.epoch + Duration::from_secs(2),
            ..u
        };
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| {
            v.draw(f, Rect::new(0, 0, 120, 30), &later);
        })
        .unwrap();
        let b = term.backend().buffer();
        let sync = placed(&v, Tile::Sync);
        let git = placed(&v, Tile::Git);
        let t = Theme::new(Depth::True);
        assert_eq!(b[(sync.x, sync.y)].style().fg, t.accent.fg);
        assert_eq!(b[(git.x, git.y)].style().fg, t.faint.fg);
        assert_ne!(t.accent.fg, t.faint.fg);
    }

    #[test]
    fn nothing_is_scheduled_while_still_or_unfocused() {
        let e = env();
        let mut u = ui(&e, None, Rect::new(0, 0, 100, 24));
        let v = OverviewView::new(e.epoch);
        assert_eq!(v.deadline(&u), None);
        u.focused = false;
        assert_eq!(v.deadline(&u), None);
    }
}
