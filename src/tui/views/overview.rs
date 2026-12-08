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
        ds::{
            self, Enter, FocusLine, MARGIN, Page as Scroll, Row, ellipsize, empty, gauge2, place,
            put, rule_of, section, spark, str_width,
        },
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
const PAGE_ID: u8 = 0;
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
        ("Overview", "pgup pgdn", "scroll the page"),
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

// grid columns for a page width
fn cols_for(w: u16) -> usize {
    if w >= 150 {
        4
    } else if w >= 76 {
        2
    } else {
        1
    }
}

// the rows a section's header (title and rule) takes above its body
const HEAD_ROWS: u16 = 2;
// how many body lines a section may show, from all of them down to the first
const LINE_CAPS: [usize; 3] = [usize::MAX, 2, 1];

// the height of a stack of grid rows with the gaps between them
fn stack_h(rows: &[Row<Tile>]) -> u16 {
    let gaps = rows.len().saturating_sub(1) as u16 * ds::ROW_GAP;
    rows.iter().map(|r| r.min).sum::<u16>() + gaps
}

// the rows of the grid: the four area sections first (each as tall as its content, `need` in `CARDS` order), the
// session's network and events while one runs, then activity, which takes what is left
fn rows_for(cols: usize, session: bool, peers: u16, need: [u16; 4]) -> Vec<Row<Tile>> {
    let r = |cells: Vec<(Tile, usize)>, min: u16, grow: u16| Row { cells, min, grow };
    let net_h = 2 + peers.max(1) + 1;
    let [sync, git, builds, cloud] = need;
    let mut v = match cols {
        4 => vec![r(
            vec![
                (Tile::Sync, 1),
                (Tile::Git, 1),
                (Tile::Builds, 1),
                (Tile::Cloud, 1),
            ],
            need.into_iter().max().unwrap_or(0),
            0,
        )],
        2 => vec![
            r(vec![(Tile::Sync, 1), (Tile::Git, 1)], sync.max(git), 0),
            r(
                vec![(Tile::Builds, 1), (Tile::Cloud, 1)],
                builds.max(cloud),
                0,
            ),
        ],
        _ => vec![
            r(vec![(Tile::Sync, 1)], sync, 0),
            r(vec![(Tile::Git, 1)], git, 0),
            r(vec![(Tile::Builds, 1)], builds, 0),
            r(vec![(Tile::Cloud, 1)], cloud, 0),
        ],
    };
    if session {
        match cols {
            4 => v.push(r(
                vec![(Tile::Network, 2), (Tile::Events, 2)],
                net_h.max(7),
                0,
            )),
            _ => {
                v.push(r(vec![(Tile::Network, cols)], net_h, 0));
                v.push(r(vec![(Tile::Events, cols)], 7, 0));
            }
        }
    }
    v.push(r(vec![(Tile::Activity, cols)], 5, 1));
    v
}

type Spans = Vec<(String, Style)>;

