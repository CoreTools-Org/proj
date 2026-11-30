// the reducer works on `Ev` and emits `Act`; the `View` impl at the bottom adapts it to the app shell
mod draw;
mod edit;
mod hub;
mod hubdraw;
mod rail;
#[cfg(test)]
mod tests;

use self::edit::{Field, Form, FormOut, Purpose};
use crate::git::{
    Branch, FileDiff, GitError, GitReq, GitResp, LogRow, Stash, Status,
    forge::{
        ForgeReq, ForgeResp, MergeHow, NewPr, PrDetail, PrFilter, PrState, PrStateFilter,
        PrSummary, PrWho, ReviewKind,
    },
    op_name,
    patch::{Dir, LineKind},
};
use crate::proto::hs::Role;
use crate::tui::{
    GitUi, UiCmd, UiSnapshot,
    anim::{self, FRAME, SPIN},
    app::{
        chrome::{HeaderStatus, Seg, Tone},
        msg::{Data, Effect, Fx, Hint, HitId, HitMap, Msg, Toast, Ui},
    },
    diff::LINE_CHARS_MAX,
    theme::Theme,
    view::clean,
    views::View,
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::{Frame, layout::Rect};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

const DEBOUNCE: Duration = Duration::from_millis(300);
const DETAIL_DELAY: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_secs(15);
const STALE_PR: Duration = Duration::from_secs(60);
const GLIDE: Duration = Duration::from_millis(120);
const FOCUS: Duration = Duration::from_millis(160);
const SLIDE: Duration = Duration::from_millis(240);
const LOG_PAGE: usize = 200;
const LOG_PREFETCH: usize = 20;
const DISP_MAX: usize = 5_000;
const SUBJECT_MAX: usize = 72;
const FILTERS: [PrFilter; 6] = [
    PrFilter {
        state: PrStateFilter::Open,
        who: PrWho::Anyone,
    },
    PrFilter {
        state: PrStateFilter::Open,
        who: PrWho::Mine,
    },
    PrFilter {
        state: PrStateFilter::Open,
        who: PrWho::ReviewRequested,
    },
    PrFilter {
        state: PrStateFilter::Closed,
        who: PrWho::Anyone,
    },
    PrFilter {
        state: PrStateFilter::Merged,
        who: PrWho::Anyone,
    },
    PrFilter {
        state: PrStateFilter::All,
        who: PrWho::Anyone,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Status,
    Log,
    Branches,
    Stash,
    Prs,
    Issues,
    Actions,
    Releases,
    Review,
}

impl Tab {
    // the git group: `<` and `>` cycle through it
    pub const ALL: [Tab; 5] = [Tab::Status, Tab::Log, Tab::Branches, Tab::Stash, Tab::Prs];
    // the GitHub group, reached with I W E V; `<` and `>` cycle through it while it is open
    pub const HUB: [Tab; 4] = [Tab::Issues, Tab::Actions, Tab::Releases, Tab::Review];
    pub const EVERY: [Tab; 9] = [
        Tab::Status,
        Tab::Log,
        Tab::Branches,
        Tab::Stash,
        Tab::Prs,
        Tab::Issues,
        Tab::Actions,
        Tab::Releases,
        Tab::Review,
    ];

    // the rail's two groups, in rail order
    pub const LOCAL: [Tab; 4] = [Tab::Status, Tab::Log, Tab::Branches, Tab::Stash];
    pub const GITHUB: [Tab; 5] = [
        Tab::Prs,
        Tab::Issues,
        Tab::Actions,
        Tab::Releases,
        Tab::Review,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Status => "Status",
            Tab::Log => "Log",
            Tab::Branches => "Branches",
            Tab::Stash => "Stash",
            Tab::Prs => "#PRs",
            Tab::Issues => "Issues",
            Tab::Actions => "Actions",
            Tab::Releases => "Releases",
            Tab::Review => "Review",
        }
    }

    // the name in the full rail
    pub fn rail_label(self) -> &'static str {
        match self {
            Tab::Prs => "Pull requests",
            Tab::Review => "Threads",
            t => t.label(),
        }
    }

    // the key that jumps here; the slim rail shows it in place of the name
    pub fn key(self) -> &'static str {
        match self {
            Tab::Status => "S",
            Tab::Log => "L",
            Tab::Branches => "B",
            Tab::Stash => "T",
            Tab::Prs => "#",
            Tab::Issues => "I",
            Tab::Actions => "W",
            Tab::Releases => "E",
            Tab::Review => "V",
        }
    }

    // position in `EVERY`, which is what `Hit::Tab` carries
    pub fn index(self) -> usize {
        Self::EVERY.iter().position(|t| *t == self).unwrap_or(0)
    }

    pub fn is_hub(self) -> bool {
        Self::HUB.contains(&self)
    }
}

// tab cycles them in this order
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Rail,
    List,
    Detail,
}

impl Pane {
    // where the focus glide rests for this pane
    fn at(self) -> f32 {
        match self {
            Pane::Rail => 0.0,
            Pane::List => 1.0,
            Pane::Detail => 2.0,
        }
    }

    fn next(self, back: bool) -> Self {
        match (self, back) {
            (Pane::Rail, false) | (Pane::Detail, true) => Pane::List,
            (Pane::List, false) | (Pane::Rail, true) => Pane::Detail,
            (Pane::Detail, false) | (Pane::List, true) => Pane::Rail,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Err,
}

// what the view asks the shell to do
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Git(GitReq),
    Forge(ForgeReq),
    Toast(Level, String),
    OpenUrl(String),
    Clipboard(String),
    ReleaseClaim,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Tab(usize),
    Row(usize),
    Rail,
    List,
    Detail,
}

// what the session lets this view write, and the banner that explains it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    pub write: Result<(), String>,
    pub banner: Option<(Level, String)>,
    pub held: bool,
}

impl Access {
    pub fn open() -> Self {
        Self {
            write: Ok(()),
            banner: None,
            held: false,
        }
    }

    // `snap` is None when no session runs in this process: the user's own checkout
    pub fn from_session(snap: Option<&UiSnapshot>) -> Self {
        let Some(s) = snap else {
            return Self::open();
        };
        match (s.role, &s.git) {
            (Role::Host, _) => Self::open(),
            (Role::Guest, GitUi::Off) => Self {
                write: Err("commits are made on the host".to_owned()),
                banner: Some((
                    Level::Warn,
                    "read-only: commits are made on the host".to_owned(),
                )),
                held: false,
            },
            (Role::Guest, GitUi::Busy(name)) => {
                let why = format!("git claim held by {name}");
                Self {
                    write: Err(why.clone()),
                    banner: Some((Level::Warn, why)),
                    held: false,
                }
            }
            (Role::Guest, GitUi::Held) => Self {
                write: Ok(()),
                banner: Some((Level::Ok, "you hold the git claim · g release".to_owned())),
                held: true,
            },
            (Role::Guest, GitUi::Free) => Self::open(),
        }
    }
}

pub struct Ctx {
    pub theme: Theme,
    pub now: Instant,
    pub epoch: Instant,
    pub wall_ms: u64,
    pub focused: bool,
    // generation the shell stamps on requests emitted during this update
    pub generation: u64,
    pub access: Access,
    // ui.motion: anything but full jumps instead of easing
    pub motion: crate::settings::Motion,
}

impl Ctx {
    // the duration an ease runs for under the motion setting
    pub fn dur(&self, d: Duration) -> Duration {
        if self.motion == crate::settings::Motion::Full {
            d
        } else {
            Duration::ZERO
        }
    }
}

