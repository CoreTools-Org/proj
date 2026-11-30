// drawing of the issues, actions, releases and review sub views
use super::draw::{
    RowFn, ago, clean_block, edge, over, panel, spinner, title_line, two_sided, wrap,
};
use super::hub::{JobRow, LogView, job_rows};
use super::*;
use crate::git::forge::model::{IssueState, IssueView, LogKind, Outcome, RunStatus, RunSummary};
use crate::tui::widgets::{mid_trunc, put};
use ratatui::{
    buffer::Buffer,
    style::{Modifier, Style},
    text::{Line, Span},
};

pub(super) fn outcome_glyph(o: Outcome, cx: &Ctx) -> (String, Style) {
    let t = &cx.theme;
    match o {
        Outcome::Pass => ("✓".to_owned(), t.ok),
        Outcome::Fail => ("✗".to_owned(), t.err),
        Outcome::Running => (spinner(cx).to_owned(), t.warn),
        Outcome::Queued => ("○".to_owned(), t.dim),
        Outcome::Cancelled => ("⊘".to_owned(), t.dim),
        Outcome::Skipped => ("–".to_owned(), t.dim),
    }
}

// `42 s`, `3 m 05 s`, `1 h 02 m`
pub(super) fn span_text(secs: i64) -> String {
    match secs {
        i64::MIN..=0 => String::new(),
        1..60 => format!("{secs} s"),
        60..3_600 => format!("{} m {:02} s", secs / 60, secs % 60),
        _ => format!("{} h {:02} m", secs / 3_600, secs % 3_600 / 60),
    }
}

fn status_word(r: &RunSummary) -> &'static str {
    match r.status {
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::Done => r.conclusion.word(),
    }
}

fn wall(cx: &Ctx) -> i64 {
    (cx.wall_ms / 1000) as i64
}

fn push_wrapped(out: &mut Vec<Line<'static>>, text: &str, w: usize, indent: usize, style: Style) {
    for l in wrap(&clean_block(text), w.saturating_sub(indent).max(1)) {
        out.push(Line::from(Span::styled(
            format!("{}{l}", " ".repeat(indent)),
            style,
        )));
    }
}

// a bordered pane of lines; `marker` is a line that stays in view and is highlighted. returns the inner height
#[allow(clippy::too_many_arguments)]
fn text_pane(
    buf: &mut Buffer,
    r: Rect,
    title: &str,
    lines: &[Line<'static>],
    scroll: &mut usize,
    marker: Option<usize>,
    focus: f32,
    cx: &Ctx,
) -> usize {
    let t = cx.theme;
    let inner = panel(
        buf,
        r,
        title_line(
            &mid_trunc(title, usize::from(r.width).saturating_sub(4)),
            &t,
        ),
        edge(&t, focus),
        &t,
    );
    if inner.height == 0 || inner.width == 0 {
        return 0;
    }
    let h = usize::from(inner.height);
    if let Some(m) = marker {
        if m < *scroll {
            *scroll = m;
        } else if m >= *scroll + h {
            *scroll = m + 1 - h;
        }
    }
    *scroll = (*scroll).min(lines.len().saturating_sub(h));
    for (k, line) in lines.iter().skip(*scroll).take(h).enumerate() {
        let y = inner.y + k as u16;
        buf.set_line(inner.x, y, line, inner.width);
        if marker == Some(*scroll + k) {
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), t.sel);
        }
    }
    h
}

impl GitView {
    fn hub_title(&self, base: &str, what: &str) -> String {
        let mut s = if what.is_empty() {
            base.to_owned()
        } else {
            format!("{base}  {what}")
        };
        if let Some(i) = &self.hub.info {
            s.push_str(&format!(" · {}", i.label()));
        }
        s
    }

    fn loading_or(&self, loading: bool, loaded: bool, what: &str, none: &str, cx: &Ctx) -> String {
        if loading || !loaded {
            format!("{} loading {what}", spinner(cx))
        } else {
            none.to_owned()
        }
    }