fn put_spans(buf: &mut Buffer, x: u16, y: u16, right: u16, spans: &Spans) {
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
    page: Scroll,
    canvas: Buffer,
    line: FocusLine,
    enter: Enter,
    follow: bool,
    // sections as last laid out, in canvas coordinates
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
            page: Scroll::new(now),
            canvas: Buffer::default(),
            line: FocusLine::new(now),
            enter: Enter::default(),
            follow: false,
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
        self.follow = true;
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
            crate::proto::hs::Role::Guest => ("join", "peers"),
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

    // the height a section needs for its header and at most `cap` lines; the cloud section adds its usage gauges
    fn card_need(&self, tile: Tile, ui: &Ui, cap: usize) -> u16 {
        let lines = self.lines(tile, ui, &ui.theme).len().clamp(1, cap);
        let gauges = if tile == Tile::Cloud && self.cloud.as_ref().is_some_and(|s| s.me.is_some()) {
            match cap {
                3.. => 4,
                2 => 2,
                _ => 0,
            }
        } else {
            0
        };
        HEAD_ROWS + (lines + gauges) as u16
    }

    fn meta(&self, tile: Tile, ui: &Ui) -> String {
        match tile {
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
            Tile::Builds if ui.runs.active() > 0 => "running".to_owned(),
            Tile::Network => self
                .snap(ui)
                .map(|s| format!("{} connections", s.peers.len()))
                .unwrap_or_default(),
            Tile::Events => format!("{} logged", self.tel.events.len()),
            Tile::Activity => "utc".to_owned(),
            _ => String::new(),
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
                if self.page.key(k, ui.now, ui.motion) {
                    return true;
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
                (MouseEventKind::ScrollDown | MouseEventKind::ScrollUp, _) => {
                    self.page.wheel(m.kind, ui.now, ui.motion)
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
        let m = MARGIN.min(area.width / 8);
        let page = Rect::new(
            area.x + m,
            area.y,
            area.width.saturating_sub(2 * m),
            area.height,
        );
        let session = self.snap(ui).is_some();
        let peers = self.snap(ui).map_or(0, |s| s.peers.len() as u16);
        // lay out once to learn the height, then again at the width the scrollbar leaves
        let cols = cols_for(page.width);
        // sections drop their later lines, tier by tier, until the grid fits; a page that scrolls anyway keeps them all
        let rows_at = |cap: usize| {
            let need = CARDS.map(|c| self.card_need(c, ui, cap));
            rows_for(cols, session, peers, need)
        };
        let rows = LINE_CAPS
            .iter()
            .map(|&cap| rows_at(cap))
            .find(|rows| stack_h(rows) <= page.height)
            .unwrap_or_else(|| rows_at(LINE_CAPS[0]));
        let (mut placed, mut total) = place(page.x, 0, page.width, cols, &rows, page.height);
        let w = Scroll::inner_width(page, total);
        if w != page.width {
            (placed, total) = place(page.x, 0, w, cols, &rows, page.height);
        }
        self.page.measure(page.height, total, now);
        self.placed.clear();
        self.placed.extend(placed.iter().map(|p| (p.tile, p.rect)));
        let focus = self.focused_tile();
        let focus_rect = self
            .placed
            .iter()
            .find(|(tl, _)| *tl == focus)
            .map(|(_, r)| *r);
        if self.follow {
            if let Some(r) = focus_rect {
                self.page.follow(r.y, r.bottom(), now, ui.motion);
            }
            self.follow = false;
        }
        let mut canvas = std::mem::take(&mut self.canvas);
        canvas.resize(Rect::new(page.x, 0, w.max(1), total.max(1)));
        canvas.reset();
        for (tile, r) in &self.placed {
            let focused = CARDS
                .iter()
                .position(|c| c == tile)
                .map(|i| self.ring[i].value(now));
            let body = section(&mut canvas, *r, tile.title(), &self.meta(*tile, ui), &t);
            if focused.is_some_and(|p| p > 0.5) {
                put(
                    &mut canvas,
                    r.x,
                    r.y,
                    &ds::fit(&t, tile.title(), usize::from(r.width)),
                    r.right(),
                    t.accent.patch(t.bold),
                );
            }
            self.draw_tile(&mut canvas, *tile, body, ui);
        }
        self.page.blit(f.buffer_mut(), page, &canvas, now, &t);
        self.canvas = canvas;
        for (k, (tile, r)) in self.placed.iter().enumerate() {
            if let Some(sr) = self.page.on_screen(*r, page, now) {
                map.part(sr);
                if let Some(i) = CARDS.iter().position(|c| c == tile) {
                    map.push(
                        sr,
                        HitId::Row {
                            list: CARD_LIST,
                            index: i,
                        },
                    );
                }
                ds::appear(
                    f.buffer_mut(),
                    sr,
                    self.enter.at(k, now, ui.motion),
                    ui.motion,
                    &t,
                );
            }
        }
        if let Some(r) = focus_rect
            && let Some(sr) = self.page.on_screen(rule_of(r), page, now)
        {
            self.line.to(sr, now, ui.motion);
        }
        self.line.draw(f.buffer_mut(), page, now, &t);
        map.regions.insert(0, (page, HitId::Scroll(PAGE_ID)));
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
            || self.page.moving(now)
            || self.line.moving(now)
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
        if self.page.overflows() {
            keys.push(("pgup pgdn", "scroll"));
        }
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
        let u = ui(&e, None, Rect::new(0, 0, 100, 24));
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
        let s = screen(&mut v, &u, 100, 24);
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
        assert!(!s.contains('╭'), "open sections, no boxes:\n{s}");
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
        let u = ui(&e, None, Rect::new(0, 0, 100, 30));
        let mut v = OverviewView::new(e.epoch);
        let mut fx = Fx::new(1);
        screen(&mut v, &u, 100, 30);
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
        assert!(!v.update(&Msg::Mouse(m, Some(HitId::Scroll(0))), &u, &mut fx));
        screen(&mut v, &u, 100, 12);
        let wheel = ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::ScrollDown,
            ..m
        };
        assert!(
            v.update(&Msg::Mouse(wheel, Some(HitId::Scroll(0))), &u, &mut fx),
            "a page taller than the window scrolls"
        );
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
    fn the_grid_takes_one_two_or_four_columns_and_activity_grows() {
        assert_eq!(cols_for(60), 1);
        assert_eq!(cols_for(96), 2);
        assert_eq!(cols_for(156), 4);
        let need = [5, 5, 3, 7];
        let rows = rows_for(2, false, 0, need);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.last().map(|r| r.grow), Some(1));
        assert_eq!(
            rows.iter().map(|r| r.min).collect::<Vec<_>>(),
            [5, 7, 5],
            "a row is as tall as its tallest section, the activity keeps its least"
        );
        let with = rows_for(4, true, 3, need);
        assert!(
            with.iter()
                .any(|r| r.cells.iter().any(|(t, _)| *t == Tile::Network))
        );
        let (placed, _) = place(0, 0, 156, 4, &with, 40);
        let top: Vec<u16> = placed
            .iter()
            .filter(|p| p.row == 0)
            .map(|p| p.rect.y)
            .collect();
        assert!(
            top.iter().all(|y| *y == top[0]),
            "section tops align in a row"
        );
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
                        "a very long reason the repository could not be read that goes on and on"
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
    fn sections_are_as_tall_as_their_content_and_activity_fills_the_rest() {
        let e = env();
        for (w, h) in [(120u16, 34u16), (100, 30)] {
            let u = ui(&e, None, Rect::new(0, 0, w, h));
            let mut v = OverviewView::new(e.epoch);
            let s = screen(&mut v, &u, w, h);
            let cloud = placed(&v, Tile::Cloud);
            let act = placed(&v, Tile::Activity);
            assert_eq!(
                act.y,
                cloud.bottom() + ds::ROW_GAP,
                "{w}x{h}: activity follows the cards with one gap:\n{s}"
            );
            assert_eq!(act.bottom(), h, "{w}x{h}: activity takes the rest:\n{s}");
            assert_eq!(
                cloud.height, 3,
                "{w}x{h}: a one-line section has no filler rows"
            );
            let lines: Vec<&str> = s.lines().collect();
            let line_of = |needle: &str| lines.iter().position(|l| l.contains(needle)).unwrap();
            assert_eq!(
                line_of("Activity"),
                line_of("asking proj cloud") + 2,
                "{w}x{h}: no blank run between the last card and activity:\n{s}"
            );
        }
    }

    #[test]
    fn short_pages_drop_secondary_lines_before_they_would_scroll() {
        let e = env();
        let full = Rect::new(0, 0, 60, 40);
        let mut loaded = OverviewView::new(e.epoch);
        loaded.git = Some(Ok(status()));
        loaded.pr = Some(Some(pr()));
        let u = ui(&e, None, full);
        let tall = screen(&mut loaded, &u, 60, 40);
        assert!(
            tall.contains("PR #42") && tall.contains("1 unstaged"),
            "{tall}"
        );
        let mut v = OverviewView::new(e.epoch);
        v.git = loaded.git.clone();
        v.pr = loaded.pr.clone();
        let u = ui(&e, None, Rect::new(0, 0, 60, 21));
        let s = screen(&mut v, &u, 60, 21);
        assert!(!v.page.overflows(), "the grid fits without scrolling:\n{s}");
        assert!(
            s.contains("main → origin/main"),
            "the first line stays:\n{s}"
        );
        assert!(
            !s.contains("PR #42"),
            "the secondary lines went first:\n{s}"
        );
        assert!(
            v.placed.iter().all(|(_, r)| r.bottom() <= 21),
            "{:?}",
            v.placed
        );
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
