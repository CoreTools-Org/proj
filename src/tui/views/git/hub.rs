// the GitHub sub views of the Git view: issues, actions, releases and review threads
use super::*;
use crate::git::{
    forge::{
        BackendInfo,
        hub::{HubReq, HubResp},
        model::{
            IssueDetail, IssueState, IssueSummary, IssueView, Job, LogLine, NewIssue, NewRelease,
            ReleaseSummary, RunAct, RunDetail, RunScope, RunSummary, Thread,
        },
        parse::next_tag,
    },
    suggest::{self, Suggestion},
};

// a watched run is polled this often while it runs
pub(super) const WATCH: Duration = Duration::from_secs(5);

pub(super) struct IssuesState {
    // index into IssueView::ALL
    pub view: usize,
    // the pull request the linked view follows; the branch's own when None
    pub link_pr: Option<u64>,
    pub list: Vec<IssueSummary>,
    pub loaded: Option<Instant>,
    pub loading: bool,
    pub nav: Nav,
    pub detail: Option<IssueDetail>,
    pub detail_at: Option<(Instant, u64)>,
    pub dscroll: usize,
    pub labels: Vec<String>,
}

pub(super) struct LogView {
    pub run: u64,
    pub job: u64,
    pub title: String,
    pub lines: Vec<LogLine>,
    // indices of `lines` that are on screen: all of them, or one step's
    pub shown: Vec<usize>,
    pub truncated: bool,
    pub scroll: usize,
    pub loading: bool,
    pub step: Option<String>,
    pub query: String,
    // positions in `shown` that match the query
    pub hits: Vec<usize>,
    pub at: usize,
}

impl LogView {
    fn rebuild(&mut self) {
        let by_step = self
            .step
            .as_ref()
            .filter(|s| self.lines.iter().any(|l| l.step == **s));
        self.shown = match by_step {
            Some(s) => self
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.step == *s)
                .map(|(i, _)| i)
                .collect(),
            None => (0..self.lines.len()).collect(),
        };
        self.search();
    }

    // matches are found again after the lines or the query change
    fn search(&mut self) {
        let q = self.query.to_lowercase();
        self.hits = if q.is_empty() {
            Vec::new()
        } else {
            self.shown
                .iter()
                .enumerate()
                .filter(|(_, i)| self.lines[**i].text.to_lowercase().contains(&q))
                .map(|(p, _)| p)
                .collect()
        };
        self.at = 0;
    }

    fn jump(&mut self, step: isize) {
        if self.hits.is_empty() {
            return;
        }
        let n = self.hits.len() as isize;
        self.at = (self.at as isize + step).rem_euclid(n) as usize;
        self.scroll = self.hits[self.at].saturating_sub(2);
    }
}

pub(super) struct ActionsState {
    pub repo_wide: bool,
    pub list: Vec<RunSummary>,
    pub loaded: Option<Instant>,
    pub loading: bool,
    pub nav: Nav,
    pub detail: Option<RunDetail>,
    pub detail_at: Option<(Instant, u64)>,
    // selected row of the jobs and steps tree
    pub cursor: usize,
    pub dscroll: usize,
    pub log: Option<LogView>,
    pub watching: Option<u64>,
    pub watch_at: Option<Instant>,
    pub watch_busy: bool,
}

pub(super) struct ReleasesState {
    pub list: Vec<ReleaseSummary>,
    pub loaded: Option<Instant>,
    pub loading: bool,
    pub nav: Nav,
    pub dscroll: usize,
}

pub(super) struct ReviewState {
    pub target: Option<u64>,
    pub threads: Vec<Thread>,
    pub loaded_for: Option<u64>,
    pub loaded: Option<Instant>,
    pub loading: bool,
    pub nav: Nav,
    pub dscroll: usize,
}

#[derive(Default)]
pub(super) struct HubGens {
    pub issues: u64,
    pub issue: u64,
    pub labels: u64,
    pub runs: u64,
    pub run: u64,
    pub log: u64,
    pub releases: u64,
    pub threads: u64,
}