    // a one-line run summary with a leading label span, for the pull request pane
    pub(super) fn run_line(&self, r: &RunSummary, label: Span<'static>, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let (g, s) = outcome_glyph(r.outcome(), cx);
        let mut spans = vec![
            label,
            Span::styled(g, s),
            Span::raw(format!(" {} #{}", clean(&r.name, 30), r.number)),
        ];
        spans.push(Span::styled(format!("  {}", status_word(r)), t.dim));
        let d = span_text(r.seconds(wall(cx)));
        if !d.is_empty() {
            spans.push(Span::styled(format!(" · {d}"), t.dim));
        }
        Line::from(spans)
    }

    // ---- issues ----

    pub(super) fn draw_issues(
        &mut self,
        buf: &mut Buffer,
        body: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        if let ForgeState::Off(why) = &self.forge {
            let why = why.clone();
            self.draw_message(buf, body, "Issues", "no issues here", &why, cx);
            return;
        }
        let (left, right) = self.split(body, cx);
        let st = &self.hub.issues;
        let empty = self.loading_or(
            st.loading,
            st.loaded.is_some(),
            "issues",
            "no issues match: f changes the filter",
            cx,
        );
        if left.width > 0 {
            let title = self.hub_title("Issues", IssueView::ALL[self.hub.issues.view].label());
            let n = self.hub.issues.list.len();
            self.list_panel(
                buf,
                left,
                title_line(&title, &t),
                n,
                GitView::issue_row as RowFn,
                &empty,
                cx,
                hits,
            );
        }
        let Some(r) = over(buf, left, right) else {
            return;
        };
        let (title, lines) = self.issue_lines(usize::from(r.width.saturating_sub(4)), cx);
        let focus = self.pane_focus(Pane::Detail, cx);
        let mut sc = self.hub.issues.dscroll;
        let h = text_pane(buf, r, &title, &lines, &mut sc, None, focus, cx);
        self.hub.issues.dscroll = sc;
        if self.pane == Pane::Detail {
            self.view_h = h;
        }
        hits.push((r, Hit::Detail));
    }