pub enum Ev<'a> {
    Key(KeyEvent),
    Click(Hit),
    Wheel(Hit, i32),
    Paste(&'a str),
    Shown,
    Hidden,
    Focus(bool),
    Git(u64, &'a GitResp),
    Forge(u64, &'a ForgeResp),
    Feed,
    Tick,
}

// a value that glides to a target; settles exactly on it
#[derive(Clone, Copy, Debug)]
struct Ease {
    from: f32,
    to: f32,
    start: Instant,
    dur: Duration,
}

impl Ease {
    fn new(v: f32, now: Instant) -> Self {
        Self {
            from: v,
            to: v,
            start: now,
            dur: GLIDE,
        }
    }

    fn set(&mut self, to: f32, now: Instant, dur: Duration) {
        if dur.is_zero() {
            *self = Self {
                from: to,
                to,
                start: now,
                dur: GLIDE,
            };
            return;
        }
        if (to - self.to).abs() > f32::EPSILON {
            self.from = self.value(now);
            self.to = to;
            self.start = now;
            self.dur = dur;
        }
    }

    fn value(&self, now: Instant) -> f32 {
        self.from
            + (self.to - self.from) * anim::ease_out(anim::progress(self.start, now, self.dur))
    }

    fn moving(&self, now: Instant) -> bool {
        (self.from - self.to).abs() > f32::EPSILON && now < self.start + self.dur
    }
}

#[derive(Clone, Copy, Debug)]
struct Nav {
    sel: usize,
    top: usize,
    bar: Ease,
}

impl Nav {
    fn new(now: Instant) -> Self {
        Self {
            sel: 0,
            top: 0,
            bar: Ease::new(0.0, now),
        }
    }

    // keeps the selection inside a window of `h` rows
    fn fit(&mut self, h: usize) {
        if h == 0 {
            return;
        }
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + h {
            self.top = self.sel + 1 - h;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sect {
    Conflicts,
    Staged,
    Unstaged,
    Untracked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Head(Sect, usize),
    File(Sect, usize),
}

fn rows_of(st: &Status) -> Vec<Row> {
    let mut rows = Vec::new();
    let sections = [
        (Sect::Conflicts, st.conflicted.len()),
        (Sect::Staged, st.staged.len()),
        (Sect::Unstaged, st.unstaged.len()),
        (Sect::Untracked, st.untracked.len()),
    ];
    for (s, n) in sections {
        if n > 0 {
            rows.push(Row::Head(s, n));
            rows.extend((0..n).map(|i| Row::File(s, i)));
        }
    }
    rows
}

fn path_of(st: &Status, s: Sect, i: usize) -> &str {
    match s {
        Sect::Conflicts => &st.conflicted[i],
        Sect::Staged => &st.staged[i].path,
        Sect::Unstaged => &st.unstaged[i].path,
        Sect::Untracked => &st.untracked[i],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiffKey {
    path: String,
    staged: bool,
    untracked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DKind {
    Meta,
    File,
    Hunk,
    Add,
    Del,
    Ctx,
    Note,
}

#[derive(Clone, Debug)]
pub(super) struct Disp {
    kind: DKind,
    text: String,
    // hunk and line indices inside the file diff
    hunk: usize,
    line: usize,
}

fn clean_line(s: &str) -> String {
    clean(&s.replace('\t', "    ").replace('\r', ""), LINE_CHARS_MAX)
}

// a scrollable flattened diff
#[derive(Default)]
pub(super) struct Pager {
    disp: Vec<Disp>,
    starts: Vec<usize>,
    scroll: usize,
    cur: usize,
}

impl Pager {
    fn from_files(files: &[FileDiff], headers: bool) -> Self {
        let mut p = Self::default();
        for f in files {
            for m in &f.meta {
                p.push(DKind::Meta, m, usize::MAX, 0);
            }
            if headers && !f.path.is_empty() {
                let t = format!("{}  +{} −{}", f.path, f.added, f.removed);
                p.push(DKind::File, &t, usize::MAX, 0);
            }
            for (hi, h) in f.hunks.iter().enumerate() {
                p.starts.push(p.disp.len());
                p.push(DKind::Hunk, &h.header, hi, 0);
                for (li, l) in h.lines.iter().enumerate() {
                    let kind = match l.kind {
                        LineKind::Add => DKind::Add,
                        LineKind::Del => DKind::Del,
                        LineKind::Context => DKind::Ctx,
                    };
                    p.push(kind, &l.text, hi, li);
                }
            }
            if f.hunks.is_empty()
                && let Some(n) = &f.note
            {
                p.push(DKind::Note, n, usize::MAX, 0);
            }
            if p.disp.len() >= DISP_MAX {
                p.push(
                    DKind::Note,
                    "the rest of this diff is not shown",
                    usize::MAX,
                    0,
                );
                break;
            }
        }
        p
    }

    fn push(&mut self, kind: DKind, text: &str, hunk: usize, line: usize) {
        if self.disp.len() <= DISP_MAX {
            self.disp.push(Disp {
                kind,
                text: clean_line(text),
                hunk,
                line,
            });
        }
    }

    fn scroll_by(&mut self, delta: isize, h: usize) {
        let max = self.disp.len().saturating_sub(h.max(1));
        self.scroll = self.scroll.saturating_add_signed(delta).min(max);
        self.sync_hunk();
    }

    // the hunk the top of the pane is in
    fn sync_hunk(&mut self) {
        self.cur = self
            .starts
            .iter()
            .rposition(|s| *s <= self.scroll)
            .unwrap_or(0);
    }

    fn goto_hunk(&mut self, i: usize) {
        if self.starts.is_empty() {
            return;
        }
        self.cur = i.min(self.starts.len() - 1);
        self.scroll = self.starts[self.cur];
    }
}

#[derive(Clone, Copy, Debug)]
struct LineSel {
    cursor: usize,
    anchor: usize,
}

// what the side pager holds; the stash time and the branch tip make a moved stash or branch load again
#[derive(Clone, Debug, PartialEq, Eq)]
enum SideKey {
    Commit(String),
    Stash(usize, i64),
    Branch(String, String),
    Patch(u64),
}

#[derive(Default)]
struct Gens {
    status: u64,
    diff: u64,
    branches: u64,
    log: u64,
    show: u64,
    stashes: u64,
    remote: u64,
    fcur: u64,
    flist: u64,
    fdetail: u64,
    fdiff: u64,
}

// issues, actions, releases and review threads
use self::hub::HubState;

struct Confirm {
    title: String,
    body: String,
    yes: Vec<Act>,
}

struct Card {
    title: String,
    lines: Vec<String>,
    scroll: usize,
    level: Level,
}

enum Overlay {
    Form(Form),
    Confirm(Confirm),
    Card(Card),
}

#[derive(Clone, Default)]
struct Draft {
    msg: String,
    amend: bool,
    sign: bool,
}

struct LogState {
    rows: Vec<LogRow>,
    more: bool,
    commits: usize,
    loading: bool,
    loaded: bool,
    // the next answer replaces the rows instead of appending a page
    reset: bool,
    nav: Nav,
}

struct Prs {
    list: Vec<PrSummary>,
    filter: usize,
    loaded: Option<Instant>,
    loading: bool,
    nav: Nav,
    detail: Option<PrDetail>,
    detail_at: Option<(Instant, u64)>,
    dscroll: usize,
    patch: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForgeState {
    Unknown,
    Ready,
    Off(String),
}

pub struct GitView {
    tab: Tab,
    pane: Pane,
    shown: bool,
    gens: Gens,
    status: Option<Status>,
    status_err: Option<String>,
    not_repo: bool,
    loading_status: bool,
    rows: Vec<Row>,
    nav: Nav,
    sel_key: Option<(Sect, String)>,
    diff_key: Option<DiffKey>,
    diff_file: Option<FileDiff>,
    diff_loading: bool,
    diff: Pager,
    lines: Option<LineSel>,
    log: LogState,
    side: Pager,
    side_title: String,
    side_loading: bool,
    side_key: Option<SideKey>,
    // a side request waiting for the selection to rest
    side_at: Option<(Instant, SideKey)>,
    // how far the detail has slid over the list in a single-pane layout
    side_open: Ease,
    branches: Vec<Branch>,
    br_rows: Vec<Option<usize>>,
    br_nav: Nav,
    br_filter: String,
    br_loaded: bool,
    stashes: Vec<Stash>,
    st_nav: Nav,
    st_loaded: bool,
    prs: Prs,
    forge: ForgeState,
    remote: Option<Option<String>>,
    current_pr: Option<PrSummary>,
    pending: Vec<&'static str>,
    fpending: Vec<&'static str>,
    overlay: Option<Overlay>,
    draft: Draft,
    focus: Ease,
    refresh_at: Option<Instant>,
    poll_at: Option<Instant>,
    view_h: usize,
    last_delete: Option<String>,
    hub: HubState,
}

impl Default for GitView {
    fn default() -> Self {
        Self::new()
    }
}

// text from git and forges is untrusted: nothing that moves the cursor or flips direction gets through
fn say(out: &mut Vec<Act>, level: Level, text: impl Into<String>) {
    let text: String = text.into();
    out.push(Act::Toast(level, clean(&text, 300)));
}

fn first_line(s: &str) -> String {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned()
}

// the line of git's output that holds one of `keys`
fn outcome_line(text: &str, keys: &[&str]) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| keys.iter().any(|k| l.contains(k)))
        .map(str::to_owned)
}

// an action that changes the repository or talks to its remote, which needs write access
fn writes(a: &Act) -> bool {
    match a {
        Act::Git(r) => !matches!(
            r,
            GitReq::Status
                | GitReq::Diff { .. }
                | GitReq::Branches
                | GitReq::Log { .. }
                | GitReq::Show { .. }
                | GitReq::StashList
                | GitReq::StashShow { .. }
                | GitReq::Remote
                | GitReq::Cancel
        ),
        _ => false,
    }
}

fn char_of(k: &KeyEvent) -> Option<char> {
    match k.code {
        KeyCode::Char(c)
            if !k
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    }
}

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "Git",
            "S L B T #",
            "status, log, branches, stash, pull requests",
        ),
        ("Git", "< >", "previous or next sub view"),
        ("Git", "tab", "cycle the rail, the list and the detail pane"),
        (
            "Git",
            "j k enter",
            "rail: move between sub views, open the list",
        ),
        (
            "Git",
            "space",
            "stage or unstage the file, hunk or selected lines",
        ),
        ("Git", "a A", "stage all, unstage all"),
        ("Git", "n N", "next or previous hunk in the diff pane"),
        ("Git", "v", "select lines in the current hunk"),
        ("Git", "d", "discard the file or hunk (asks first)"),
        ("Git", "c C", "commit, amend"),
        ("Git", "p P F", "pull, push, fetch"),
        ("Git", "x", "cancel the running pull, push or fetch"),
        ("Git", "g", "release the git claim you hold"),
        (
            "Git",
            "enter",
            "open the commit, switch the branch, show the stash or PR",
        ),
        ("Git", "D", "delete the branch, drop the stash"),
        (
            "Git",
            "n",
            "branches: new branch from the selected one or the current HEAD",
        ),
        (
            "Git",
            "m b",
            "branches: merge or rebase the selected branch into the current one",
        ),
        ("Git", "R u", "branches: rename, set or unset the upstream"),
        ("Git", "/", "branches: filter by name"),
        (
            "Git",
            "n a o",
            "stash: stash your changes with a message, apply, pop",
        ),
        (
            "Git",
            "o m v O",
            "pull requests: checkout, merge, review, open in the browser",
        ),
        ("Git", "f", "pull requests: cycle the filter"),
        (
            "Git",
            "i t",
            "pull requests: issues linked to the PR, review threads of the PR",
        ),
        (
            "Git",
            "I W E V",
            "issues, actions (workflow runs), releases, review threads",
        ),
        (
            "Git",
            "n c X a l f",
            "issues: new, comment, close or reopen, assign yourself, labels, filter",
        ),
        (
            "Git",
            "w R e X l",
            "actions: watch a run, re-run all, re-run failed, cancel, failed log only",
        ),
        (
            "Git",
            "/ n N",
            "actions log: search, next match, previous match",
        ),
        ("Git", "n", "releases: create from HEAD"),
        (
            "Git",
            "c u a v",
            "review: reply, resolve or reopen a thread, apply the suggestion, submit a review",
        ),
        (
            "Git",
            "O y",
            "issues, runs, releases, threads: open in the browser, copy the link",
        ),
    ]
}

impl GitView {
    pub fn new() -> Self {
        Self::at(Instant::now())
    }

    pub fn at(now: Instant) -> Self {
        Self {
            tab: Tab::Status,
            pane: Pane::List,
            shown: false,
            gens: Gens::default(),
            status: None,
            status_err: None,
            not_repo: false,
            loading_status: false,
            rows: Vec::new(),
            nav: Nav::new(now),
            sel_key: None,
            diff_key: None,
            diff_file: None,
            diff_loading: false,
            diff: Pager::default(),
            lines: None,
            log: LogState {
                rows: Vec::new(),
                more: false,
                commits: 0,
                loading: false,
                loaded: false,
                reset: true,
                nav: Nav::new(now),
            },
            side: Pager::default(),
            side_title: String::new(),
            side_loading: false,
            side_key: None,
            side_at: None,
            side_open: Ease::new(0.0, now),
            branches: Vec::new(),
            br_rows: Vec::new(),
            br_nav: Nav::new(now),
            br_filter: String::new(),
            br_loaded: false,
            stashes: Vec::new(),
            st_nav: Nav::new(now),
            st_loaded: false,
            prs: Prs {
                list: Vec::new(),
                filter: 0,
                loaded: None,
                loading: false,
                nav: Nav::new(now),
                detail: None,
                detail_at: None,
                dscroll: 0,
                patch: false,
            },
            forge: ForgeState::Unknown,
            remote: None,
            current_pr: None,
            pending: Vec::new(),
            fpending: Vec::new(),
            overlay: None,
            draft: Draft::default(),
            focus: Ease::new(Pane::List.at(), now),
            refresh_at: None,
            poll_at: None,
            view_h: 10,
            last_delete: None,
            hub: HubState::new(now),
        }
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn pane(&self) -> Pane {
        self.pane
    }

    fn busy(&self) -> bool {
        !self.pending.is_empty()
            || !self.fpending.is_empty()
            || self.loading_status
            || self.diff_loading
            || self.log.loading
            || self.side_loading
            || self.prs.loading
            || self.hub.busy()
    }

    pub fn backend(&self) -> Option<&crate::git::forge::BackendInfo> {
        self.hub.info.as_ref()
    }

    pub fn latest_run(&self) -> Option<&crate::git::forge::model::RunSummary> {
        self.hub.latest.as_ref()
    }

    fn animating(&self, now: Instant) -> bool {
        self.hub.animating(now)
            || self.focus.moving(now)
            || self.side_open.moving(now)
            || self.nav.bar.moving(now)
            || self.log.nav.bar.moving(now)
            || self.br_nav.bar.moving(now)
            || self.st_nav.bar.moving(now)
            || self.prs.nav.bar.moving(now)
    }

    // the next instant this view changes by itself; None when nothing is going on
    pub fn deadline_core(&self, now: Instant, epoch: Instant, focused: bool) -> Option<Instant> {
        if !focused || !self.shown {
            return None;
        }
        let mut next: Option<Instant> = None;
        let mut at = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        if self.animating(now) {
            at(now + FRAME);
        }
        if self.busy() {
            at(anim::next_spin(epoch, now, SPIN));
        }
        if let Some(t) = self.refresh_at {
            at(t);
        }
        if let Some(t) = self.poll_at {
            at(t);
        }
        if let Some((t, _)) = self.prs.detail_at {
            at(t);
        }
        if let Some((t, _)) = &self.side_at {
            at(*t);
        }
        for t in self.hub.timers() {
            at(t);
        }
        next
    }

    pub fn captures_text(&self) -> bool {
        matches!(&self.overlay, Some(Overlay::Form(f)) if f.captures_text())
    }

    pub fn hint_keys(&self) -> Vec<(&'static str, &'static str)> {
        match &self.overlay {
            Some(Overlay::Form(_)) => {
                return vec![("ctrl-s", "ok"), ("tab", "next field"), ("esc", "close")];
            }
            Some(Overlay::Confirm(_)) => return vec![("y", "yes"), ("n", "no")],
            Some(Overlay::Card(_)) => return vec![("j/k", "scroll"), ("esc", "close")],
            None => {}
        }
        // at most five for the focused pane; the rest live in help
        match (self.tab, self.pane) {
            (_, Pane::Rail) => vec![
                ("j/k", "move"),
                ("↵", "open"),
                ("tab", "pane"),
                ("r", "refresh"),
            ],
            (Tab::Status, Pane::List) => vec![
                ("spc", "stage"),
                ("a", "stage all"),
                ("c", "commit"),
                ("P", "push"),
                ("tab", "pane"),
            ],
            (Tab::Status, Pane::Detail) if self.lines.is_some() => {
                vec![("spc", "stage lines"), ("j/k", "extend"), ("v", "done")]
            }
            (Tab::Status, Pane::Detail) => {
                vec![
                    ("spc", "stage hunk"),
                    ("v", "lines"),
                    ("d", "discard"),
                    ("n/N", "hunk"),
                    ("tab", "pane"),
                ]
            }
            (Tab::Log, Pane::List) => vec![("↵", "open"), ("y", "copy hash"), ("tab", "pane")],
            (Tab::Log, _) => vec![("j/k", "scroll"), ("esc", "back"), ("tab", "pane")],
            (Tab::Branches, _) => vec![
                ("↵", "switch"),
                ("n", "new"),
                ("m", "merge"),
                ("b", "rebase"),
                ("D", "delete"),
            ],
            (Tab::Stash, _) => vec![
                ("↵", "show"),
                ("n", "stash"),
                ("a", "apply"),
                ("o", "pop"),
                ("D", "drop"),
            ],
            (Tab::Prs, _) => vec![
                ("↵", "detail"),
                ("o", "checkout"),
                ("v", "review"),
                ("O", "browser"),
                ("f", "filter"),
            ],
            (hub, _) => self.hub_hints(hub),
        }
    }

    fn git(&mut self, cx: &Ctx, out: &mut Vec<Act>, req: GitReq) {
        match &req {
            GitReq::Status => {
                self.gens.status = cx.generation;
                self.loading_status = self.status.is_none();
            }
            GitReq::Diff { .. } => self.gens.diff = cx.generation,
            GitReq::Branches => self.gens.branches = cx.generation,
            GitReq::Log { .. } => self.gens.log = cx.generation,
            GitReq::Show { .. } | GitReq::StashShow { .. } => self.gens.show = cx.generation,
            GitReq::StashList => self.gens.stashes = cx.generation,
            GitReq::Remote => self.gens.remote = cx.generation,
            GitReq::Cancel => {}
            other => self.pending.push(op_name(other)),
        }
        out.push(Act::Git(req));
    }

    fn forge_req(&mut self, cx: &Ctx, out: &mut Vec<Act>, req: ForgeReq) {
        match &req {
            ForgeReq::Current { .. } => self.gens.fcur = cx.generation,
            ForgeReq::List(_) => {
                self.gens.flist = cx.generation;
                self.prs.loading = true;
            }
            ForgeReq::Detail(_) => self.gens.fdetail = cx.generation,
            ForgeReq::Diff(_) => {
                self.gens.fdiff = cx.generation;
                self.side_loading = true;
            }
            ForgeReq::Create(_) => self.fpending.push("create"),
            ForgeReq::Merge { .. } => self.fpending.push("merge"),
            ForgeReq::Review { .. } => self.fpending.push("review"),
            ForgeReq::Refresh => {
                self.gens.fcur = cx.generation;
                self.gens.flist = cx.generation;
                self.gens.fdetail = cx.generation;
            }
            ForgeReq::Hub(h) => self.hub.note(h, cx.generation),
        }
        out.push(Act::Forge(req));
    }

    fn run(&mut self, cx: &Ctx, out: &mut Vec<Act>, acts: Vec<Act>) {
        for a in acts {
            match a {
                Act::Git(r) => self.git(cx, out, r),
                Act::Forge(r) => self.forge_req(cx, out, r),
                other => out.push(other),
            }
        }
    }

    fn can_write(&self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        match &cx.access.write {
            Ok(()) => true,
            Err(why) => {
                say(out, Level::Warn, why.clone());
                false
            }
        }
    }

    fn request_status(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        self.git(cx, out, GitReq::Status);
    }

    fn refresh_all(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        self.request_status(cx, out);
        if self.br_loaded || self.tab == Tab::Branches {
            self.git(cx, out, GitReq::Branches);
        }
        if self.log.loaded || self.tab == Tab::Log {
            self.log.loading = true;
            self.log.reset = true;
            self.git(
                cx,
                out,
                GitReq::Log {
                    skip: 0,
                    limit: LOG_PAGE,
                },
            );
        }
        if self.st_loaded || self.tab == Tab::Stash {
            self.git(cx, out, GitReq::StashList);
        }
        if self.tab == Tab::Prs {
            self.request_prs(cx, out);
        }
        if self.tab.is_hub() {
            self.hub_reload(cx, out);
        }
    }

    fn request_prs(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        if matches!(self.forge, ForgeState::Off(_)) {
            return;
        }
        if self.remote.is_none() {
            self.git(cx, out, GitReq::Remote);
            return;
        }
        let f = FILTERS[self.prs.filter];
        self.forge_req(cx, out, ForgeReq::List(f));
        if let Some(b) = self.status.as_ref().and_then(|s| s.branch.clone()) {
            self.forge_req(cx, out, ForgeReq::Current { branch: b });
        }
    }

    fn on_shown(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        self.request_status(cx, out);
        if self.remote.is_none() {
            self.git(cx, out, GitReq::Remote);
        }
        self.load_tab(cx, out);
        self.want_side(false, cx, out);
        self.watch_kick(cx, out);
    }

    // fetches what the current sub view needs and has not loaded yet
    fn load_tab(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        match self.tab {
            Tab::Status => {}
            Tab::Log => {
                if !self.log.loaded && !self.log.loading {
                    self.log.loading = true;
                    self.log.reset = true;
                    self.git(
                        cx,
                        out,
                        GitReq::Log {
                            skip: 0,
                            limit: LOG_PAGE,
                        },
                    );
                }
            }
            Tab::Branches => {
                if !self.br_loaded {
                    self.git(cx, out, GitReq::Branches);
                }
            }
            Tab::Stash => {
                if !self.st_loaded {
                    self.git(cx, out, GitReq::StashList);
                }
            }
            Tab::Prs => {
                let stale = self
                    .prs
                    .loaded
                    .is_none_or(|t| cx.now.saturating_duration_since(t) > STALE_PR);
                if stale && !self.prs.loading {
                    self.request_prs(cx, out);
                }
            }
            Tab::Issues | Tab::Actions | Tab::Releases | Tab::Review => self.hub_load(cx, out),
        }
    }

    fn set_tab(&mut self, tab: Tab, cx: &Ctx, out: &mut Vec<Act>) {
        self.goto_tab(tab, Pane::List, cx, out);
    }

    // opens a sub view with `pane` focused; the rail keeps its focus while j/k walk it
    fn goto_tab(&mut self, tab: Tab, pane: Pane, cx: &Ctx, out: &mut Vec<Act>) {
        if tab == self.tab {
            return;
        }
        self.tab = tab;
        self.set_pane(pane, cx);
        self.lines = None;
        self.load_tab(cx, out);
        if tab == Tab::Status {
            self.want_diff(false, cx, out);
        }
        self.want_side(false, cx, out);
    }

    // one step through the rail, in rail order, without wrapping
    fn rail_step(&mut self, d: isize, cx: &Ctx, out: &mut Vec<Act>) {
        let at = self.tab.index() as isize;
        let to = (at + d).clamp(0, Tab::EVERY.len() as isize - 1) as usize;
        let pane = if self.pane == Pane::Rail {
            Pane::Rail
        } else {
            Pane::List
        };
        self.goto_tab(Tab::EVERY[to], pane, cx, out);
    }

    // the commit, stash or branch tip the side pager should show for the selection
    fn side_wanted(&self) -> Option<(SideKey, String)> {
        match self.tab {
            Tab::Log => {
                let r = self
                    .log
                    .rows
                    .get(self.log.nav.sel)
                    .filter(|r| r.is_commit())?;
                Some((
                    SideKey::Commit(r.hash.clone()),
                    format!("{}  {}", clean(&r.hash, 12), clean(&r.subject, 60)),
                ))
            }
            Tab::Stash => {
                let s = self.stashes.get(self.st_nav.sel)?;
                Some((
                    SideKey::Stash(s.index, s.when),
                    format!("{}  {}", clean(&s.name, 20), clean(&s.message, 60)),
                ))
            }
            Tab::Branches => {
                let b = self.sel_branch()?;
                Some((
                    SideKey::Branch(b.name.clone(), b.sha.clone()),
                    clean(&b.name, 80),
                ))
            }
            _ => None,
        }
    }

    // keeps the side pager on the selection: a new selection waits DETAIL_DELAY, `now` asks at once
    fn want_side(&mut self, now: bool, cx: &Ctx, out: &mut Vec<Act>) {
        if !matches!(self.tab, Tab::Log | Tab::Stash | Tab::Branches) {
            self.side_at = None;
            return;
        }
        let Some((key, title)) = self.side_wanted() else {
            self.side_key = None;
            self.side_at = None;
            self.side = Pager::default();
            self.side_title.clear();
            self.side_loading = false;
            return;
        };
        if self.side_key.as_ref() == Some(&key) {
            if now && let Some((_, k)) = self.side_at.take() {
                self.side_request(k, cx, out);
            }
            return;
        }
        self.side_key = Some(key.clone());
        self.side_title = title;
        self.side = Pager::default();
        self.side_loading = true;
        if now {
            self.side_at = None;
            self.side_request(key, cx, out);
        } else {
            self.side_at = Some((cx.now + DETAIL_DELAY, key));
        }
    }

    fn side_request(&mut self, key: SideKey, cx: &Ctx, out: &mut Vec<Act>) {
        let req = match key {
            SideKey::Commit(h) => GitReq::Show { rev: h },
            SideKey::Stash(i, _) => GitReq::StashShow { index: i },
            SideKey::Branch(name, _) => {
                // the full ref, so a branch named like a file is never read as a path
                let full = match self.branches.iter().find(|b| b.name == name) {
                    Some(b) if b.remote => format!("refs/remotes/{name}"),
                    _ => format!("refs/heads/{name}"),
                };
                GitReq::Show { rev: full }
            }
            SideKey::Patch(n) => {
                self.forge_req(cx, out, ForgeReq::Diff(n));
                return;
            }
        };
        self.git(cx, out, req);
    }

    fn sel_branch(&self) -> Option<&Branch> {
        self.br_rows
            .get(self.br_nav.sel)
            .copied()
            .flatten()
            .and_then(|i| self.branches.get(i))
    }

    fn head_name(&self) -> String {
        self.status
            .as_ref()
            .and_then(|s| s.branch.clone().or_else(|| s.head.clone()))
            .map_or_else(|| "HEAD".to_owned(), |b| clean(&b, 60))
    }

    fn tick(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if !self.shown {
            return false;
        }
        let mut changed = false;
        if self.refresh_at.is_some_and(|t| t <= cx.now) {
            self.refresh_at = None;
            self.request_status(cx, out);
            changed = true;
        }
        if let Some((t, n)) = self.prs.detail_at
            && t <= cx.now
        {
            self.prs.detail_at = None;
            self.forge_req(cx, out, ForgeReq::Detail(n));
            changed = true;
        }
        if self.side_at.as_ref().is_some_and(|(t, _)| *t <= cx.now)
            && let Some((_, key)) = self.side_at.take()
        {
            self.side_request(key, cx, out);
            changed = true;
        }
        if self.poll_at.is_some_and(|t| t <= cx.now) {
            self.poll_at = None;
            if self.has_pending_checks() {
                self.forge_req(cx, out, ForgeReq::Refresh);
            }
            changed = true;
        }
        changed | self.hub_tick(cx, out)
    }

    fn has_pending_checks(&self) -> bool {
        let cur = self
            .current_pr
            .as_ref()
            .is_some_and(|p| p.checks.pending > 0);
        let det = self
            .prs
            .detail
            .as_ref()
            .is_some_and(|d| d.summary.checks.pending > 0);
        let run = self.hub.latest.as_ref().is_some_and(|r| r.active());
        cur || det || run
    }

    fn arm_poll(&mut self, now: Instant) {
        if self.has_pending_checks() && self.poll_at.is_none() {
            self.poll_at = Some(now + POLL);
        }
    }

    pub fn update_core(&mut self, ev: Ev<'_>, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let ticked = self.tick(cx, out);
        let changed = match ev {
            Ev::Key(k) => self.on_key(k, cx, out),
            Ev::Click(h) => self.on_click(h, cx, out),
            Ev::Wheel(h, d) => self.on_wheel(h, d, cx, out),
            Ev::Paste(s) => {
                if let Some(Overlay::Form(f)) = &mut self.overlay {
                    f.paste(s);
                    true
                } else {
                    false
                }
            }
            Ev::Shown => {
                self.shown = true;
                self.on_shown(cx, out);
                true
            }
            Ev::Hidden => {
                self.shown = false;
                self.refresh_at = None;
                self.poll_at = None;
                self.prs.detail_at = None;
                // a side request that never went out is asked again when the view comes back
                if self.side_at.take().is_some() {
                    self.side_key = None;
                    self.side_loading = false;
                }
                self.hub.hidden();
                true
            }
            Ev::Focus(f) => {
                if f && self.shown {
                    self.request_status(cx, out);
                    self.watch_kick(cx, out);
                }
                true
            }
            Ev::Git(g, r) => self.on_git(g, r, cx, out),
            Ev::Forge(g, r) => self.on_forge(g, r, cx, out),
            Ev::Feed => {
                if self.shown && self.refresh_at.is_none() {
                    self.refresh_at = Some(cx.now + DEBOUNCE);
                }
                false
            }
            Ev::Tick => false,
        };
        changed || ticked
    }

    // ---- selection ----

    fn nav_of(&mut self) -> &mut Nav {
        match self.tab {
            Tab::Status => &mut self.nav,
            Tab::Log => &mut self.log.nav,
            Tab::Branches => &mut self.br_nav,
            Tab::Stash => &mut self.st_nav,
            Tab::Prs => &mut self.prs.nav,
            Tab::Issues => &mut self.hub.issues.nav,
            Tab::Actions => &mut self.hub.actions.nav,
            Tab::Releases => &mut self.hub.releases.nav,
            Tab::Review => &mut self.hub.review.nav,
        }
    }

    fn selectable(&self) -> Vec<usize> {
        match self.tab {
            Tab::Status => self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r, Row::File(..)))
                .map(|(i, _)| i)
                .collect(),
            Tab::Log => self
                .log
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.is_commit())
                .map(|(i, _)| i)
                .collect(),
            Tab::Branches => self
                .br_rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.is_some())
                .map(|(i, _)| i)
                .collect(),
            Tab::Stash => (0..self.stashes.len()).collect(),
            Tab::Prs => (0..self.prs.list.len()).collect(),
            Tab::Issues | Tab::Actions | Tab::Releases | Tab::Review => {
                (0..self.hub.len(self.tab)).collect()
            }
        }
    }

    fn move_sel(&mut self, delta: isize, cx: &Ctx, out: &mut Vec<Act>) {
        let ok = self.selectable();
        if ok.is_empty() {
            return;
        }
        let cur = self.nav_of().sel;
        let pos = ok.iter().position(|i| *i >= cur).unwrap_or(ok.len() - 1);
        let to = ok[pos.saturating_add_signed(delta).min(ok.len() - 1)];
        self.set_sel(to, cx, out);
    }

    fn set_sel(&mut self, to: usize, cx: &Ctx, out: &mut Vec<Act>) {
        let tab = self.tab;
        let n = self.nav_of();
        if n.sel == to {
            return;
        }
        n.sel = to;
        n.bar.set(to as f32, cx.now, cx.dur(GLIDE));
        self.on_select(tab, cx, out);
    }

    fn on_select(&mut self, tab: Tab, cx: &Ctx, out: &mut Vec<Act>) {
        match tab {
            Tab::Status => {
                self.sel_key = self.selected_row_key();
                self.want_diff(false, cx, out);
            }
            Tab::Log => {
                let sel = self.log.nav.sel;
                if self.log.more && !self.log.loading && sel + LOG_PREFETCH >= self.log.rows.len() {
                    self.log.loading = true;
                    let skip = self.log.commits;
                    self.git(
                        cx,
                        out,
                        GitReq::Log {
                            skip,
                            limit: LOG_PAGE,
                        },
                    );
                }
                self.want_side(false, cx, out);
            }
            Tab::Prs => {
                let Some(n) = self.prs.list.get(self.prs.nav.sel).map(|p| p.number) else {
                    return;
                };
                self.prs.dscroll = 0;
                self.prs.patch = false;
                if self.prs.detail.as_ref().map(|d| d.summary.number) != Some(n) {
                    self.prs.detail = None;
                    self.prs.detail_at = Some((cx.now + DETAIL_DELAY, n));
                }
            }
            Tab::Branches | Tab::Stash => self.want_side(false, cx, out),
            Tab::Issues | Tab::Actions | Tab::Releases | Tab::Review => self.hub_select(tab, cx),
        }
    }

    fn selected_row_key(&self) -> Option<(Sect, String)> {
        let st = self.status.as_ref()?;
        match self.rows.get(self.nav.sel)? {
            Row::File(s, i) => Some((*s, path_of(st, *s, *i).to_owned())),
            Row::Head(..) => None,
        }
    }

    fn selected_diff_key(&self) -> Option<DiffKey> {
        let (sect, path) = self.selected_row_key()?;
        Some(DiffKey {
            path,
            staged: sect == Sect::Staged,
            untracked: sect == Sect::Untracked,
        })
    }

    fn want_diff(&mut self, force: bool, cx: &Ctx, out: &mut Vec<Act>) {
        let key = self.selected_diff_key();
        let changed = key != self.diff_key;
        let Some(k) = key else {
            self.diff_key = None;
            self.diff_file = None;
            self.diff = Pager::default();
            self.diff_loading = false;
            self.lines = None;
            return;
        };
        if !(force || changed) {
            return;
        }
        if changed {
            self.diff_file = None;
            self.diff = Pager::default();
            self.lines = None;
        }
        self.diff_loading = true;
        self.diff_key = Some(k.clone());
        self.git(
            cx,
            out,
            GitReq::Diff {
                path: k.path,
                staged: k.staged,
                untracked: k.untracked,
            },
        );
    }

    fn set_status(&mut self, st: Status, cx: &Ctx, out: &mut Vec<Act>) {
        let branch_before = self.status.as_ref().and_then(|s| s.branch.clone());
        let want = self.sel_key.clone();
        self.rows = rows_of(&st);
        let find = |rows: &[Row], pred: &dyn Fn(Sect, &str) -> bool| {
            rows.iter()
                .position(|r| matches!(r, Row::File(s, i) if pred(*s, path_of(&st, *s, *i))))
        };
        let idx = want.as_ref().and_then(|(s, p)| {
            find(&self.rows, &|rs, rp| rs == *s && rp == p)
                .or_else(|| find(&self.rows, &|_, rp| rp == p))
        });
        let idx = idx
            .or_else(|| {
                self.rows
                    .iter()
                    .enumerate()
                    .skip(self.nav.sel)
                    .find(|(_, r)| matches!(r, Row::File(..)))
                    .map(|(i, _)| i)
            })
            .or_else(|| self.rows.iter().rposition(|r| matches!(r, Row::File(..))));
        let branch_now = st.branch.clone();
        self.status = Some(st);
        self.status_err = None;
        self.not_repo = false;
        self.loading_status = false;
        let to = idx.unwrap_or(0);
        self.nav.sel = to;
        self.nav.bar.set(to as f32, cx.now, cx.dur(GLIDE));
        self.sel_key = self.selected_row_key();
        if self.tab == Tab::Status || self.diff_key.is_some() {
            self.want_diff(true, cx, out);
        }
        if branch_now != branch_before
            && let Some(b) = branch_now
            && self.remote.as_ref().is_some_and(Option::is_some)
            && !matches!(self.forge, ForgeState::Off(_))
        {
            self.forge_req(cx, out, ForgeReq::Current { branch: b });
        }
    }

    // ---- git responses ----

    fn on_git(&mut self, generation: u64, resp: &GitResp, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        match resp {
            GitResp::Status(st) => {
                if generation < self.gens.status {
                    return false;
                }
                self.set_status(st.clone(), cx, out);
            }
            GitResp::NotRepo => {
                self.not_repo = true;
                self.loading_status = false;
                self.status = None;
                self.rows.clear();
            }
            GitResp::Diff(fd) => {
                if generation < self.gens.diff {
                    return false;
                }
                let key = DiffKey {
                    path: fd.path.clone(),
                    staged: fd.staged,
                    untracked: fd.untracked,
                };
                if self.diff_key.as_ref() != Some(&key) {
                    return false;
                }
                let (keep, scroll) = (self.diff.cur, self.diff.scroll);
                let same = self.diff_file.as_ref().map(|f| f.hunks.len()) == Some(fd.hunks.len());
                self.diff = Pager::from_files(std::slice::from_ref(fd), false);
                if same {
                    self.diff.scroll_by(scroll as isize, self.view_h);
                } else {
                    self.diff.goto_hunk(keep);
                    self.lines = None;
                }
                self.diff_file = Some(fd.clone());
                self.diff_loading = false;
            }
            GitResp::Done { op, out: text } => {
                self.release(op);
                self.after_done(op, text, cx, out);
            }
            GitResp::Failed { op, err } => {
                self.release(op);
                self.after_failed(op, err, cx, out);
            }
            GitResp::Branches(v) => {
                if generation < self.gens.branches {
                    return false;
                }
                let keep = self
                    .br_rows
                    .get(self.br_nav.sel)
                    .copied()
                    .flatten()
                    .map(|i| self.branches[i].name.clone());
                self.branches = v.clone();
                self.br_loaded = true;
                self.rebuild_branches(keep);
                if self.tab == Tab::Branches {
                    self.want_side(false, cx, out);
                }
            }
            GitResp::Log(rows, more) => {
                if generation < self.gens.log {
                    return false;
                }
                let commits = rows.iter().filter(|r| r.is_commit()).count();
                let fresh = self.log.reset;
                if fresh {
                    self.log.rows = rows.clone();
                    self.log.commits = commits;
                    self.log.reset = false;
                } else {
                    self.log.commits += commits;
                    self.log.rows.extend(rows.iter().cloned());
                }
                self.log.more = *more;
                self.log.loading = false;
                self.log.loaded = true;
                if fresh {
                    let n = self.log.nav.sel;
                    let ok = self.log.rows.get(n).is_some_and(LogRow::is_commit);
                    if !ok {
                        let first = self
                            .log
                            .rows
                            .iter()
                            .position(LogRow::is_commit)
                            .unwrap_or(0);
                        self.log.nav.sel = first;
                        self.log.nav.bar.set(first as f32, cx.now, cx.dur(GLIDE));
                    }
                    if self.tab == Tab::Log {
                        self.want_side(false, cx, out);
                    }
                }
            }
            GitResp::Show(files) => {
                // a newer selection is waiting to be asked for, so this answer is for one already left
                if generation < self.gens.show || self.side_at.is_some() {
                    return false;
                }
                self.side = Pager::from_files(files, true);
                self.side_loading = false;
            }
            GitResp::Stashes(v) => {
                if generation < self.gens.stashes {
                    return false;
                }
                self.stashes = v.clone();
                self.st_loaded = true;
                let max = self.stashes.len().saturating_sub(1);
                self.st_nav.sel = self.st_nav.sel.min(max);
                self.st_nav
                    .bar
                    .set(self.st_nav.sel as f32, cx.now, cx.dur(GLIDE));
                if self.tab == Tab::Stash {
                    self.want_side(false, cx, out);
                }
            }
            GitResp::Remote(url) => {
                if generation < self.gens.remote {
                    return false;
                }
                self.remote = Some(url.clone());
                if url.is_none() {
                    self.forge = ForgeState::Off("this repository has no remote".to_owned());
                } else if self.tab == Tab::Prs {
                    self.request_prs(cx, out);
                } else if self.tab.is_hub() {
                    self.hub_load(cx, out);
                } else if let Some(b) = self.status.as_ref().and_then(|s| s.branch.clone()) {
                    self.forge_req(cx, out, ForgeReq::Current { branch: b });
                }
            }
        }
        true
    }

    fn release(&mut self, op: &str) {
        if let Some(i) = self.pending.iter().position(|p| *p == op) {
            self.pending.remove(i);
        }
    }

    fn after_done(&mut self, op: &str, text: &str, cx: &Ctx, out: &mut Vec<Act>) {
        let note = first_line(text);
        match op {
            "stage" | "unstage" | "apply" | "discard" => {
                self.request_status(cx, out);
            }
            "commit" => {
                self.draft = Draft::default();
                let line = if note.is_empty() {
                    "committed".to_owned()
                } else {
                    note
                };
                say(out, Level::Ok, line);
                self.log.loaded = false;
                self.refresh_all(cx, out);
            }
            "switch" | "branch" | "delete-branch" | "rename-branch" | "upstream"
            | "merge-branch" | "rebase" => {
                let msg = match op {
                    "switch" => "switched branch".to_owned(),
                    "branch" => "created branch".to_owned(),
                    "delete-branch" => "deleted branch".to_owned(),
                    "rename-branch" => "renamed branch".to_owned(),
                    "upstream" => "upstream updated".to_owned(),
                    // git's own words for how it went: up to date, fast-forward, a merge commit, rebased
                    "rebase" => outcome_line(text, &["Successfully rebased", "is up to date"])
                        .unwrap_or_else(|| "rebased".to_owned()),
                    _ => outcome_line(
                        text,
                        &["Already up to date", "Fast-forward", "Merge made by"],
                    )
                    .unwrap_or_else(|| "merged".to_owned()),
                };
                say(out, Level::Ok, msg);
                self.log.loaded = false;
                self.refresh_all(cx, out);
                self.git(cx, out, GitReq::Branches);
            }
            "stash" | "stash-apply" | "stash-pop" | "stash-drop" => {
                say(
                    out,
                    Level::Ok,
                    if note.is_empty() {
                        op.replace('-', " ")
                    } else {
                        note
                    },
                );
                self.git(cx, out, GitReq::StashList);
                self.request_status(cx, out);
            }
            "pull" | "push" | "fetch" | "checkout-pr" => {
                let word = match op {
                    "pull" => "pulled",
                    "push" => "pushed",
                    "fetch" => "fetched",
                    _ => "checked out",
                };
                let branch = self
                    .status
                    .as_ref()
                    .and_then(|s| s.branch.clone())
                    .unwrap_or_default();
                say(out, Level::Ok, format!("{word} {branch}").trim().to_owned());
                self.log.loaded = false;
                self.refresh_all(cx, out);
                self.git(cx, out, GitReq::Branches);
                if op == "push" || op == "checkout-pr" {
                    self.forge_after_push(cx, out);
                }
            }
            "suggestion" => {
                say(
                    out,
                    Level::Ok,
                    "applied the suggestion; stage the file to keep it",
                );
                self.request_status(cx, out);
            }
            "cancel" => say(out, Level::Warn, "cancelled"),
            _ => {}
        }
    }

    fn forge_after_push(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        if self.remote.as_ref().is_some_and(Option::is_some)
            && !matches!(self.forge, ForgeState::Off(_))
            && let Some(b) = self.status.as_ref().and_then(|s| s.branch.clone())
        {
            self.forge_req(cx, out, ForgeReq::Current { branch: b });
        }
    }

    fn after_failed(&mut self, op: &'static str, err: &GitError, cx: &Ctx, out: &mut Vec<Act>) {
        match op {
            "status" => {
                self.loading_status = false;
                self.status_err = Some(err.to_string());
                return;
            }
            "diff" => self.diff_loading = false,
            "log" => self.log.loading = false,
            "show" | "stash-show" => self.side_loading = false,
            _ => {}
        }
        match err {
            GitError::Cancelled => say(out, Level::Warn, "cancelled"),
            GitError::Locked(_) => say(
                out,
                Level::Warn,
                "git is busy in another process (index.lock); r retries",
            ),
            GitError::Exit { text, .. }
                if op == "delete-branch" && text.contains("not fully merged") =>
            {
                if let Some(name) = self.last_delete.clone() {
                    self.overlay = Some(Overlay::Confirm(Confirm {
                        title: "Delete unmerged branch".to_owned(),
                        body: format!(
                            "{name} has commits that are not merged anywhere else. Delete it anyway?"
                        ),
                        yes: vec![Act::Git(GitReq::DeleteBranch { name, force: true })],
                    }));
                }
            }
            GitError::Exit { text, .. }
                if matches!(op, "merge-branch" | "rebase") && text.contains("CONFLICT") =>
            {
                self.conflict_card(op, text, cx, out);
            }
            e => {
                let text = e.to_string();
                self.report(op, &text, out);
            }
        }
        if matches!(op, "stage" | "unstage" | "apply" | "discard") {
            self.request_status(cx, out);
        }
        // a stopped merge or rebase changed the tree and the branch even when it failed
        if matches!(op, "merge-branch" | "rebase") {
            self.log.loaded = false;
            self.refresh_all(cx, out);
            self.git(cx, out, GitReq::Branches);
        }
    }

    // a merge or rebase that stopped on conflicts: which files, and how to finish or back out
    fn conflict_card(&mut self, op: &str, text: &str, cx: &Ctx, out: &mut Vec<Act>) {
        let (what, abort) = if op == "rebase" {
            ("rebase", crate::git::RepoOp::Rebase.abort_hint())
        } else {
            ("merge", crate::git::RepoOp::Merge.abort_hint())
        };
        let mut lines: Vec<String> = text
            .lines()
            .filter(|l| l.starts_with("CONFLICT"))
            .map(clean_line)
            .collect();
        lines.push(String::new());
        if op == "rebase" {
            lines.push("resolve each file in your editor, stage it with space, then run git rebase --continue".to_owned());
        } else {
            lines.push(
                "resolve each file in your editor, stage it with space, then commit with c"
                    .to_owned(),
            );
        }
        lines.push(format!("or run {abort} to back out"));
        self.set_tab(Tab::Status, cx, out);
        self.overlay = Some(Overlay::Card(Card {
            title: format!("{what} stopped on conflicts"),
            lines,
            scroll: 0,
            level: Level::Warn,
        }));
    }

    // long or multi-line failures go to a card, short ones to a toast
    fn report(&mut self, op: &str, text: &str, out: &mut Vec<Act>) {
        if text.contains('\n') || text.chars().count() > 90 {
            self.overlay = Some(Overlay::Card(Card {
                title: format!("{op} failed"),
                lines: text.lines().map(clean_line).collect(),
                scroll: 0,
                level: Level::Err,
            }));
        } else {
            say(out, Level::Err, format!("{op}: {text}"));
        }
    }

    fn rebuild_branches(&mut self, keep: Option<String>) {
        let q = self.br_filter.to_lowercase();
        let hit = |b: &Branch| q.is_empty() || b.name.to_lowercase().contains(&q);
        let mut rows: Vec<Option<usize>> = Vec::new();
        for remote in [false, true] {
            let idx: Vec<usize> = self
                .branches
                .iter()
                .enumerate()
                .filter(|(_, b)| b.remote == remote && hit(b))
                .map(|(i, _)| i)
                .collect();
            if !idx.is_empty() {
                rows.push(None);
                rows.extend(idx.into_iter().map(Some));
            }
        }
        self.br_rows = rows;
        let pos = keep
            .and_then(|n| {
                self.br_rows
                    .iter()
                    .position(|r| r.is_some_and(|i| self.branches[i].name == n))
            })
            .or_else(|| self.br_rows.iter().position(Option::is_some))
            .unwrap_or(0);
        self.br_nav.sel = pos;
        self.br_nav.top = 0;
    }

    // ---- forge responses ----

    fn on_forge(
        &mut self,
        generation: u64,
        resp: &ForgeResp,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        match resp {
            ForgeResp::Current(p) => {
                if generation < self.gens.fcur {
                    return false;
                }
                self.forge = ForgeState::Ready;
                self.current_pr = p.clone();
                self.arm_poll(cx.now);
            }
            ForgeResp::List(v) => {
                if generation < self.gens.flist {
                    return false;
                }
                self.forge = ForgeState::Ready;
                let keep = self.prs.list.get(self.prs.nav.sel).map(|p| p.number);
                self.prs.list = v.clone();
                self.prs.loaded = Some(cx.now);
                self.prs.loading = false;
                let pos = keep
                    .and_then(|n| v.iter().position(|p| p.number == n))
                    .unwrap_or(0);
                self.prs.nav.sel = pos;
                self.prs.nav.bar.set(pos as f32, cx.now, cx.dur(GLIDE));
                if let Some(p) = v.get(pos)
                    && self.prs.detail.as_ref().map(|d| d.summary.number) != Some(p.number)
                {
                    self.prs.detail_at = Some((cx.now + DETAIL_DELAY, p.number));
                }
                self.arm_poll(cx.now);
            }
            ForgeResp::Detail(d) => {
                if generation < self.gens.fdetail {
                    return false;
                }
                let n = d.summary.number;
                if self.prs.list.get(self.prs.nav.sel).map(|p| p.number) == Some(n) {
                    self.prs.detail = Some(d.clone());
                }
                if let Some(p) = self.prs.list.iter_mut().find(|p| p.number == n) {
                    *p = d.summary.clone();
                }
                if self.current_pr.as_ref().map(|p| p.number) == Some(n) {
                    self.current_pr = Some(d.summary.clone());
                }
                self.arm_poll(cx.now);
            }
            ForgeResp::Created(p) => {
                self.fpending.retain(|o| *o != "create");
                say(out, Level::Ok, format!("opened #{}", p.number));
                self.current_pr = Some(p.clone());
                self.prs.list.insert(0, p.clone());
                self.prs.nav.sel = 0;
                self.prs.nav.bar.set(0.0, cx.now, cx.dur(GLIDE));
                if self.tab == Tab::Prs {
                    self.prs.detail_at = Some((cx.now, p.number));
                }
                self.forge_req(cx, out, ForgeReq::Refresh);
            }
            ForgeResp::Diff(n, text) => {
                if generation < self.gens.fdiff {
                    return false;
                }
                self.side_loading = false;
                self.side = Pager::from_files(&crate::git::patch::parse(text), true);
                self.side_title = format!("#{n} patch");
                self.side_key = Some(SideKey::Patch(*n));
                self.side_at = None;
                self.prs.patch = true;
            }
            ForgeResp::Done(op) => {
                self.fpending.retain(|o| o != op);
                say(
                    out,
                    Level::Ok,
                    if *op == "merge" {
                        "merged"
                    } else {
                        "review sent"
                    },
                );
                self.forge_req(cx, out, ForgeReq::Refresh);
            }
            ForgeResp::Backend(info) => self.hub.info = Some(info.clone()),
            ForgeResp::Latest(run) => {
                if generation < self.gens.fcur {
                    return false;
                }
                self.hub.latest = run.clone();
                self.arm_poll(cx.now);
            }
            ForgeResp::Hub(h) => return self.on_hub(generation, h, cx, out),
            ForgeResp::NoForge(why) => {
                self.forge = ForgeState::Off(why.clone());
                self.hub.settle();
                self.prs.loading = false;
                self.side_loading = false;
                self.fpending.clear();
            }
            ForgeResp::Failed(msg) => {
                self.prs.loading = false;
                self.side_loading = false;
                self.fpending.clear();
                self.report("pull request", msg, out);
            }
        }
        true
    }

    // ---- keys ----

    fn on_key(&mut self, k: KeyEvent, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if k.kind == KeyEventKind::Release {
            return false;
        }
        let press = k.kind == KeyEventKind::Press;
        if self.overlay.is_some() {
            return self.overlay_key(k, press, cx, out);
        }
        let c = char_of(&k);
        let moves = matches!(
            k.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        ) || matches!(c, Some('j' | 'k'));
        if !press && !moves {
            return false;
        }
        if self.lines.is_some()
            && self.pane == Pane::Detail
            && self.tab == Tab::Status
            && let Some(handled) = self.line_mode_key(&k, c, cx, out)
        {
            return handled;
        }
        if self.pane == Pane::Rail
            && let Some(handled) = self.rail_key(&k, c, cx, out)
        {
            return handled;
        }
        if moves {
            return self.nav_key(&k, c, cx, out);
        }
        if let Some(handled) = self.common_key(&k, c, cx, out) {
            return handled;
        }
        match self.tab {
            Tab::Status => self.key_status(&k, c, cx, out),
            Tab::Log => self.key_log(&k, c, cx, out),
            Tab::Branches => self.key_branches(&k, c, cx, out),
            Tab::Stash => self.key_stash(&k, c, cx, out),
            Tab::Prs => self.key_prs(&k, c, cx, out),
            Tab::Issues => self.key_issues(&k, c, cx, out),
            Tab::Actions => self.key_actions(&k, c, cx, out),
            Tab::Releases => self.key_releases(&k, c, cx, out),
            Tab::Review => self.key_review(&k, c, cx, out),
        }
    }

    fn nav_key(&mut self, k: &KeyEvent, c: Option<char>, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let page = self.view_h.saturating_sub(1).max(1) as isize;
        let delta: isize = match (k.code, c) {
            (KeyCode::Up, _) | (_, Some('k')) => -1,
            (KeyCode::Down, _) | (_, Some('j')) => 1,
            (KeyCode::PageUp, _) => -page,
            (KeyCode::PageDown, _) => page,
            (KeyCode::Home, _) => isize::MIN / 2,
            _ => isize::MAX / 2,
        };
        if self.pane == Pane::Detail {
            self.scroll_detail(delta);
        } else {
            self.move_sel(delta, cx, out);
        }
        true
    }

    // the rail focused: up and down walk the sub views, enter or right opens the list
    fn rail_key(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> Option<bool> {
        let n = Tab::EVERY.len() as isize;
        let step = match (k.code, c) {
            (KeyCode::Up, _) | (_, Some('k')) => -1,
            (KeyCode::Down, _) | (_, Some('j')) => 1,
            (KeyCode::PageUp | KeyCode::Home, _) => -n,
            (KeyCode::PageDown | KeyCode::End, _) => n,
            (KeyCode::Enter | KeyCode::Right, _) => {
                self.set_pane(Pane::List, cx);
                return Some(true);
            }
            _ => return None,
        };
        self.rail_step(step, cx, out);
        Some(true)
    }

    fn scroll_detail(&mut self, delta: isize) {
        let h = self.view_h;
        match self.tab {
            Tab::Issues | Tab::Actions | Tab::Releases | Tab::Review => self.hub_scroll(delta),
            Tab::Status => self.diff.scroll_by(delta, h),
            Tab::Log | Tab::Stash | Tab::Branches => self.side.scroll_by(delta, h),
            Tab::Prs if self.prs.patch => self.side.scroll_by(delta, h),
            Tab::Prs => self.prs.dscroll = self.prs.dscroll.saturating_add_signed(delta),
        }
    }

    fn set_pane(&mut self, pane: Pane, cx: &Ctx) {
        self.pane = pane;
        self.focus.set(pane.at(), cx.now, cx.dur(FOCUS));
        self.side_open.set(
            if pane == Pane::Detail { 1.0 } else { 0.0 },
            cx.now,
            cx.dur(SLIDE),
        );
    }

    // keys every sub view shares; None when the key is not one of them
    fn common_key(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> Option<bool> {
        let tab_for = |c: char| match c {
            'S' => Some(Tab::Status),
            'L' => Some(Tab::Log),
            'B' => Some(Tab::Branches),
            'T' => Some(Tab::Stash),
            '#' => Some(Tab::Prs),
            'I' => Some(Tab::Issues),
            'W' => Some(Tab::Actions),
            'E' => Some(Tab::Releases),
            'V' => Some(Tab::Review),
            _ => None,
        };
        if let Some(t) = c.and_then(tab_for) {
            self.set_tab(t, cx, out);
            return Some(true);
        }
        let step = match c {
            Some('<') => Some(-1isize),
            Some('>') => Some(1),
            _ => None,
        };
        if let Some(s) = step {
            let group: &[Tab] = if self.tab.is_hub() {
                &Tab::HUB
            } else {
                &Tab::ALL
            };
            let at = group.iter().position(|t| *t == self.tab).unwrap_or(0);
            let i = (at as isize + s).rem_euclid(group.len() as isize) as usize;
            self.set_tab(group[i], cx, out);
            return Some(true);
        }
        if matches!(k.code, KeyCode::Tab | KeyCode::BackTab) {
            let to = self.pane.next(k.code == KeyCode::BackTab);
            self.set_pane(to, cx);
            return Some(true);
        }
        match c {
            Some('r') => {
                self.refresh_all(cx, out);
                if self.tab != Tab::Prs && !self.tab.is_hub() && self.forge != ForgeState::Unknown {
                    self.forge_req(cx, out, ForgeReq::Refresh);
                }
                Some(true)
            }
            Some('p') => Some(self.network(GitReq::Pull, cx, out)),
            Some('P') => {
                let upstream = self.status.as_ref().is_some_and(|s| s.upstream.is_some());
                Some(self.network(
                    GitReq::Push {
                        set_upstream: !upstream,
                    },
                    cx,
                    out,
                ))
            }
            Some('F') => Some(self.network(GitReq::Fetch, cx, out)),
            Some('x') => {
                if self
                    .pending
                    .iter()
                    .any(|p| matches!(*p, "pull" | "push" | "fetch" | "checkout-pr"))
                {
                    self.git(cx, out, GitReq::Cancel);
                    Some(true)
                } else {
                    None
                }
            }
            Some('g') if cx.access.held => {
                out.push(Act::ReleaseClaim);
                Some(true)
            }
            _ => None,
        }
    }

    fn network(&mut self, req: GitReq, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if !self.can_write(cx, out) {
            return true;
        }
        if self.status.is_none() {
            let why = if self.not_repo {
                "this folder is not a git repository"
            } else {
                "waiting for git status"
            };
            say(out, Level::Warn, why);
            return true;
        }
        let name = op_name(&req);
        if self.pending.contains(&name) {
            say(
                out,
                Level::Warn,
                format!("{name} is already running; x cancels"),
            );
            return true;
        }
        self.git(cx, out, req);
        true
    }

    fn key_status(&mut self, k: &KeyEvent, c: Option<char>, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if self.pane == Pane::Detail {
            match (k.code, c) {
                (_, Some('n')) => return self.hunk_step(1),
                (_, Some('N')) => return self.hunk_step(-1),
                (_, Some(' ')) => {
                    self.stage_diff(cx, out);
                    return true;
                }
                (_, Some('v')) => return self.start_lines(),
                (_, Some('d')) => return self.discard_hunk(cx, out),
                (KeyCode::Esc, _) => {
                    self.set_pane(Pane::List, cx);
                    return true;
                }
                _ => {}
            }
        }
        match (k.code, c) {
            (KeyCode::Enter, _) => {
                self.set_pane(Pane::Detail, cx);
                true
            }
            (_, Some(' ')) => self.toggle_selected(cx, out),
            (_, Some('a')) => self.stage_all(cx, out),
            (_, Some('A')) => self.unstage_all(cx, out),
            (_, Some('d')) => self.discard_file(cx, out),
            (_, Some('c')) => self.open_commit(false, cx, out),
            (_, Some('C')) => self.open_commit(true, cx, out),
            _ => false,
        }
    }

    fn selected_file(&self) -> Option<(Sect, usize)> {
        match self.rows.get(self.nav.sel)? {
            Row::File(s, i) => Some((*s, *i)),
            Row::Head(..) => None,
        }
    }

    fn toggle_selected(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some((sect, i)) = self.selected_file() else {
            return false;
        };
        if !self.can_write(cx, out) {
            return true;
        }
        let Some(st) = self.status.as_ref() else {
            return false;
        };
        let req = match sect {
            Sect::Staged => {
                let e = &st.staged[i];
                let mut paths = vec![e.path.clone()];
                paths.extend(e.orig.clone());
                GitReq::Unstage { paths }
            }
            s => GitReq::Stage {
                paths: vec![path_of(st, s, i).to_owned()],
            },
        };
        self.git(cx, out, req);
        // follow the next file so repeated presses walk down the list
        let next = self
            .rows
            .iter()
            .enumerate()
            .skip(self.nav.sel + 1)
            .find(|(_, r)| matches!(r, Row::File(..)))
            .map(|(n, _)| n);
        if let Some(n) = next {
            self.set_sel(n, cx, out);
        }
        true
    }

    fn stage_all(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if !self.can_write(cx, out) {
            return true;
        }
        let Some(st) = self.status.as_ref() else {
            return false;
        };
        let mut paths: Vec<String> = st.unstaged.iter().map(|e| e.path.clone()).collect();
        paths.extend(st.untracked.iter().cloned());
        paths.extend(st.conflicted.iter().cloned());
        paths.dedup();
        if paths.is_empty() {
            say(out, Level::Warn, "nothing to stage");
            return true;
        }
        self.git(cx, out, GitReq::Stage { paths });
        true
    }

    fn unstage_all(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if !self.can_write(cx, out) {
            return true;
        }
        let Some(st) = self.status.as_ref() else {
            return false;
        };
        let mut paths = Vec::new();
        for e in &st.staged {
            paths.push(e.path.clone());
            paths.extend(e.orig.clone());
        }
        if paths.is_empty() {
            say(out, Level::Warn, "nothing is staged");
            return true;
        }
        self.git(cx, out, GitReq::Unstage { paths });
        true
    }

    fn confirm(&mut self, title: &str, body: String, yes: Vec<Act>) {
        self.overlay = Some(Overlay::Confirm(Confirm {
            title: title.to_owned(),
            body,
            yes,
        }));
    }

    fn discard_file(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some((sect, i)) = self.selected_file() else {
            return false;
        };
        if !self.can_write(cx, out) {
            return true;
        }
        let Some(st) = self.status.as_ref() else {
            return false;
        };
        let path = path_of(st, sect, i).to_owned();
        match sect {
            Sect::Unstaged => self.confirm(
                "Discard changes",
                format!("Throw away your changes to {path}? This cannot be undone."),
                vec![Act::Git(GitReq::Discard {
                    paths: vec![path],
                    untracked: false,
                })],
            ),
            Sect::Untracked => self.confirm(
                "Delete untracked file",
                format!("Delete {path} from disk? It is not in git, so this cannot be undone."),
                vec![Act::Git(GitReq::Discard {
                    paths: vec![path],
                    untracked: true,
                })],
            ),
            Sect::Staged => say(out, Level::Warn, "unstage it first (space), then discard"),
            Sect::Conflicts => say(
                out,
                Level::Warn,
                "resolve conflicts in your editor, then stage the file",
            ),
        }
        true
    }

    fn hunk_step(&mut self, d: isize) -> bool {
        let n = self.diff.starts.len();
        if n == 0 {
            return false;
        }
        let to = (self.diff.cur as isize + d).clamp(0, n as isize - 1) as usize;
        self.diff.goto_hunk(to);
        if self.lines.is_some() {
            self.lines = self.first_line_sel();
        }
        true
    }

    fn first_line_sel(&self) -> Option<LineSel> {
        let f = self.diff_file.as_ref()?;
        let h = f.hunks.get(self.diff.cur)?;
        let first = *h.change_lines().first()?;
        Some(LineSel {
            cursor: first,
            anchor: first,
        })
    }

    fn start_lines(&mut self) -> bool {
        if self.lines.is_some() {
            self.lines = None;
            return true;
        }
        let Some(f) = self.diff_file.as_ref() else {
            return false;
        };
        if f.combined || f.binary {
            return false;
        }
        self.lines = self.first_line_sel();
        self.lines.is_some()
    }

    // while selecting lines j/k move the cursor, Esc and v leave
    fn line_mode_key(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> Option<bool> {
        let (Some(sel), Some(f)) = (self.lines, self.diff_file.as_ref()) else {
            return None;
        };
        let changes = f
            .hunks
            .get(self.diff.cur)
            .map(|h| h.change_lines())
            .unwrap_or_default();
        let at = changes.iter().position(|i| *i == sel.cursor).unwrap_or(0);
        let step = match (k.code, c) {
            (KeyCode::Up, _) | (_, Some('k')) => Some(-1isize),
            (KeyCode::Down, _) | (_, Some('j')) => Some(1),
            _ => None,
        };
        if let Some(s) = step {
            let to = at
                .saturating_add_signed(s)
                .min(changes.len().saturating_sub(1));
            if let Some(line) = changes.get(to) {
                self.lines = Some(LineSel {
                    cursor: *line,
                    anchor: sel.anchor,
                });
                self.follow_cursor();
            }
            return Some(true);
        }
        match (k.code, c) {
            (KeyCode::Esc, _) | (_, Some('v')) => {
                self.lines = None;
                Some(true)
            }
            (_, Some(' ')) => {
                self.stage_diff(cx, out);
                Some(true)
            }
            (_, Some('n')) => Some(self.hunk_step(1)),
            (_, Some('N')) => Some(self.hunk_step(-1)),
            _ => None,
        }
    }

    fn follow_cursor(&mut self) {
        let Some(sel) = self.lines else {
            return;
        };
        let Some(start) = self.diff.starts.get(self.diff.cur) else {
            return;
        };
        let row = start + 1 + sel.cursor;
        let h = self.view_h.max(1);
        if row < self.diff.scroll {
            self.diff.scroll = row;
        } else if row >= self.diff.scroll + h {
            self.diff.scroll = row + 1 - h;
        }
    }

    fn stage_diff(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        if !self.can_write(cx, out) {
            return;
        }
        let built = {
            let (Some(f), Some(key)) = (self.diff_file.as_ref(), self.diff_key.as_ref()) else {
                return;
            };
            if f.combined {
                say(
                    out,
                    Level::Warn,
                    "resolve conflicts in your editor, then press space on the file",
                );
                return;
            }
            if f.binary {
                say(
                    out,
                    Level::Warn,
                    "binary files are staged whole: use space on the file list",
                );
                return;
            }
            let dir = if key.staged {
                Dir::Reverse
            } else {
                Dir::Forward
            };
            let h = self.diff.cur;
            let patch = match (self.lines, f.hunks.get(h)) {
                (Some(ls), Some(hunk)) => {
                    let (lo, hi) = (ls.cursor.min(ls.anchor), ls.cursor.max(ls.anchor));
                    let sel: BTreeSet<usize> = hunk
                        .change_lines()
                        .into_iter()
                        .filter(|i| (lo..=hi).contains(i))
                        .collect();
                    crate::git::patch::build(f, h, Some(&sel), dir)
                }
                _ => crate::git::patch::build_hunk(f, h, dir),
            };
            (patch, key.staged)
        };
        let (Some(patch), staged) = built else {
            say(out, Level::Warn, "nothing to stage here");
            return;
        };
        self.lines = None;
        self.git(
            cx,
            out,
            GitReq::ApplyPatch {
                patch,
                cached: true,
                reverse: staged,
            },
        );
    }

    fn discard_hunk(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if !self.can_write(cx, out) {
            return true;
        }
        let patch = {
            let (Some(f), Some(key)) = (self.diff_file.as_ref(), self.diff_key.as_ref()) else {
                return false;
            };
            if key.staged || key.untracked || f.combined || f.binary {
                say(
                    out,
                    Level::Warn,
                    "only unstaged changes of tracked files can be discarded by hunk",
                );
                return true;
            }
            crate::git::patch::build_hunk(f, self.diff.cur, Dir::Reverse)
        };
        let Some(patch) = patch else {
            return false;
        };
        self.confirm(
            "Discard hunk",
            "Throw away this hunk from your working tree? This cannot be undone.".to_owned(),
            vec![Act::Git(GitReq::ApplyPatch {
                patch,
                cached: false,
                reverse: true,
            })],
        );
        true
    }

    fn key_log(&mut self, k: &KeyEvent, c: Option<char>, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let sel = self
            .log
            .rows
            .get(self.log.nav.sel)
            .filter(|r| r.is_commit())
            .cloned();
        match (k.code, c) {
            (KeyCode::Enter, _) if self.pane != Pane::Detail => {
                if sel.is_none() {
                    return false;
                }
                self.open_detail(cx, out);
                true
            }
            (KeyCode::Esc, _) if self.pane == Pane::Detail => {
                self.set_pane(Pane::List, cx);
                true
            }
            (_, Some('y')) => {
                let Some(r) = sel else {
                    return false;
                };
                out.push(Act::Clipboard(r.hash.clone()));
                say(out, Level::Ok, format!("copied {}", r.hash));
                true
            }
            _ => false,
        }
    }

    // focuses the detail and asks for the selection's side content without waiting
    fn open_detail(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        self.set_pane(Pane::Detail, cx);
        self.want_side(true, cx, out);
    }

    fn key_branches(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        let cur = self.sel_branch().cloned();
        match (k.code, c) {
            (KeyCode::Esc, _) if self.pane == Pane::Detail => {
                self.set_pane(Pane::List, cx);
                true
            }
            (KeyCode::Enter, _) => {
                let Some(b) = cur else {
                    return false;
                };
                if b.current {
                    say(out, Level::Warn, format!("already on {}", b.name));
                } else if self.can_write(cx, out) {
                    // a remote branch switches to the local branch of the same name
                    let name = if b.remote {
                        b.name
                            .split_once('/')
                            .map_or(b.name.clone(), |(_, n)| n.to_owned())
                    } else {
                        b.name.clone()
                    };
                    self.git(cx, out, GitReq::Switch { name });
                }
                true
            }
            (_, Some('n')) => {
                if self.can_write(cx, out) {
                    self.open_new_branch(cur.as_ref());
                }
                true
            }
            (_, Some('m' | 'b')) => {
                let Some(b) = cur else {
                    return false;
                };
                self.merge_or_rebase(&b, c == Some('b'), cx, out);
                true
            }
            (_, Some('R')) => {
                let Some(b) = cur else {
                    return false;
                };
                if b.remote {
                    say(
                        out,
                        Level::Warn,
                        "remote branches are renamed on the host: push the new name, delete the old",
                    );
                } else if self.can_write(cx, out) {
                    self.overlay = Some(Overlay::Form(Form::new(
                        &format!("Rename {}", clean(&b.name, 60)),
                        Purpose::RenameBranch {
                            from: b.name.clone(),
                        },
                        vec![Field::text("new name", &b.name, false)],
                    )));
                }
                true
            }
            (_, Some('u')) => {
                let Some(b) = cur else {
                    return false;
                };
                self.open_upstream(&b, cx, out);
                true
            }
            (_, Some('D')) => {
                let Some(b) = cur else {
                    return false;
                };
                if b.remote {
                    say(
                        out,
                        Level::Warn,
                        "remote branches are deleted on the host: git push origin --delete",
                    );
                } else if b.current {
                    say(
                        out,
                        Level::Warn,
                        "switch to another branch before deleting this one",
                    );
                } else if self.can_write(cx, out) {
                    self.last_delete = Some(b.name.clone());
                    self.confirm(
                        "Delete branch",
                        format!("Delete branch {}?", b.name),
                        vec![Act::Git(GitReq::DeleteBranch {
                            name: b.name,
                            force: false,
                        })],
                    );
                }
                true
            }
            (_, Some('/')) => {
                self.overlay = Some(Overlay::Form(Form::new(
                    "Filter branches",
                    Purpose::BranchFilter,
                    vec![Field::text("contains", &self.br_filter, false)],
                )));
                true
            }
            (KeyCode::Esc, _) if !self.br_filter.is_empty() => {
                self.br_filter.clear();
                self.rebuild_branches(None);
                self.want_side(false, cx, out);
                true
            }
            _ => false,
        }
    }

    // merges the branch into the current one, or replays the current one on it; asks first
    fn merge_or_rebase(&mut self, b: &Branch, rebase: bool, cx: &Ctx, out: &mut Vec<Act>) {
        if b.current {
            say(
                out,
                Level::Warn,
                format!("{} is the current branch; pick the one to bring in", b.name),
            );
            return;
        }
        if !self.can_write(cx, out) {
            return;
        }
        let head = self.head_name();
        let name = clean(&b.name, 60);
        let dirty = self
            .status
            .as_ref()
            .is_some_and(|s| !s.staged.is_empty() || !s.unstaged.is_empty());
        let warn = if dirty {
            " You have uncommitted changes; git stops if they are in the way."
        } else {
            ""
        };
        if rebase {
            self.confirm(
                "Rebase",
                format!("Replay the commits of {head} on top of {name}? Conflicts stop the rebase for you to resolve.{warn}"),
                vec![Act::Git(GitReq::Rebase { onto: b.name.clone() })],
            );
        } else {
            self.confirm(
                "Merge",
                format!(
                    "Merge {name} into {head}? Conflicts stop the merge for you to resolve.{warn}"
                ),
                vec![Act::Git(GitReq::MergeBranch {
                    name: b.name.clone(),
                })],
            );
        }
    }

    // a local branch gets a form; a remote one becomes the upstream of the current branch
    fn open_upstream(&mut self, b: &Branch, cx: &Ctx, out: &mut Vec<Act>) {
        if !self.can_write(cx, out) {
            return;
        }
        if b.remote {
            let Some(head) = self.status.as_ref().and_then(|s| s.branch.clone()) else {
                say(
                    out,
                    Level::Warn,
                    "HEAD is detached: switch to a branch first",
                );
                return;
            };
            self.confirm(
                "Set upstream",
                format!(
                    "Make {} the upstream of {}? Pull and push then use it.",
                    clean(&b.name, 60),
                    clean(&head, 60)
                ),
                vec![Act::Git(GitReq::SetUpstream {
                    branch: head,
                    upstream: Some(b.name.clone()),
                })],
            );
            return;
        }
        let guess = b.upstream.clone().unwrap_or_else(|| {
            let suffix = format!("/{}", b.name);
            self.branches
                .iter()
                .find(|r| r.remote && r.name.ends_with(&suffix))
                .map_or_else(|| format!("origin/{}", b.name), |r| r.name.clone())
        });
        self.overlay = Some(Overlay::Form(Form::new(
            &format!("Upstream of {}", clean(&b.name, 60)),
            Purpose::SetUpstream {
                branch: b.name.clone(),
            },
            vec![Field::text("upstream (empty unsets it)", &guess, false)],
        )));
    }

    fn key_stash(&mut self, k: &KeyEvent, c: Option<char>, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let cur = self.stashes.get(self.st_nav.sel).cloned();
        match (k.code, c) {
            (KeyCode::Enter, _) if self.pane != Pane::Detail => {
                if cur.is_none() {
                    return false;
                }
                self.open_detail(cx, out);
                true
            }
            (KeyCode::Esc, _) if self.pane == Pane::Detail => {
                self.set_pane(Pane::List, cx);
                true
            }
            (_, Some('n')) => {
                if self.can_write(cx, out) {
                    self.overlay = Some(Overlay::Form(Form::new(
                        "Stash changes",
                        Purpose::StashPush,
                        vec![
                            Field::text("message", "", false),
                            Field::toggle("include untracked files", false),
                        ],
                    )));
                }
                true
            }
            (_, Some('a' | 'o')) => {
                let Some(s) = cur else {
                    return false;
                };
                if self.can_write(cx, out) {
                    self.git(
                        cx,
                        out,
                        GitReq::StashApply {
                            index: s.index,
                            pop: c == Some('o'),
                        },
                    );
                }
                true
            }
            (_, Some('D')) => {
                let Some(s) = cur else {
                    return false;
                };
                if self.can_write(cx, out) {
                    self.confirm(
                        "Drop stash",
                        format!("Drop {}? Its changes are lost.", s.name),
                        vec![Act::Git(GitReq::StashDrop { index: s.index })],
                    );
                }
                true
            }
            _ => false,
        }
    }

    fn sel_pr(&self) -> Option<&PrSummary> {
        self.prs.list.get(self.prs.nav.sel)
    }

    fn key_prs(&mut self, k: &KeyEvent, c: Option<char>, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if let ForgeState::Off(_) = &self.forge {
            return false;
        }
        match (k.code, c) {
            (KeyCode::Enter, _) => {
                let Some(n) = self.sel_pr().map(|p| p.number) else {
                    return false;
                };
                if self.pane == Pane::List {
                    self.set_pane(Pane::Detail, cx);
                    if self.prs.detail.as_ref().map(|d| d.summary.number) != Some(n) {
                        self.forge_req(cx, out, ForgeReq::Detail(n));
                    }
                } else {
                    self.forge_req(cx, out, ForgeReq::Diff(n));
                }
                true
            }
            (KeyCode::Esc, _) => {
                if self.prs.patch {
                    self.prs.patch = false;
                } else if self.pane == Pane::Detail {
                    self.set_pane(Pane::List, cx);
                } else {
                    return false;
                }
                true
            }
            (_, Some('n')) => self.open_pr_create(out),
            (_, Some('f')) => {
                self.prs.filter = (self.prs.filter + 1) % FILTERS.len();
                self.prs.loaded = None;
                self.request_prs(cx, out);
                say(out, Level::Ok, FILTERS[self.prs.filter].label());
                true
            }
            (_, Some('O')) => {
                let Some(url) = self
                    .sel_pr()
                    .map(|p| p.url.clone())
                    .filter(|u| !u.is_empty())
                else {
                    return false;
                };
                out.push(Act::OpenUrl(url));
                true
            }
            (_, Some('o')) => {
                let Some(n) = self.sel_pr().map(|p| p.number) else {
                    return false;
                };
                if self.can_write(cx, out) {
                    self.git(
                        cx,
                        out,
                        GitReq::CheckoutPr {
                            number: n,
                            branch: format!("pr-{n}"),
                        },
                    );
                }
                true
            }
            (_, Some('m')) => self.open_pr_merge(cx, out),
            (_, Some('i')) => self.linked_issues(cx, out),
            (_, Some('t')) => self.review_selected_pr(cx, out),
            (_, Some('v')) => {
                let Some(n) = self.sel_pr().map(|p| p.number) else {
                    return false;
                };
                let kinds: Vec<&str> = ReviewKind::ALL.iter().map(|k| k.label()).collect();
                self.overlay = Some(Overlay::Form(Form::new(
                    &format!("Review #{n}"),
                    Purpose::PrReview(n),
                    vec![
                        Field::choice("verdict", &kinds, 1),
                        Field::text("comment", "", true),
                    ],
                )));
                true
            }
            _ => false,
        }
    }

    // ---- forms ----

    fn open_commit(&mut self, amend: bool, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if !self.can_write(cx, out) {
            return true;
        }
        let branch = self
            .status
            .as_ref()
            .and_then(|s| s.branch.as_deref().map(|b| clean(b, 60)))
            .unwrap_or_else(|| "HEAD".to_owned());
        let d = self.draft.clone();
        self.overlay = Some(Overlay::Form(Form::new(
            &format!("Commit to {branch}"),
            Purpose::Commit,
            vec![
                Field::text("message", &d.msg, true),
                Field::toggle("amend the last commit", d.amend || amend),
                Field::toggle("sign off", d.sign),
            ],
        )));
        true
    }

    // starts from the selected branch, or from the current HEAD when the choice says so
    fn open_new_branch(&mut self, sel: Option<&Branch>) {
        let head = format!("current HEAD ({})", self.head_name());
        let from = sel.filter(|b| !b.current).map(|b| b.name.clone());
        let mut fields = vec![Field::text("name", "", false)];
        match &from {
            Some(f) => fields.push(Field::choice(
                "start from",
                &[clean(f, 60).as_str(), head.as_str()],
                0,
            )),
            None => fields.push(Field::choice("start from", &[head.as_str()], 0)),
        }
        self.overlay = Some(Overlay::Form(Form::new(
            "New branch",
            Purpose::NewBranch { from },
            fields,
        )));
    }

    fn default_base(&self) -> String {
        ["main", "master", "develop", "trunk"]
            .iter()
            .find(|n| {
                self.branches
                    .iter()
                    .any(|b| b.remote && b.name.ends_with(&format!("/{n}")))
            })
            .map_or("main", |n| *n)
            .to_owned()
    }

    fn open_pr_create(&mut self, out: &mut Vec<Act>) -> bool {
        let Some(st) = self.status.as_ref() else {
            return false;
        };
        let Some(branch) = st.branch.clone() else {
            say(out, Level::Warn, "check out a branch first");
            return true;
        };
        if st.upstream.is_none() {
            self.confirm(
                "Push first",
                format!("{branch} is not on the remote yet. Push it now? Then press n again."),
                vec![Act::Git(GitReq::Push { set_upstream: true })],
            );
            return true;
        }
        let title = self
            .log
            .rows
            .iter()
            .find(|r| r.is_commit())
            .map_or_else(|| branch.replace(['-', '_'], " "), |r| r.subject.clone());
        let base = self.default_base();
        self.overlay = Some(Overlay::Form(Form::new(
            &format!("Open a pull request from {}", clean(&branch, 60)),
            Purpose::PrCreate { head: branch },
            vec![
                Field::text("title", &title, false),
                Field::text("base", &base, false),
                Field::text("description", "", true),
                Field::toggle("draft", false),
            ],
        )));
        true
    }

    fn open_pr_merge(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some(p) = self.sel_pr().cloned() else {
            return false;
        };
        if p.state != PrState::Open {
            say(out, Level::Warn, format!("#{} is not open", p.number));
            return true;
        }
        let methods = match self
            .prs
            .detail
            .as_ref()
            .filter(|d| d.summary.number == p.number)
        {
            Some(d) if d.merge_methods.is_empty() => {
                say(out, Level::Warn, "this repository allows no merge method");
                return true;
            }
            Some(d) => d.merge_methods.clone(),
            None => {
                self.forge_req(cx, out, ForgeReq::Detail(p.number));
                say(out, Level::Warn, "loading the pull request, press m again");
                return true;
            }
        };
        let labels: Vec<&str> = methods.iter().map(|m| m.label()).collect();
        self.overlay = Some(Overlay::Form(Form::new(
            &format!("Merge #{} {}", p.number, clean(&p.title, 40)),
            Purpose::PrMerge {
                n: p.number,
                sha: p.head_sha,
                methods: methods.clone(),
            },
            vec![Field::choice("method", &labels, 0)],
        )));
        true
    }

    fn overlay_key(&mut self, k: KeyEvent, press: bool, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some(ov) = self.overlay.take() else {
            return false;
        };
        match ov {
            Overlay::Form(mut f) => {
                match f.key(&k) {
                    FormOut::Close if press => self.close_form(&f),
                    FormOut::Submit if press => self.submit_form(f, cx, out),
                    _ => self.overlay = Some(Overlay::Form(f)),
                }
                true
            }
            Overlay::Confirm(c) => {
                if !press {
                    self.overlay = Some(Overlay::Confirm(c));
                    return true;
                }
                match (k.code, char_of(&k)) {
                    // access can change while the question is open, so it is checked when the answer comes
                    (KeyCode::Enter, _) | (_, Some('y')) => {
                        if !c.yes.iter().any(writes) || self.can_write(cx, out) {
                            self.run(cx, out, c.yes);
                        }
                    }
                    (KeyCode::Esc, _) | (_, Some('n')) => {}
                    _ => self.overlay = Some(Overlay::Confirm(c)),
                }
                true
            }
            Overlay::Card(mut c) => {
                let page = self.view_h.max(1);
                match (k.code, char_of(&k)) {
                    (KeyCode::Esc | KeyCode::Enter, _) | (_, Some('q')) if press => {}
                    (KeyCode::Up, _) | (_, Some('k')) => {
                        c.scroll = c.scroll.saturating_sub(1);
                        self.overlay = Some(Overlay::Card(c));
                    }
                    (KeyCode::Down, _) | (_, Some('j')) => {
                        c.scroll = (c.scroll + 1).min(c.lines.len().saturating_sub(1));
                        self.overlay = Some(Overlay::Card(c));
                    }
                    (KeyCode::PageUp, _) => {
                        c.scroll = c.scroll.saturating_sub(page);
                        self.overlay = Some(Overlay::Card(c));
                    }
                    (KeyCode::PageDown, _) => {
                        c.scroll = (c.scroll + page).min(c.lines.len().saturating_sub(1));
                        self.overlay = Some(Overlay::Card(c));
                    }
                    _ => self.overlay = Some(Overlay::Card(c)),
                }
                true
            }
        }
    }

    fn close_form(&mut self, f: &Form) {
        if matches!(f.purpose, Purpose::Commit) {
            self.draft = Draft {
                msg: f.text(0).to_owned(),
                amend: f.on(1),
                sign: f.on(2),
            };
        }
    }

    fn submit_form(&mut self, f: Form, cx: &Ctx, out: &mut Vec<Act>) {
        match &f.purpose {
            Purpose::Commit => {
                self.close_form(&f);
                let (msg, amend, signoff) = (f.text(0).trim_end().to_owned(), f.on(1), f.on(2));
                if !self.can_write(cx, out) {
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                if msg.trim().is_empty() && !amend {
                    say(out, Level::Warn, "write a commit message first");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                let staged = self.status.as_ref().is_some_and(|s| !s.staged.is_empty());
                if !staged && !amend {
                    say(out, Level::Warn, "nothing is staged; space stages a file");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                self.git(
                    cx,
                    out,
                    GitReq::Commit {
                        message: msg,
                        amend,
                        signoff,
                    },
                );
            }
            Purpose::NewBranch { from } => {
                let name = f.text(0).trim().to_owned();
                if name.is_empty() {
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                // the second choice, when there is one, is the current HEAD
                let from = from.clone().filter(|_| f.chosen(1) == 0);
                self.git(cx, out, GitReq::CreateBranch { name, from });
            }
            Purpose::RenameBranch { from } => {
                let to = f.text(0).trim().to_owned();
                if to.is_empty() {
                    say(out, Level::Warn, "a branch needs a name");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                if to != *from && self.can_write(cx, out) {
                    let from = from.clone();
                    self.git(cx, out, GitReq::RenameBranch { from, to });
                }
            }
            Purpose::SetUpstream { branch } => {
                let u = f.text(0).trim();
                let upstream = (!u.is_empty()).then(|| u.to_owned());
                let branch = branch.clone();
                if self.can_write(cx, out) {
                    self.git(cx, out, GitReq::SetUpstream { branch, upstream });
                }
            }
            Purpose::StashPush => {
                let m = f.text(0).trim();
                let message = (!m.is_empty()).then(|| m.to_owned());
                let include_untracked = f.on(1);
                self.git(
                    cx,
                    out,
                    GitReq::StashPush {
                        message,
                        include_untracked,
                    },
                );
            }
            Purpose::PrCreate { head } => {
                let title = f.text(0).trim().to_owned();
                if title.is_empty() {
                    say(out, Level::Warn, "a pull request needs a title");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                let base = f.text(1).trim();
                let pr = NewPr {
                    title,
                    body: f.text(2).trim_end().to_owned(),
                    head: head.clone(),
                    base: if base.is_empty() {
                        self.default_base()
                    } else {
                        base.to_owned()
                    },
                    draft: f.on(3),
                };
                self.forge_req(cx, out, ForgeReq::Create(pr));
            }
            Purpose::PrReview(n) => {
                let kind = ReviewKind::ALL[f.chosen(0).min(ReviewKind::ALL.len() - 1)];
                let body = f.text(1).trim_end().to_owned();
                if kind != ReviewKind::Approve && body.trim().is_empty() {
                    say(out, Level::Warn, "add a comment to explain the review");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                self.forge_req(cx, out, ForgeReq::Review { n: *n, kind, body });
            }
            Purpose::PrMerge { n, sha, methods } => {
                let how: MergeHow = methods.get(f.chosen(0)).copied().unwrap_or(MergeHow::Merge);
                self.forge_req(
                    cx,
                    out,
                    ForgeReq::Merge {
                        n: *n,
                        how,
                        sha: sha.clone(),
                    },
                );
            }
            Purpose::BranchFilter => {
                self.br_filter = f.text(0).trim().to_owned();
                self.rebuild_branches(None);
                self.want_side(false, cx, out);
            }
            Purpose::IssueNew
            | Purpose::IssueComment(_)
            | Purpose::IssueLabels(_)
            | Purpose::ReleaseNew { .. }
            | Purpose::ThreadReply { .. }
            | Purpose::LogSearch => self.hub_submit(f, cx, out),
        }
    }

    // ---- mouse ----

    fn on_click(&mut self, h: Hit, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if self.overlay.is_some() {
            return false;
        }
        match h {
            Hit::Tab(i) => {
                if let Some(t) = Tab::EVERY.get(i) {
                    if *t == self.tab {
                        self.set_pane(Pane::List, cx);
                    } else {
                        self.set_tab(*t, cx, out);
                    }
                }
                true
            }
            Hit::Row(i) => {
                if self.selectable().contains(&i) {
                    self.set_pane(Pane::List, cx);
                    self.set_sel(i, cx, out);
                }
                true
            }
            Hit::Rail => {
                self.set_pane(Pane::Rail, cx);
                true
            }
            Hit::List => {
                self.set_pane(Pane::List, cx);
                true
            }
            Hit::Detail => {
                self.set_pane(Pane::Detail, cx);
                true
            }
        }
    }

    // the wheel moves whatever is under the pointer, whichever pane has focus
    fn on_wheel(&mut self, h: Hit, d: i32, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if self.overlay.is_some() {
            return false;
        }
        let delta = d as isize * 3;
        match h {
            Hit::Detail => self.scroll_detail(delta),
            Hit::Rail | Hit::Tab(_) => self.rail_step(d as isize, cx, out),
            Hit::Row(_) | Hit::List => self.move_sel(d as isize, cx, out),
        }
        true
    }
}

fn map_hit(id: Option<&HitId>) -> Option<Hit> {
    match id? {
        HitId::Button(n) => Some(Hit::Tab(usize::from(*n))),
        HitId::Row { index, .. } => Some(Hit::Row(*index)),
        HitId::Scroll(0) => Some(Hit::List),
        HitId::Scroll(2) => Some(Hit::Rail),
        HitId::Scroll(_) => Some(Hit::Detail),
        _ => None,
    }
}

fn unmap_hit(h: Hit) -> HitId {
    match h {
        Hit::Tab(i) => HitId::Button(u8::try_from(i).unwrap_or(u8::MAX)),
        Hit::Row(i) => HitId::Row { list: 0, index: i },
        Hit::List => HitId::Scroll(0),
        Hit::Detail => HitId::Scroll(1),
        Hit::Rail => HitId::Scroll(2),
    }
}

fn ctx_of(ui: &Ui<'_>, generation: u64) -> Ctx {
    Ctx {
        theme: ui.theme,
        now: ui.now,
        epoch: ui.epoch,
        wall_ms: ui.wall_ms,
        focused: ui.focused,
        generation,
        access: Access::from_session(ui.snap),
        motion: ui.motion,
    }
}

fn effect_of(a: Act) -> Effect {
    match a {
        Act::Git(r) => Effect::Git(r),
        Act::Forge(r) => Effect::Forge(r),
        Act::Toast(Level::Ok, s) => Effect::Toast(Toast::Ok(s)),
        Act::Toast(Level::Warn, s) => Effect::Toast(Toast::Warn(s)),
        Act::Toast(Level::Err, s) => Effect::Toast(Toast::Err(s)),
        Act::OpenUrl(u) => Effect::OpenUrl(u),
        Act::Clipboard(t) => Effect::Clipboard(t),
        Act::ReleaseClaim => Effect::Ui(UiCmd::ReleaseGit),
    }
}

impl View for GitView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        let cx = ctx_of(ui, fx.generation);
        let mut acts = Vec::new();
        let changed = match msg {
            Msg::Key(k) => self.update_core(Ev::Key(*k), &cx, &mut acts),
            Msg::Mouse(m, id) => {
                let Some(hit) = map_hit(id.as_ref()) else {
                    return false;
                };
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.update_core(Ev::Click(hit), &cx, &mut acts)
                    }
                    MouseEventKind::ScrollUp => {
                        self.update_core(Ev::Wheel(hit, -1), &cx, &mut acts)
                    }
                    MouseEventKind::ScrollDown => {
                        self.update_core(Ev::Wheel(hit, 1), &cx, &mut acts)
                    }
                    _ => false,
                }
            }
            Msg::Paste(s) => self.update_core(Ev::Paste(s), &cx, &mut acts),
            Msg::Shown => self.update_core(Ev::Shown, &cx, &mut acts),
            Msg::Hidden => self.update_core(Ev::Hidden, &cx, &mut acts),
            Msg::Focus(f) => self.update_core(Ev::Focus(*f), &cx, &mut acts),
            Msg::Data(Data::Git(g, r)) => self.update_core(Ev::Git(*g, r), &cx, &mut acts),
            Msg::Data(Data::Forge(g, r)) => self.update_core(Ev::Forge(*g, r), &cx, &mut acts),
            Msg::Data(Data::Feed) => self.update_core(Ev::Feed, &cx, &mut acts),
            _ => self.update_core(Ev::Tick, &cx, &mut acts),
        };
        fx.list.extend(acts.into_iter().map(effect_of));
        changed
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let cx = ctx_of(ui, 0);
        let mut map = HitMap::default();
        for (r, h) in self.draw_core(f, area, &cx) {
            map.push(r, unmap_hit(h));
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        self.deadline_core(ui.now, ui.epoch, ui.focused)
    }

    fn hint(&self, _ui: &Ui) -> Hint {
        Hint {
            keys: self.hint_keys(),
            mouse: true,
            captures_text: self.captures_text(),
            busy: self.busy(),
        }
    }

    fn status(&self, ui: &Ui, _up: Option<Duration>) -> HeaderStatus {
        let mut s = HeaderStatus::default();
        if let Some(st) = &self.status
            && let Some(branch) = &st.branch
        {
            let (up, down) = if ui.theme.ascii {
                ("^", "v")
            } else {
                ("↑", "↓")
            };
            let mut text = clean(branch, 40);
            if st.ahead > 0 {
                text.push_str(&format!(" {up}{}", st.ahead));
            }
            if st.behind > 0 {
                text.push_str(&format!(" {down}{}", st.behind));
            }
            s.left = Some((text, Tone::Dim));
        }
        let claim = ui.snap.and_then(|sn| match (sn.role, &sn.git) {
            (Role::Guest, GitUi::Held) => Some(Seg::dot(Tone::Ok, "claim held")),
            (Role::Guest, GitUi::Free) => Some(Seg::dot(Tone::Accent, "claim free")),
            (Role::Guest, GitUi::Busy(name)) => Some(Seg::dot(
                Tone::Err,
                format!("claim held by {}", clean(name, 24)),
            )),
            (Role::Host, _) => sn
                .claim_by
                .as_ref()
                .map(|name| Seg::dot(Tone::Accent, format!("claim held by {}", clean(name, 24)))),
            (Role::Guest, GitUi::Off) => None,
        });
        s.top.extend(claim);
        if let Some(pr) = &self.current_pr {
            let c = pr.checks;
            let counted = c.passed + c.failed + c.pending;
            let mut text = format!("pr #{}", pr.number);
            if counted > 0 {
                text.push_str(&format!(" checks {}/{counted}", c.passed));
            }
            s.top.push(Seg::text(
                if c.failed > 0 { Tone::Err } else { Tone::Dim },
                text,
            ));
        }
        if let Some(Some(url)) = &self.remote
            && let Some(r) = crate::git::forge::parse_remote(url)
        {
            s.sub.push(clean(&r.host, 40));
        }
        s
    }
}