pub(super) struct HubState {
    pub info: Option<BackendInfo>,
    pub issues: IssuesState,
    pub actions: ActionsState,
    pub releases: ReleasesState,
    pub review: ReviewState,
    // the newest run of the current branch
    pub latest: Option<RunSummary>,
    pub gens: HubGens,
    pub pending: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JobRow {
    Job(usize),
    Step(usize, usize),
}

pub(super) fn job_rows(d: &RunDetail) -> Vec<JobRow> {
    let mut rows = Vec::new();
    for (j, job) in d.jobs.iter().enumerate() {
        rows.push(JobRow::Job(j));
        rows.extend((0..job.steps.len()).map(|s| JobRow::Step(j, s)));
    }
    rows
}

impl HubState {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            info: None,
            issues: IssuesState {
                view: 0,
                link_pr: None,
                list: Vec::new(),
                loaded: None,
                loading: false,
                nav: Nav::new(now),
                detail: None,
                detail_at: None,
                dscroll: 0,
                labels: Vec::new(),
            },
            actions: ActionsState {
                repo_wide: false,
                list: Vec::new(),
                loaded: None,
                loading: false,
                nav: Nav::new(now),
                detail: None,
                detail_at: None,
                cursor: 0,
                dscroll: 0,
                log: None,
                watching: None,
                watch_at: None,
                watch_busy: false,
            },
            releases: ReleasesState {
                list: Vec::new(),
                loaded: None,
                loading: false,
                nav: Nav::new(now),
                dscroll: 0,
            },
            review: ReviewState {
                target: None,
                threads: Vec::new(),
                loaded_for: None,
                loaded: None,
                loading: false,
                nav: Nav::new(now),
                dscroll: 0,
            },
            latest: None,
            gens: HubGens::default(),
            pending: Vec::new(),
        }
    }

    pub(super) fn busy(&self) -> bool {
        !self.pending.is_empty()
            || self.issues.loading
            || self.actions.loading
            || self.releases.loading
            || self.review.loading
            || self.actions.log.as_ref().is_some_and(|l| l.loading)
    }

    pub(super) fn animating(&self, now: Instant) -> bool {
        self.issues.nav.bar.moving(now)
            || self.actions.nav.bar.moving(now)
            || self.releases.nav.bar.moving(now)
            || self.review.nav.bar.moving(now)
    }

    // the instants at which something here wants to run
    pub(super) fn timers(&self) -> Vec<Instant> {
        let mut v = Vec::new();
        v.extend(self.issues.detail_at.map(|(t, _)| t));
        v.extend(self.actions.detail_at.map(|(t, _)| t));
        v.extend(self.actions.watch_at);
        v
    }

    pub(super) fn hidden(&mut self) {
        self.issues.detail_at = None;
        self.actions.detail_at = None;
        self.actions.watch_at = None;
        self.actions.watch_busy = false;
    }

    // nothing is in flight any more
    pub(super) fn settle(&mut self) {
        self.issues.loading = false;
        self.actions.loading = false;
        self.releases.loading = false;
        self.review.loading = false;
        self.pending.clear();
        if let Some(l) = self.actions.log.as_mut() {
            l.loading = false;
        }
    }

    pub(super) fn len(&self, tab: Tab) -> usize {
        match tab {
            Tab::Issues => self.issues.list.len(),
            Tab::Actions => self.actions.list.len(),
            Tab::Releases => self.releases.list.len(),
            Tab::Review => self.review.threads.len(),
            _ => 0,
        }
    }

    pub(super) fn note(&mut self, h: &HubReq, generation: u64) {
        match h {
            HubReq::Issues(_) | HubReq::Linked { .. } => {
                self.gens.issues = generation;
                self.issues.loading = true;
            }
            HubReq::Issue(_) => self.gens.issue = generation,
            HubReq::Labels => self.gens.labels = generation,
            HubReq::Runs(_) => {
                self.gens.runs = generation;
                self.actions.loading = true;
            }
            HubReq::Run(_) => self.gens.run = generation,
            HubReq::JobLog { .. } => {
                self.gens.log = generation;
                if let Some(l) = self.actions.log.as_mut() {
                    l.loading = true;
                }
            }
            HubReq::Releases => {
                self.gens.releases = generation;
                self.releases.loading = true;
            }
            HubReq::Threads(_) => {
                self.gens.threads = generation;
                self.review.loading = true;
            }
            HubReq::Cancel => {}
            write => self.pending.push(write.op()),
        }
    }

    fn done(&mut self, op: &str) {
        if let Some(i) = self.pending.iter().position(|p| *p == op) {
            self.pending.remove(i);
        }
    }
}

fn csv(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if !out.iter().any(|o| o == p) {
            out.push(p.to_owned());
        }
    }
    out
}

fn hub_req(r: HubReq) -> ForgeReq {
    ForgeReq::Hub(r)
}

impl GitView {
    pub(super) fn hub_hints(&self, tab: Tab) -> Vec<(&'static str, &'static str)> {
        match tab {
            Tab::Issues => vec![
                ("↵", "view"),
                ("n", "new"),
                ("c", "comment"),
                ("X", "close"),
                ("O", "browser"),
            ],
            Tab::Actions if self.hub.actions.log.is_some() => {
                vec![
                    ("j/k", "scroll"),
                    ("/", "search"),
                    ("n/N", "match"),
                    ("esc", "back"),
                ]
            }
            Tab::Actions => vec![
                ("↵", "open"),
                ("w", "watch"),
                ("R", "re-run"),
                ("X", "cancel"),
                ("O", "browser"),
            ],
            Tab::Releases => vec![
                ("↵", "notes"),
                ("n", "new"),
                ("O", "browser"),
                ("y", "copy link"),
            ],
            _ => vec![
                ("c", "reply"),
                ("u", "resolve"),
                ("a", "apply"),
                ("v", "review"),
                ("O", "browser"),
            ],
        }
    }

    fn hub_off(&self) -> bool {
        matches!(self.forge, ForgeState::Off(_))
    }

    fn branch(&self) -> Option<String> {
        self.status.as_ref().and_then(|s| s.branch.clone())
    }

    pub(super) fn review_target(&self) -> Option<u64> {
        self.hub
            .review
            .target
            .or_else(|| self.current_pr.as_ref().map(|p| p.number))
    }

    pub(super) fn run_scope(&self) -> RunScope {
        match (self.hub.actions.repo_wide, self.branch()) {
            (false, Some(b)) => RunScope::Branch(b),
            _ => RunScope::Repo,
        }
    }

    fn request_issues(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        let view = IssueView::ALL[self.hub.issues.view];
        let req = if view == IssueView::Linked {
            let pr = self
                .hub
                .issues
                .link_pr
                .or_else(|| self.current_pr.as_ref().map(|p| p.number));
            HubReq::Linked {
                pr,
                branch: self.branch().unwrap_or_default(),
            }
        } else {
            HubReq::Issues(view)
        };
        self.forge_req(cx, out, hub_req(req));
    }