    fn issue_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let it = &self.hub.issues.list[i];
        let closed = it.state == IssueState::Closed;
        let mut left = vec![Span::styled(format!(" #{} ", it.number), t.info)];
        if closed {
            left.push(Span::styled("closed ", t.err));
        }
        left.push(Span::styled(
            clean(&it.title, 120),
            if closed { t.dim } else { t.text },
        ));
        for l in it.labels.iter().take(2) {
            left.push(Span::styled(format!(" [{}]", clean(l, 20)), t.faint));
        }
        let mut right = Vec::new();
        if it.comments > 0 {
            right.push(Span::styled(format!("{}c ", it.comments), t.dim));
        }
        right.push(Span::styled(ago(it.updated, wall(cx)), t.faint));
        two_sided(left, right, w)
    }

    fn issue_lines(&self, w: usize, cx: &Ctx) -> (String, Vec<Line<'static>>) {
        let t = &cx.theme;
        let Some(sel) = self.hub.issues.list.get(self.hub.issues.nav.sel) else {
            return (
                "Issue".to_owned(),
                vec![Line::from(Span::styled("select an issue", t.dim))],
            );
        };
        let d = self
            .hub
            .issues
            .detail
            .as_ref()
            .filter(|d| d.summary.number == sel.number);
        let it = d.map_or(sel, |d| &d.summary);
        let now = wall(cx);
        let mut out: Vec<Line<'static>> = Vec::new();
        let (state, style) = if it.state == IssueState::Closed {
            ("closed", t.err)
        } else {
            ("open", t.ok)
        };
        out.push(Line::from(vec![
            Span::styled(state, style),
            Span::styled(
                format!("  by {}  {}", clean(&it.author, 30), ago(it.updated, now)),
                t.dim,
            ),
        ]));
        let label = |s: &str| Span::styled(format!("{s:<10}"), t.dim);
        if !it.labels.is_empty() {
            let names: Vec<String> = it.labels.iter().map(|l| clean(l, 30)).collect();
            out.push(Line::from(vec![
                label("Labels"),
                Span::raw(names.join(", ")),
            ]));
        }
        if !it.assignees.is_empty() {
            let names: Vec<String> = it.assignees.iter().map(|l| clean(l, 30)).collect();
            out.push(Line::from(vec![
                label("Assigned"),
                Span::raw(names.join(", ")),
            ]));
        }
        out.push(Line::from(Span::styled("─".repeat(w), t.faint)));
        match d {
            None => out.push(Line::from(Span::styled(
                format!("{} loading the issue", spinner(cx)),
                t.dim,
            ))),
            Some(d) => {
                if d.body.trim().is_empty() {
                    out.push(Line::from(Span::styled("no description", t.dim)));
                }
                push_wrapped(&mut out, &d.body, w, 0, t.text);
                for c in &d.comments {
                    out.push(Line::default());
                    out.push(Line::from(vec![
                        Span::styled(clean(&c.author, 30), t.accent),
                        Span::styled(format!("  {}", ago(c.created, now)), t.dim),
                    ]));
                    push_wrapped(&mut out, &c.body, w, 2, t.text);
                }
            }
        }
        (format!("#{}  {}", it.number, clean(&it.title, 120)), out)
    }

    // ---- actions ----

    pub(super) fn draw_actions(
        &mut self,
        buf: &mut Buffer,
        body: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        if let ForgeState::Off(why) = &self.forge {
            let why = why.clone();
            self.draw_message(buf, body, "Actions", "no workflow runs here", &why, cx);
            return;
        }
        let (left, right) = self.split(body, cx);
        let st = &self.hub.actions;
        let empty = self.loading_or(
            st.loading,
            st.loaded.is_some(),
            "runs",
            "no workflow runs: f switches between this branch and all",
            cx,
        );
        if left.width > 0 {
            let scope = if self.hub.actions.repo_wide {
                "all branches"
            } else {
                "this branch"
            };
            let title = self.hub_title("Actions", scope);
            let n = self.hub.actions.list.len();
            self.list_panel(
                buf,
                left,
                title_line(&title, &t),
                n,
                GitView::run_row as RowFn,
                &empty,
                cx,
                hits,
            );
        }
        let Some(r) = over(buf, left, right) else {
            return;
        };
        let focus = self.pane_focus(Pane::Detail, cx);
        if let Some(mut log) = self.hub.actions.log.take() {
            let h = draw_log(buf, r, &mut log, focus, cx);
            self.hub.actions.log = Some(log);
            if self.pane == Pane::Detail {
                self.view_h = h;
            }
        } else {
            let (title, lines, marker) = self.run_lines(usize::from(r.width.saturating_sub(4)), cx);
            let mut sc = self.hub.actions.dscroll;
            let h = text_pane(buf, r, &title, &lines, &mut sc, marker, focus, cx);
            self.hub.actions.dscroll = sc;
            if self.pane == Pane::Detail {
                self.view_h = h;
            }
        }
        hits.push((r, Hit::Detail));
    }

    fn run_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let r = &self.hub.actions.list[i];
        let (g, s) = outcome_glyph(r.outcome(), cx);
        let mut left = vec![
            Span::styled(format!(" {g} "), s),
            Span::styled(format!("#{} ", r.number), t.info),
        ];
        left.push(Span::raw(clean(&r.name, 40)));
        if !r.title.is_empty() {
            left.push(Span::styled(format!("  {}", clean(&r.title, 100)), t.dim));
        }
        if self.hub.actions.watching == Some(r.id) {
            left.push(Span::styled("  watching", t.warn));
        }
        let mut right = Vec::new();
        if self.hub.actions.repo_wide && !r.branch.is_empty() {
            right.push(Span::styled(
                format!("{}  ", clean(&r.branch, 24)),
                t.accent,
            ));
        }
        let d = span_text(r.seconds(wall(cx)));
        if !d.is_empty() {
            right.push(Span::styled(format!("{d}  "), t.dim));
        }
        right.push(Span::styled(ago(r.updated, wall(cx)), t.faint));
        two_sided(left, right, w)
    }

    // the title, the lines and the highlighted line of the run pane
    fn run_lines(&self, w: usize, cx: &Ctx) -> (String, Vec<Line<'static>>, Option<usize>) {
        let t = &cx.theme;
        let Some(sel) = self.hub.actions.list.get(self.hub.actions.nav.sel) else {
            return (
                "Run".to_owned(),
                vec![Line::from(Span::styled("select a run", t.dim))],
                None,
            );
        };
        let d = self
            .hub
            .actions
            .detail
            .as_ref()
            .filter(|d| d.run.id == sel.id);
        let run = d.map_or(sel, |d| &d.run);
        let now = wall(cx);
        let label = |s: &str| Span::styled(format!("{s:<10}"), t.dim);
        let mut out: Vec<Line<'static>> = Vec::new();
        out.push(self.run_line(run, label("Status"), cx));
        let mut meta = format!("{} · {}", clean(&run.branch, 40), clean(&run.event, 20));
        if run.attempt > 1 {
            meta.push_str(&format!(" · attempt {}", run.attempt));
        }
        out.push(Line::from(vec![
            label("Source"),
            Span::raw(meta),
            Span::styled(format!("  by {}", clean(&run.actor, 30)), t.dim),
        ]));
        if !run.title.is_empty() {
            out.push(Line::from(vec![
                label("Title"),
                Span::raw(mid_trunc(
                    &clean(&run.title, 200),
                    w.saturating_sub(10).max(8),
                )),
            ]));
        }
        if self.hub.actions.watching == Some(run.id) {
            out.push(Line::from(Span::styled(
                "watching: refreshes every 5 s while this view is open",
                t.warn,
            )));
        }
        out.push(Line::from(Span::styled("─".repeat(w), t.faint)));
        let mut marker = None;
        match d {
            None => out.push(Line::from(Span::styled(
                format!("{} loading jobs", spinner(cx)),
                t.dim,
            ))),
            Some(d) if d.jobs.is_empty() => {
                out.push(Line::from(Span::styled("no jobs yet", t.dim)))
            }
            Some(d) => {
                let rows = job_rows(d);
                let base = out.len();
                for (n, row) in rows.iter().enumerate() {
                    let (o, name, secs, indent) = match *row {
                        JobRow::Job(j) => (
                            d.jobs[j].outcome(),
                            d.jobs[j].name.as_str(),
                            d.jobs[j].seconds(now),
                            0,
                        ),
                        JobRow::Step(j, s) => {
                            let st = &d.jobs[j].steps[s];
                            (st.outcome(), st.name.as_str(), st.seconds(now), 2)
                        }
                    };
                    let (g, gs) = outcome_glyph(o, cx);
                    let mut spans = vec![
                        Span::raw(" ".repeat(indent)),
                        Span::styled(g, gs),
                        Span::raw(format!(" {}", clean(name, 120))),
                    ];
                    let sp = span_text(secs);
                    if !sp.is_empty() {
                        spans.push(Span::styled(format!("  {sp}"), t.dim));
                    }
                    if indent == 0 {
                        for sp in &mut spans {
                            if sp.style == Style::default() {
                                sp.style = t.bold;
                            }
                        }
                    }
                    if n == self.hub.actions.cursor {
                        marker = Some(base + n);
                    }
                    out.push(Line::from(spans));
                }
                out.push(Line::from(Span::styled(
                    "enter opens the log of the job or step",
                    t.faint,
                )));
            }
        }
        (
            format!("#{}  {}", run.number, clean(&run.name, 80)),
            out,
            marker,
        )
    }

    // ---- releases ----

    pub(super) fn draw_releases(
        &mut self,
        buf: &mut Buffer,
        body: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        if let ForgeState::Off(why) = &self.forge {
            let why = why.clone();
            self.draw_message(buf, body, "Releases", "no releases here", &why, cx);
            return;
        }
        let (left, right) = self.split(body, cx);
        let st = &self.hub.releases;
        let empty = self.loading_or(
            st.loading,
            st.loaded.is_some(),
            "releases",
            "no releases yet: n creates one",
            cx,
        );
        if left.width > 0 {
            let title = self.hub_title("Releases", "");
            let n = self.hub.releases.list.len();
            self.list_panel(
                buf,
                left,
                title_line(&title, &t),
                n,
                GitView::release_row as RowFn,
                &empty,
                cx,
                hits,
            );
        }
        let Some(r) = over(buf, left, right) else {
            return;
        };
        let (title, lines) = self.release_lines(usize::from(r.width.saturating_sub(4)), cx);
        let focus = self.pane_focus(Pane::Detail, cx);
        let mut sc = self.hub.releases.dscroll;
        let h = text_pane(buf, r, &title, &lines, &mut sc, None, focus, cx);
        self.hub.releases.dscroll = sc;
        if self.pane == Pane::Detail {
            self.view_h = h;
        }
        hits.push((r, Hit::Detail));
    }

    fn release_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let r = &self.hub.releases.list[i];
        let mut left = vec![Span::styled(format!(" {} ", clean(&r.tag, 40)), t.accent)];
        if r.name != r.tag {
            left.push(Span::raw(clean(&r.name, 100)));
        }
        if r.draft {
            left.push(Span::styled(" draft", t.warn));
        }
        if r.prerelease {
            left.push(Span::styled(" pre-release", t.info));
        }
        two_sided(
            left,
            vec![Span::styled(ago(r.created, wall(cx)), t.faint)],
            w,
        )
    }

    fn release_lines(&self, w: usize, cx: &Ctx) -> (String, Vec<Line<'static>>) {
        let t = &cx.theme;
        let Some(r) = self.hub.releases.list.get(self.hub.releases.nav.sel) else {
            return (
                "Release".to_owned(),
                vec![Line::from(Span::styled("select a release", t.dim))],
            );
        };
        let mut out = vec![Line::from(Span::styled(
            format!(
                "by {}  {}  {} assets",
                clean(&r.author, 30),
                ago(r.created, wall(cx)),
                r.assets
            ),
            t.dim,
        ))];
        out.push(Line::from(Span::styled("─".repeat(w), t.faint)));
        if r.body.trim().is_empty() {
            out.push(Line::from(Span::styled("no release notes", t.dim)));
        }
        push_wrapped(&mut out, &r.body, w, 0, t.text);
        (
            format!("{}  {}", clean(&r.tag, 40), clean(&r.name, 80)),
            out,
        )
    }

    // ---- review threads ----

    pub(super) fn draw_review(
        &mut self,
        buf: &mut Buffer,
        body: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        if let ForgeState::Off(why) = &self.forge {
            let why = why.clone();
            self.draw_message(buf, body, "Review", "no review threads here", &why, cx);
            return;
        }
        let Some(n) = self.review_target() else {
            self.draw_message(
                buf,
                body,
                "Review",
                "no pull request",
                "open one with t in the pull requests, or check out a branch that has one",
                cx,
            );
            return;
        };
        let (left, right) = self.split(body, cx);
        let st = &self.hub.review;
        let empty = self.loading_or(
            st.loading,
            st.loaded.is_some(),
            "threads",
            "no review threads on this pull request",
            cx,
        );
        if left.width > 0 {
            let title = self.hub_title("Review", &format!("#{n}"));
            let count = self.hub.review.threads.len();
            self.list_panel(
                buf,
                left,
                title_line(&title, &t),
                count,
                GitView::thread_row as RowFn,
                &empty,
                cx,
                hits,
            );
        }
        let Some(r) = over(buf, left, right) else {
            return;
        };
        let (title, lines) = self.thread_lines(usize::from(r.width.saturating_sub(4)), cx);
        let focus = self.pane_focus(Pane::Detail, cx);
        let mut sc = self.hub.review.dscroll;
        let h = text_pane(buf, r, &title, &lines, &mut sc, None, focus, cx);
        self.hub.review.dscroll = sc;
        if self.pane == Pane::Detail {
            self.view_h = h;
        }
        hits.push((r, Hit::Detail));
    }

    fn thread_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let th = &self.hub.review.threads[i];
        let (g, s) = if th.resolved {
            ("✓", t.ok)
        } else {
            ("○", t.warn)
        };
        let mut left = vec![
            Span::styled(format!(" {g} "), s),
            Span::raw(clean(&th.place(), 100)),
        ];
        if th.outdated {
            left.push(Span::styled(" outdated", t.faint));
        }
        let who = th
            .comments
            .first()
            .map(|c| clean(&c.author, 20))
            .unwrap_or_default();
        let right = vec![Span::styled(
            format!("{who}  {}c", th.comments.len()),
            t.dim,
        )];
        two_sided(left, right, w)
    }

    fn thread_lines(&self, w: usize, cx: &Ctx) -> (String, Vec<Line<'static>>) {
        let t = &cx.theme;
        let Some(th) = self.hub.review.threads.get(self.hub.review.nav.sel) else {
            return (
                "Thread".to_owned(),
                vec![Line::from(Span::styled("select a thread", t.dim))],
            );
        };
        let now = wall(cx);
        let mut out: Vec<Line<'static>> = Vec::new();
        let (state, style) = if th.resolved {
            ("resolved", t.ok)
        } else {
            ("open", t.warn)
        };
        let mut head = vec![Span::styled(state, style)];
        if th.outdated {
            head.push(Span::styled("  outdated: the code changed since", t.faint));
        }
        out.push(Line::from(head));
        out.push(Line::from(Span::styled("─".repeat(w), t.faint)));
        for c in &th.comments {
            out.push(Line::from(vec![
                Span::styled(clean(&c.author, 30), t.accent),
                Span::styled(format!("  {}", ago(c.created, now)), t.dim),
            ]));
            push_wrapped(&mut out, &c.body, w, 2, t.text);
            out.push(Line::default());
        }
        for s in self.thread_suggestions() {
            out.push(Line::from(Span::styled(
                format!(
                    "Suggested change by {}  lines {}-{}  (a applies it)",
                    clean(&s.author, 30),
                    s.start,
                    s.end
                ),
                t.bold,
            )));
            for l in &s.expect {
                out.push(Line::from(Span::styled(
                    format!("- {}", clean_block(l)),
                    t.err,
                )));
            }
            for l in &s.lines {
                out.push(Line::from(Span::styled(
                    format!("+ {}", clean_block(l)),
                    t.ok,
                )));
            }
        }
        (clean(&th.place(), 100), out)
    }
}