    fn request_runs(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        let scope = self.run_scope();
        self.forge_req(cx, out, hub_req(HubReq::Runs(scope)));
    }

    // fetches what the open GitHub sub view has not loaded yet or has held for a minute
    pub(super) fn hub_load(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        if self.hub_off() {
            return;
        }
        if self.remote.is_none() {
            self.git(cx, out, GitReq::Remote);
            return;
        }
        let stale =
            |t: Option<Instant>| t.is_none_or(|t| cx.now.saturating_duration_since(t) > STALE_PR);
        match self.tab {
            Tab::Issues => {
                if stale(self.hub.issues.loaded) && !self.hub.issues.loading {
                    self.request_issues(cx, out);
                }
            }
            Tab::Actions => {
                if stale(self.hub.actions.loaded) && !self.hub.actions.loading {
                    self.request_runs(cx, out);
                }
            }
            Tab::Releases => {
                if stale(self.hub.releases.loaded) && !self.hub.releases.loading {
                    self.forge_req(cx, out, hub_req(HubReq::Releases));
                }
            }
            Tab::Review => {
                let target = self.review_target();
                let fresh = self.hub.review.loaded_for == target && !stale(self.hub.review.loaded);
                if let Some(n) = target
                    && !fresh
                    && !self.hub.review.loading
                {
                    self.forge_req(cx, out, hub_req(HubReq::Threads(n)));
                }
            }
            _ => {}
        }
    }

    // the key `r`: load again whatever the open sub view shows
    pub(super) fn hub_reload(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        match self.tab {
            Tab::Issues => {
                self.hub.issues.loaded = None;
                self.hub.issues.loading = false;
            }
            Tab::Actions => {
                self.hub.actions.loaded = None;
                self.hub.actions.loading = false;
            }
            Tab::Releases => {
                self.hub.releases.loaded = None;
                self.hub.releases.loading = false;
            }
            Tab::Review => {
                self.hub.review.loaded = None;
                self.hub.review.loading = false;
            }
            _ => return,
        }
        self.hub_load(cx, out);
    }

    pub(super) fn hub_select(&mut self, tab: Tab, cx: &Ctx) {
        match tab {
            Tab::Issues => {
                let n = self
                    .hub
                    .issues
                    .list
                    .get(self.hub.issues.nav.sel)
                    .map(|i| i.number);
                self.hub.issues.dscroll = 0;
                if let Some(n) = n
                    && self.hub.issues.detail.as_ref().map(|d| d.summary.number) != Some(n)
                {
                    self.hub.issues.detail = None;
                    self.hub.issues.detail_at = Some((cx.now + DETAIL_DELAY, n));
                }
            }
            Tab::Actions => {
                let n = self
                    .hub
                    .actions
                    .list
                    .get(self.hub.actions.nav.sel)
                    .map(|r| r.id);
                self.hub.actions.dscroll = 0;
                self.hub.actions.cursor = 0;
                self.hub.actions.log = None;
                if let Some(n) = n
                    && self.hub.actions.detail.as_ref().map(|d| d.run.id) != Some(n)
                {
                    self.hub.actions.detail = None;
                    self.hub.actions.detail_at = Some((cx.now + DETAIL_DELAY, n));
                }
            }
            Tab::Releases => self.hub.releases.dscroll = 0,
            Tab::Review => self.hub.review.dscroll = 0,
            _ => {}
        }
    }

    // j/k, page keys and the wheel in the detail pane
    pub(super) fn hub_scroll(&mut self, delta: isize) {
        let h = self.view_h.max(1);
        match self.tab {
            Tab::Issues => {
                self.hub.issues.dscroll = self.hub.issues.dscroll.saturating_add_signed(delta)
            }
            Tab::Releases => {
                self.hub.releases.dscroll = self.hub.releases.dscroll.saturating_add_signed(delta)
            }
            Tab::Review => {
                self.hub.review.dscroll = self.hub.review.dscroll.saturating_add_signed(delta)
            }
            Tab::Actions => {
                if let Some(l) = self.hub.actions.log.as_mut() {
                    let max = l.shown.len().saturating_sub(h);
                    l.scroll = l.scroll.saturating_add_signed(delta).min(max);
                } else if let Some(d) = &self.hub.actions.detail {
                    let max = job_rows(d).len().saturating_sub(1);
                    self.hub.actions.cursor = self
                        .hub
                        .actions
                        .cursor
                        .saturating_add_signed(delta)
                        .min(max);
                }
            }
            _ => {}
        }
    }

    // polls the watched run while this view is shown and focused
    pub(super) fn watch_kick(&mut self, cx: &Ctx, out: &mut Vec<Act>) {
        let Some(id) = self.hub.actions.watching else {
            return;
        };
        if !self.shown || !cx.focused || self.hub.actions.watch_busy {
            return;
        }
        self.hub.actions.watch_busy = true;
        self.forge_req(cx, out, hub_req(HubReq::Run(id)));
    }

    pub(super) fn hub_tick(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let mut changed = false;
        if let Some((t, n)) = self.hub.issues.detail_at
            && t <= cx.now
        {
            self.hub.issues.detail_at = None;
            self.forge_req(cx, out, hub_req(HubReq::Issue(n)));
            changed = true;
        }
        if let Some((t, n)) = self.hub.actions.detail_at
            && t <= cx.now
        {
            self.hub.actions.detail_at = None;
            self.forge_req(cx, out, hub_req(HubReq::Run(n)));
            changed = true;
        }
        if self.hub.actions.watch_at.is_some_and(|t| t <= cx.now) {
            self.hub.actions.watch_at = None;
            self.watch_kick(cx, out);
            changed = true;
        }
        changed
    }

    fn set_issues(&mut self, list: Vec<IssueSummary>, cx: &Ctx) {
        let keep = self
            .hub
            .issues
            .list
            .get(self.hub.issues.nav.sel)
            .map(|i| i.number);
        let pos = keep
            .and_then(|n| list.iter().position(|i| i.number == n))
            .unwrap_or(0);
        self.hub.issues.list = list;
        self.hub.issues.loaded = Some(cx.now);
        self.hub.issues.loading = false;
        self.hub.issues.nav.sel = pos;
        self.hub.issues.nav.bar.set(pos as f32, cx.now, GLIDE);
        let now_sel = self.hub.issues.list.get(pos).map(|i| i.number);
        if now_sel != keep || self.hub.issues.detail.is_none() {
            self.hub_select(Tab::Issues, cx);
        }
    }

    fn set_runs(&mut self, list: Vec<RunSummary>, cx: &Ctx) {
        let keep = self
            .hub
            .actions
            .list
            .get(self.hub.actions.nav.sel)
            .map(|r| r.id);
        let pos = keep
            .and_then(|n| list.iter().position(|r| r.id == n))
            .unwrap_or(0);
        self.hub.actions.list = list;
        self.hub.actions.loaded = Some(cx.now);
        self.hub.actions.loading = false;
        self.hub.actions.nav.sel = pos;
        self.hub.actions.nav.bar.set(pos as f32, cx.now, GLIDE);
        let now_sel = self.hub.actions.list.get(pos).map(|r| r.id);
        if now_sel != keep || self.hub.actions.detail.is_none() {
            self.hub_select(Tab::Actions, cx);
        }
    }

    pub(super) fn on_hub(
        &mut self,
        generation: u64,
        resp: &HubResp,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        match resp {
            HubResp::Issues(view, list) => {
                if generation < self.hub.gens.issues
                    || *view != IssueView::ALL[self.hub.issues.view]
                {
                    return false;
                }
                self.set_issues(list.clone(), cx);
            }
            HubResp::Linked(list) => {
                if generation < self.hub.gens.issues
                    || IssueView::ALL[self.hub.issues.view] != IssueView::Linked
                {
                    return false;
                }
                self.set_issues(list.clone(), cx);
            }
            HubResp::Issue(d) => {
                if generation < self.hub.gens.issue {
                    return false;
                }
                let n = d.summary.number;
                if self
                    .hub
                    .issues
                    .list
                    .get(self.hub.issues.nav.sel)
                    .map(|i| i.number)
                    == Some(n)
                {
                    self.hub.issues.detail = Some(d.clone());
                }
                if let Some(i) = self.hub.issues.list.iter_mut().find(|i| i.number == n) {
                    *i = d.summary.clone();
                }
            }
            HubResp::Labels(v) => {
                if generation >= self.hub.gens.labels {
                    self.hub.issues.labels = v.clone();
                }
            }
            HubResp::IssueCreated(i) => {
                self.hub.done("issue-create");
                say(out, Level::Ok, format!("opened issue #{}", i.number));
                out.push(Act::Clipboard(i.url.clone()));
                self.hub.issues.loaded = None;
                self.hub.issues.loading = false;
                self.hub_load(cx, out);
            }
            HubResp::Runs(scope, list) => {
                if generation < self.hub.gens.runs || *scope != self.run_scope() {
                    return false;
                }
                self.set_runs(list.clone(), cx);
            }
            HubResp::Run(d) => {
                if generation < self.hub.gens.run {
                    return false;
                }
                self.on_run(d, cx, out);
            }
            HubResp::Log {
                run,
                job,
                lines,
                truncated,
            } => {
                if generation < self.hub.gens.log {
                    return false;
                }
                if let Some(l) = self
                    .hub
                    .actions
                    .log
                    .as_mut()
                    .filter(|l| l.run == *run && l.job == *job)
                {
                    l.lines = lines.clone();
                    l.truncated = *truncated;
                    l.loading = false;
                    l.scroll = 0;
                    l.rebuild();
                }
            }
            HubResp::Releases(v) => {
                if generation < self.hub.gens.releases {
                    return false;
                }
                let keep = self
                    .hub
                    .releases
                    .list
                    .get(self.hub.releases.nav.sel)
                    .map(|r| r.id);
                let pos = keep
                    .and_then(|n| v.iter().position(|r| r.id == n))
                    .unwrap_or(0);
                self.hub.releases.list = v.clone();
                self.hub.releases.loaded = Some(cx.now);
                self.hub.releases.loading = false;
                self.hub.releases.nav.sel = pos;
                self.hub.releases.nav.bar.set(pos as f32, cx.now, GLIDE);
            }
            HubResp::ReleaseCreated(r) => {
                self.hub.done("release-create");
                say(
                    out,
                    Level::Ok,
                    format!("created release {}", clean(&r.tag, 60)),
                );
                self.hub.releases.loaded = None;
                self.hub.releases.loading = false;
                self.hub_load(cx, out);
            }
            HubResp::Threads(n, v) => {
                if generation < self.hub.gens.threads || Some(*n) != self.review_target() {
                    return false;
                }
                let keep = self
                    .hub
                    .review
                    .threads
                    .get(self.hub.review.nav.sel)
                    .map(|t| t.id.clone());
                let pos = keep
                    .and_then(|k| v.iter().position(|t| t.id == k))
                    .unwrap_or(0);
                self.hub.review.threads = v.clone();
                self.hub.review.loaded_for = Some(*n);
                self.hub.review.loaded = Some(cx.now);
                self.hub.review.loading = false;
                self.hub.review.nav.sel = pos;
                self.hub.review.nav.bar.set(pos as f32, cx.now, GLIDE);
            }
            HubResp::Done(op) => self.hub_done(op, cx, out),
            HubResp::Failed(op, msg) => {
                self.hub.done(op);
                match *op {
                    "issues" | "linked" => self.hub.issues.loading = false,
                    "runs" => self.hub.actions.loading = false,
                    "releases" => self.hub.releases.loading = false,
                    "threads" => self.hub.review.loading = false,
                    "run" => {
                        self.hub.actions.watching = None;
                        self.hub.actions.watch_at = None;
                        self.hub.actions.watch_busy = false;
                    }
                    "log" => self.hub.actions.log = None,
                    _ => {}
                }
                self.report(op, msg, out);
            }
        }
        true
    }