// the log viewer; returns the inner height
fn draw_log(buf: &mut Buffer, r: Rect, log: &mut LogView, focus: f32, cx: &Ctx) -> usize {
    let t = cx.theme;
    let mut title = log.title.clone();
    if log.truncated {
        title.push_str("  (last lines)");
    }
    if !log.query.is_empty() {
        title.push_str(&format!(
            "  /{} {}/{}",
            clean(&log.query, 30),
            if log.hits.is_empty() { 0 } else { log.at + 1 },
            log.hits.len()
        ));
    }
    let inner = panel(
        buf,
        r,
        title_line(
            &mid_trunc(&clean(&title, 300), usize::from(r.width).saturating_sub(4)),
            &t,
        ),
        edge(&t, focus),
        &t,
    );
    if inner.height == 0 || inner.width == 0 {
        return 0;
    }
    let h = usize::from(inner.height);
    if log.shown.is_empty() {
        let msg = if log.loading {
            format!("{} loading the log", spinner(cx))
        } else {
            "no output".to_owned()
        };
        put(buf, inner.x, inner.y, &msg, inner.right(), t.dim);
        return h;
    }
    log.scroll = log.scroll.min(log.shown.len().saturating_sub(h));
    let current = log.hits.get(log.at).copied();
    for k in 0..h {
        let pos = log.scroll + k;
        let Some(idx) = log.shown.get(pos) else {
            break;
        };
        let line = &log.lines[*idx];
        let mut style = match line.kind {
            LogKind::Plain => t.text,
            LogKind::Group => t.accent.add_modifier(Modifier::BOLD),
            LogKind::Error => t.err,
            LogKind::Warn => t.warn,
        };
        let y = inner.y + k as u16;
        if log.hits.binary_search(&pos).is_ok() {
            style = style.add_modifier(Modifier::UNDERLINED);
            if current == Some(pos) {
                buf.set_style(Rect::new(inner.x, y, inner.width, 1), t.sel);
            }
        }
        put(
            buf,
            inner.x,
            y,
            &clean(&line.text, 600),
            inner.right(),
            style,
        );
    }
    h
}