    fn on_run(&mut self, d: &RunDetail, cx: &Ctx, out: &mut Vec<Act>) {
        let id = d.run.id;
        if self.hub.actions.watching == Some(id) {
            self.hub.actions.watch_busy = false;
            if d.run.active() {
                self.hub.actions.watch_at = Some(cx.now + WATCH);
            } else {
                self.hub.actions.watching = None;
                self.hub.actions.watch_at = None;
                let word = d.run.conclusion.word();
                say(
                    out,
                    if d.run.outcome() == crate::git::forge::model::Outcome::Pass {
                        Level::Ok
                    } else {
                        Level::Warn
                    },
                    format!("run #{} finished: {word}", d.run.number),
                );
                if let Some(b) = self.branch() {
                    self.forge_req(cx, out, ForgeReq::Current { branch: b });
                }
            }
        }
        if self
            .hub
            .actions
            .list
            .get(self.hub.actions.nav.sel)
            .map(|r| r.id)
            == Some(id)
        {
            let rows = job_rows(d).len();
            self.hub.actions.cursor = self.hub.actions.cursor.min(rows.saturating_sub(1));
            self.hub.actions.detail = Some(d.clone());
        }
        if let Some(r) = self.hub.actions.list.iter_mut().find(|r| r.id == id) {
            *r = d.run.clone();
        }
        if self.hub.latest.as_ref().is_some_and(|r| r.id == id) {
            self.hub.latest = Some(d.run.clone());
        }
    }

    fn hub_done(&mut self, op: &'static str, cx: &Ctx, out: &mut Vec<Act>) {
        self.hub.done(op);
        let sel_issue = self
            .hub
            .issues
            .list
            .get(self.hub.issues.nav.sel)
            .map(|i| i.number);
        match op {
            "issue-comment" | "issue-state" | "issue-assign" | "issue-labels" => {
                let text = match op {
                    "issue-comment" => "comment added",
                    "issue-state" => "issue updated",
                    "issue-assign" => "assignees updated",
                    _ => "labels updated",
                };
                say(out, Level::Ok, text);
                if let Some(n) = sel_issue {
                    self.forge_req(cx, out, hub_req(HubReq::Issue(n)));
                }
                if op != "issue-comment" {
                    self.hub.issues.loaded = None;
                    self.hub.issues.loading = false;
                    self.request_issues(cx, out);
                }
            }
            "run-act" => {
                say(out, Level::Ok, "run requested");
                if let Some(r) = self.hub.actions.list.get(self.hub.actions.nav.sel) {
                    self.hub.actions.watching = Some(r.id);
                    self.hub.actions.watch_at = Some(cx.now + WATCH);
                }
                self.request_runs(cx, out);
            }
            "thread-reply" | "thread-resolve" | "thread-unresolve" => {
                let text = match op {
                    "thread-reply" => "reply sent",
                    "thread-resolve" => "thread resolved",
                    _ => "thread reopened",
                };
                say(out, Level::Ok, text);
                if let Some(n) = self.review_target() {
                    self.forge_req(cx, out, hub_req(HubReq::Threads(n)));
                }
            }
            _ => {}
        }
    }

    // ---- keys ----

    fn open_url(&self, url: &str, out: &mut Vec<Act>) -> bool {
        if url.is_empty() {
            return false;
        }
        out.push(Act::OpenUrl(url.to_owned()));
        true
    }

    fn copy_url(&self, url: &str, out: &mut Vec<Act>) -> bool {
        if url.is_empty() {
            return false;
        }
        out.push(Act::Clipboard(url.to_owned()));
        say(out, Level::Ok, "copied the link");
        true
    }

    pub(super) fn key_issues(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        if self.hub_off() {
            return false;
        }
        let sel = self.hub.issues.list.get(self.hub.issues.nav.sel).cloned();
        match (k.code, c) {
            (KeyCode::Enter, _) => {
                let Some(i) = sel else {
                    return false;
                };
                self.set_pane(Pane::Detail, cx);
                if self.hub.issues.detail.as_ref().map(|d| d.summary.number) != Some(i.number) {
                    self.forge_req(cx, out, hub_req(HubReq::Issue(i.number)));
                }
                true
            }
            (KeyCode::Esc, _) if self.pane == Pane::Detail => {
                self.set_pane(Pane::List, cx);
                true
            }
            (_, Some('n')) => {
                self.overlay = Some(Overlay::Form(Form::new(
                    "New issue",
                    Purpose::IssueNew,
                    vec![
                        Field::text("title", "", false),
                        Field::text("labels (comma separated)", "", false),
                        Field::text("description", "", true),
                    ],
                )));
                true
            }
            (_, Some('c')) => {
                let Some(i) = sel else {
                    return false;
                };
                self.overlay = Some(Overlay::Form(Form::new(
                    &format!("Comment on #{}", i.number),
                    Purpose::IssueComment(i.number),
                    vec![Field::text("comment", "", true)],
                )));
                true
            }
            (_, Some('X')) => {
                let Some(i) = sel else {
                    return false;
                };
                let open = i.state == IssueState::Closed;
                let (title, verb) = if open {
                    ("Reopen issue", "Reopen")
                } else {
                    ("Close issue", "Close")
                };
                self.confirm(
                    title,
                    format!("{verb} #{} {}?", i.number, clean(&i.title, 60)),
                    vec![Act::Forge(hub_req(HubReq::IssueState {
                        n: i.number,
                        open,
                    }))],
                );
                true
            }
            (_, Some('a' | 'A')) => {
                let Some(i) = sel else {
                    return false;
                };
                let assign = c == Some('a');
                self.forge_req(
                    cx,
                    out,
                    hub_req(HubReq::IssueAssign {
                        n: i.number,
                        assign,
                    }),
                );
                true
            }
            (_, Some('l')) => {
                let Some(i) = sel else {
                    return false;
                };
                if self.hub.issues.labels.is_empty() {
                    self.forge_req(cx, out, hub_req(HubReq::Labels));
                }
                let have = if i.labels.is_empty() {
                    "none".to_owned()
                } else {
                    i.labels.join(", ")
                };
                self.overlay = Some(Overlay::Form(Form::new(
                    &format!("Labels of #{}  (now: {})", i.number, clean(&have, 50)),
                    Purpose::IssueLabels(i.number),
                    vec![
                        Field::text("add (comma separated)", "", false),
                        Field::text("remove (comma separated)", "", false),
                    ],
                )));
                true
            }
            (_, Some('f')) => {
                self.hub.issues.view = (self.hub.issues.view + 1) % IssueView::ALL.len();
                self.hub.issues.loaded = None;
                self.hub.issues.loading = false;
                self.hub.issues.link_pr = None;
                self.request_issues(cx, out);
                say(out, Level::Ok, IssueView::ALL[self.hub.issues.view].label());
                true
            }
            (_, Some('O')) => sel.is_some_and(|i| self.open_url(&i.url, out)),
            (_, Some('y')) => sel.is_some_and(|i| self.copy_url(&i.url, out)),
            _ => false,
        }
    }

    // the key `i` of the pull requests: the issues the selected pull request closes or mentions
    pub(super) fn linked_issues(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some(n) = self.sel_pr().map(|p| p.number) else {
            return false;
        };
        self.hub.issues.view = IssueView::ALL
            .iter()
            .position(|v| *v == IssueView::Linked)
            .unwrap_or(0);
        self.hub.issues.link_pr = Some(n);
        self.hub.issues.loaded = None;
        self.hub.issues.loading = false;
        self.set_tab(Tab::Issues, cx, out);
        true
    }

    // the key `t` of the pull requests: its review threads
    pub(super) fn review_selected_pr(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some(n) = self.sel_pr().map(|p| p.number) else {
            return false;
        };
        self.hub.review.target = Some(n);
        self.hub.review.loaded_for = None;
        self.hub.review.loaded = None;
        self.set_tab(Tab::Review, cx, out);
        true
    }

    pub(super) fn key_actions(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        if self.hub_off() {
            return false;
        }
        let sel = self.hub.actions.list.get(self.hub.actions.nav.sel).cloned();
        let logging = self.hub.actions.log.is_some();
        match (k.code, c) {
            (KeyCode::Enter, _) if self.pane == Pane::List => {
                let Some(r) = sel else {
                    return false;
                };
                self.set_pane(Pane::Detail, cx);
                if self.hub.actions.detail.as_ref().map(|d| d.run.id) != Some(r.id) {
                    self.forge_req(cx, out, hub_req(HubReq::Run(r.id)));
                    if self.hub.actions.detail_at.is_some_and(|(_, n)| n == r.id) {
                        self.hub.actions.detail_at = None;
                    }
                }
                if r.active() && self.hub.actions.watching != Some(r.id) {
                    self.hub.actions.watching = Some(r.id);
                    self.hub.actions.watch_at = Some(cx.now + WATCH);
                }
                true
            }
            (KeyCode::Enter, _) if !logging => self.open_log(false, cx, out),
            (KeyCode::Esc, _) => {
                if logging {
                    self.hub.actions.log = None;
                } else if self.pane == Pane::Detail {
                    self.set_pane(Pane::List, cx);
                } else {
                    return false;
                }
                true
            }
            (_, Some('l')) if self.pane == Pane::Detail => self.open_log(true, cx, out),
            (_, Some('/')) if logging => {
                let q = self
                    .hub
                    .actions
                    .log
                    .as_ref()
                    .map(|l| l.query.clone())
                    .unwrap_or_default();
                self.overlay = Some(Overlay::Form(Form::new(
                    "Search the log",
                    Purpose::LogSearch,
                    vec![Field::text("contains", &q, false)],
                )));
                true
            }
            (_, Some('n' | 'N')) if logging => {
                if let Some(l) = self.hub.actions.log.as_mut() {
                    l.jump(if c == Some('n') { 1 } else { -1 });
                }
                true
            }
            (_, Some('w')) => {
                let Some(r) = sel else {
                    return false;
                };
                if self.hub.actions.watching == Some(r.id) {
                    self.hub.actions.watching = None;
                    self.hub.actions.watch_at = None;
                    say(out, Level::Ok, "stopped watching");
                } else if r.active() {
                    self.hub.actions.watching = Some(r.id);
                    self.hub.actions.watch_busy = false;
                    self.watch_kick(cx, out);
                    say(out, Level::Ok, format!("watching run #{}", r.number));
                } else {
                    say(out, Level::Warn, "that run has finished");
                }
                true
            }
            (_, Some('R' | 'e' | 'X')) => {
                let Some(r) = sel else {
                    return false;
                };
                let act = match c {
                    Some('R') => RunAct::Rerun,
                    Some('e') => RunAct::RerunFailed,
                    _ => RunAct::Cancel,
                };
                if act == RunAct::Cancel && !r.active() {
                    say(out, Level::Warn, "that run is not running");
                    return true;
                }
                self.confirm(
                    "Actions",
                    format!("{} run #{} {}?", act.label(), r.number, clean(&r.name, 50)),
                    vec![Act::Forge(hub_req(HubReq::RunAct { run: r.id, act }))],
                );
                true
            }
            (_, Some('f')) => {
                self.hub.actions.repo_wide = !self.hub.actions.repo_wide;
                self.hub.actions.loaded = None;
                self.hub.actions.loading = false;
                self.request_runs(cx, out);
                let word = if self.hub.actions.repo_wide {
                    "all branches"
                } else {
                    "this branch"
                };
                say(out, Level::Ok, word);
                true
            }
            (_, Some('O')) => sel.is_some_and(|r| self.open_url(&r.url, out)),
            (_, Some('y')) => sel.is_some_and(|r| self.copy_url(&r.url, out)),
            _ => false,
        }
    }

    // the log of the job or step under the cursor
    fn open_log(&mut self, failed_only: bool, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        let Some(d) = self.hub.actions.detail.as_ref() else {
            return false;
        };
        let rows = job_rows(d);
        let Some(row) = rows.get(self.hub.actions.cursor).copied() else {
            return false;
        };
        let (job, step): (&Job, Option<String>) = match row {
            JobRow::Job(j) => (&d.jobs[j], None),
            JobRow::Step(j, s) => (&d.jobs[j], Some(d.jobs[j].steps[s].name.clone())),
        };
        let title = match &step {
            Some(s) => format!("{} › {}", job.name, s),
            None => job.name.clone(),
        };
        let (run, id) = (d.run.id, job.id);
        self.hub.actions.log = Some(LogView {
            run,
            job: id,
            title,
            lines: Vec::new(),
            shown: Vec::new(),
            truncated: false,
            scroll: 0,
            loading: false,
            step,
            query: String::new(),
            hits: Vec::new(),
            at: 0,
        });
        self.forge_req(
            cx,
            out,
            hub_req(HubReq::JobLog {
                run,
                job: id,
                failed_only,
            }),
        );
        true
    }

    pub(super) fn key_releases(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        if self.hub_off() {
            return false;
        }
        let sel = self
            .hub
            .releases
            .list
            .get(self.hub.releases.nav.sel)
            .cloned();
        match (k.code, c) {
            (KeyCode::Enter, _) => {
                if sel.is_none() {
                    return false;
                }
                self.set_pane(Pane::Detail, cx);
                true
            }
            (KeyCode::Esc, _) if self.pane == Pane::Detail => {
                self.set_pane(Pane::List, cx);
                true
            }
            (_, Some('n')) => self.open_release_form(out),
            (_, Some('O')) => sel.is_some_and(|r| self.open_url(&r.url, out)),
            (_, Some('y')) => sel.is_some_and(|r| self.copy_url(&r.url, out)),
            _ => false,
        }
    }

    // a release from the current HEAD: the branch tip, or the commit when HEAD is detached
    fn open_release_form(&mut self, out: &mut Vec<Act>) -> bool {
        let Some(st) = self.status.as_ref() else {
            return false;
        };
        let target = st.branch.clone().or_else(|| st.head.clone());
        let Some(target) = target else {
            say(out, Level::Warn, "there is no commit to release yet");
            return true;
        };
        if st.ahead > 0 {
            say(
                out,
                Level::Warn,
                format!(
                    "{} commit(s) are not pushed; the release is made from the pushed {target}",
                    st.ahead
                ),
            );
        }
        let tag = self
            .hub
            .releases
            .list
            .iter()
            .find(|r| !r.draft)
            .and_then(|r| next_tag(&r.tag))
            .unwrap_or_default();
        self.overlay = Some(Overlay::Form(Form::new(
            &format!("New release from {}", clean(&target, 50)),
            Purpose::ReleaseNew { target },
            vec![
                Field::text("tag", &tag, false),
                Field::text("title", "", false),
                Field::text("notes", "", true),
                Field::toggle("draft", false),
                Field::toggle("pre-release", false),
            ],
        )));
        true
    }

    fn selected_thread(&self) -> Option<&Thread> {
        self.hub.review.threads.get(self.hub.review.nav.sel)
    }

    pub(super) fn thread_suggestions(&self) -> Vec<Suggestion> {
        self.selected_thread()
            .map(suggest::of_thread)
            .unwrap_or_default()
    }

    pub(super) fn key_review(
        &mut self,
        k: &KeyEvent,
        c: Option<char>,
        cx: &Ctx,
        out: &mut Vec<Act>,
    ) -> bool {
        if self.hub_off() {
            return false;
        }
        let sel = self.selected_thread().cloned();
        match (k.code, c) {
            (KeyCode::Enter, _) => {
                if sel.is_none() {
                    return false;
                }
                self.set_pane(Pane::Detail, cx);
                true
            }
            (KeyCode::Esc, _) if self.pane == Pane::Detail => {
                self.set_pane(Pane::List, cx);
                true
            }
            (_, Some('c')) => {
                let Some(t) = sel else {
                    return false;
                };
                self.overlay = Some(Overlay::Form(Form::new(
                    &format!("Reply on {}", clean(&t.place(), 60)),
                    Purpose::ThreadReply { thread: t.id },
                    vec![Field::text("reply", "", true)],
                )));
                true
            }
            (_, Some('u')) => {
                let Some(t) = sel else {
                    return false;
                };
                self.forge_req(
                    cx,
                    out,
                    hub_req(HubReq::ThreadResolve {
                        thread: t.id,
                        resolve: !t.resolved,
                    }),
                );
                true
            }
            (_, Some('a')) => self.apply_suggestion(cx, out),
            (_, Some('v')) => {
                let Some(n) = self.review_target() else {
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
            (_, Some('O')) => sel.is_some_and(|t| {
                t.comments
                    .first()
                    .is_some_and(|c| self.open_url(&c.url, out))
            }),
            (_, Some('y')) => sel.is_some_and(|t| {
                t.comments
                    .first()
                    .is_some_and(|c| self.copy_url(&c.url, out))
            }),
            _ => false,
        }
    }

    fn apply_suggestion(&mut self, cx: &Ctx, out: &mut Vec<Act>) -> bool {
        if self.selected_thread().is_none() {
            return false;
        }
        if !self.can_write(cx, out) {
            return true;
        }
        let all = self.thread_suggestions();
        let Some(s) = all.first().cloned() else {
            say(
                out,
                Level::Warn,
                "this thread has no suggested change that can still be placed",
            );
            return true;
        };
        let more = if all.len() > 1 {
            format!(" ({} suggestions; the first is applied)", all.len())
        } else {
            String::new()
        };
        self.confirm(
            "Apply suggestion",
            format!("Replace {}:{}-{} in your working tree with the change {} suggested?{more} The file is changed on disk; stage it afterwards.", clean(&s.path, 80), s.start, s.end, clean(&s.author, 30)),
            vec![Act::Git(GitReq::ApplySuggestion { path: s.path, start: s.start, end: s.end, lines: s.lines, expect: s.expect })],
        );
        true
    }

    // ---- forms ----

    pub(super) fn hub_submit(&mut self, f: Form, cx: &Ctx, out: &mut Vec<Act>) {
        match &f.purpose {
            Purpose::IssueNew => {
                let title = f.text(0).trim().to_owned();
                if title.is_empty() {
                    say(out, Level::Warn, "an issue needs a title");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                let n = NewIssue {
                    title,
                    labels: csv(f.text(1)),
                    body: f.text(2).trim_end().to_owned(),
                };
                self.forge_req(cx, out, hub_req(HubReq::IssueCreate(n)));
            }
            Purpose::IssueComment(n) => {
                let n = *n;
                let body = f.text(0).trim_end().to_owned();
                if body.trim().is_empty() {
                    say(out, Level::Warn, "write a comment first");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                self.forge_req(cx, out, hub_req(HubReq::IssueComment { n, body }));
            }
            Purpose::IssueLabels(n) => {
                let (add, remove) = (csv(f.text(0)), csv(f.text(1)));
                if add.is_empty() && remove.is_empty() {
                    return;
                }
                self.forge_req(cx, out, hub_req(HubReq::IssueLabels { n: *n, add, remove }));
            }
            Purpose::ReleaseNew { target } => {
                let tag = f.text(0).trim().to_owned();
                if tag.is_empty() || tag.contains(char::is_whitespace) {
                    say(out, Level::Warn, "a release needs a tag without spaces");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                let r = NewRelease {
                    title: if f.text(1).trim().is_empty() {
                        tag.clone()
                    } else {
                        f.text(1).trim().to_owned()
                    },
                    tag,
                    notes: f.text(2).trim_end().to_owned(),
                    target: target.clone(),
                    draft: f.on(3),
                    prerelease: f.on(4),
                };
                self.forge_req(cx, out, hub_req(HubReq::ReleaseCreate(r)));
            }
            Purpose::ThreadReply { thread } => {
                let body = f.text(0).trim_end().to_owned();
                if body.trim().is_empty() {
                    say(out, Level::Warn, "write a reply first");
                    self.overlay = Some(Overlay::Form(f));
                    return;
                }
                let thread = thread.clone();
                self.forge_req(cx, out, hub_req(HubReq::ThreadReply { thread, body }));
            }
            Purpose::LogSearch => {
                let q = f.text(0).trim().to_owned();
                if let Some(l) = self.hub.actions.log.as_mut() {
                    l.query = q;
                    l.search();
                    l.jump(0);
                    if l.hits.is_empty() && !l.query.is_empty() {
                        say(out, Level::Warn, "no match");
                    }
                }
            }
            _ => {}
        }
    }
}
