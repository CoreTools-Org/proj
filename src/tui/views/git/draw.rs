use super::edit::{Field, Form, Purpose};
use super::rail::{RAIL_SLIM, RAIL_W, REMOTE_MIN_H, RailMode, rail_mode};
use super::*;
use crate::git::forge::{CheckState, Decision, Mergeable, Verdict};
use crate::tui::{
    ds::{fit, glyphs},
    theme::{ACCENT, FAINT},
    widgets::{mid_trunc, put, put_right, str_width},
};
use ratatui::{
    buffer::Buffer,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Widget},
};

const TINY_W: u16 = 36;
const TINY_H: u16 = 8;
const BANNER_MIN_H: u16 = 12;
// below this the list and the detail share one pane and the detail slides over the list
pub(super) const SINGLE_PANE_W: u16 = 56;
// the commit box under the changes list, and the list height it needs to fit
const COMMIT_H: u16 = 5;
const COMMIT_MIN_H: u16 = 16;

pub(super) type RowFn = fn(&GitView, usize, usize, &Ctx) -> Line<'static>;

// the detail rect, cleared first when it slides over the list in a single-pane layout
pub(super) fn over(buf: &mut Buffer, left: Rect, right: Option<Rect>) -> Option<Rect> {
    let r = right?;
    if left.width > 0 && r.x < left.right() {
        Clear.render(r, buf);
    }
    Some(r)
}

fn pct(w: u16, p: u32) -> u16 {
    u16::try_from(u32::from(w) * p / 100).unwrap_or(w)
}

pub(super) fn val(e: &Ease, cx: &Ctx) -> f32 {
    if cx.focused { e.value(cx.now) } else { e.to }
}

pub(super) fn spinner(cx: &Ctx) -> &'static str {
    if cx.focused {
        anim::SPINNER[anim::spin_index(cx.epoch, cx.now, SPIN)]
    } else {
        anim::SPINNER[0]
    }
}

// the focused pane's border glides from faint to the accent
pub(super) fn edge(t: &Theme, f: f32) -> Style {
    let f = f.clamp(0.0, 1.0);
    if t.mono() {
        if f > 0.5 { t.bold } else { t.border }
    } else if t.depth == crate::tui::theme::Depth::Ansi16 {
        if f > 0.5 { t.accent } else { t.border }
    } else {
        t.fg(t.tone_rgb(FAINT).mix(t.tone_rgb(ACCENT), anim::ease_out(f)))
    }
}

pub(super) fn title_line(text: &str, t: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled(text.to_owned(), t.bold),
        Span::raw(" "),
    ])
}

// columns every pane gives up on its right, so side-by-side panes get a gutter and the last one a margin
pub(super) const PANE_GAP: u16 = 2;

// takes the rows a bordered box did, so pane heights still add up
pub(super) fn panel(
    buf: &mut Buffer,
    rect: Rect,
    title: Line<'static>,
    style: Style,
    t: &Theme,
) -> Rect {
    panel_meta(buf, rect, title, None, style, t)
}

// the same section with text on the right of its title row
pub(super) fn panel_meta(
    buf: &mut Buffer,
    rect: Rect,
    title: Line<'static>,
    meta: Option<Line<'static>>,
    style: Style,
    t: &Theme,
) -> Rect {
    if rect.width < 4 + PANE_GAP || rect.height < 3 {
        return Rect::new(rect.x, rect.y, 0, 0);
    }
    let r = Rect::new(rect.x, rect.y, rect.width - PANE_GAP, rect.height);
    let mut section = crate::tui::ds::Section::new(title, t).focus(style).inset(1);
    if let Some(m) = meta {
        section = section.meta(m);
    }
    let inner = section.inner(r);
    section.render(r, buf);
    inner
}

// overlays (confirm and result cards, forms) float over the panes, so they keep a rounded frame
pub(super) fn card_panel(buf: &mut Buffer, rect: Rect, title: Line<'static>, style: Style) -> Rect {
    if rect.width < 4 || rect.height < 3 {
        return Rect::new(rect.x, rect.y, 0, 0);
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(style)
        .title(title);
    let inner = block.inner(rect);
    block.render(rect, buf);
    Rect::new(
        inner.x + 1,
        inner.y,
        inner.width.saturating_sub(2),
        inner.height,
    )
}

pub(super) fn ago(then: i64, now: i64) -> String {
    if then <= 0 {
        return String::new();
    }
    let d = (now - then).max(0);
    match d {
        0..45 => "now".to_owned(),
        45..3_600 => format!("{} m", d / 60),
        3_600..86_400 => format!("{} h", d / 3_600),
        86_400..1_209_600 => format!("{} d", d / 86_400),
        _ => format!("{} w", d / 604_800),
    }
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        let mut w = 0;
        for word in para.split_whitespace() {
            let ww = str_width(word);
            if ww > width {
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                    w = 0;
                }
                for c in word.chars() {
                    let cw = str_width(c.encode_utf8(&mut [0; 4]));
                    if w + cw > width {
                        out.push(std::mem::take(&mut line));
                        w = 0;
                    }
                    line.push(c);
                    w += cw;
                }
                continue;
            }
            if w > 0 && w + 1 + ww > width {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            if w > 0 {
                line.push(' ');
                w += 1;
            }
            line.push_str(word);
            w += ww;
        }
        out.push(line);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn graph_line(graph: &str, t: &Theme) -> Vec<Span<'static>> {
    graph
        .chars()
        .enumerate()
        .map(|(i, c)| {
            let (glyph, style) = match c {
                '*' => ("●", t.accent),
                '|' => ("│", t.grad((i as f32 / 12.0).min(1.0))),
                '/' => ("╱", t.grad((i as f32 / 12.0).min(1.0))),
                '\\' => ("╲", t.grad((i as f32 / 12.0).min(1.0))),
                '_' | '-' => ("─", t.faint),
                _ => (" ", t.text),
            };
            Span::styled(glyph, style)
        })
        .collect()
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| str_width(&s.content)).sum()
}

// left spans, then the right ones pushed to the edge when both fit
pub(super) fn two_sided(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    w: usize,
) -> Line<'static> {
    let (lw, rw) = (spans_width(&left), spans_width(&right));
    if lw + rw + 2 <= w {
        left.push(Span::raw(" ".repeat(w - lw - rw)));
        left.extend(right);
    }
    Line::from(left)
}

pub(super) fn verb(op: &str) -> &'static str {
    match op {
        "pull" => "pulling",
        "push" => "pushing",
        "fetch" => "fetching",
        "commit" => "committing",
        "stage" | "unstage" | "apply" => "applying",
        "switch" | "branch" => "switching",
        "checkout-pr" => "checking out",
        "discard" => "discarding",
        "create" => "opening PR",
        "merge" | "merge-branch" => "merging",
        "rebase" => "rebasing",
        "rename-branch" => "renaming",
        "upstream" => "setting upstream",
        "delete-branch" => "deleting",
        "stash" | "stash-apply" | "stash-pop" | "stash-drop" => "stashing",
        _ => "working",
    }
}

impl GitView {
    pub fn draw_core(&mut self, f: &mut Frame, area: Rect, cx: &Ctx) -> Vec<(Rect, Hit)> {
        let mut hits = Vec::new();
        let buf = f.buffer_mut();
        if area.width < TINY_W || area.height < TINY_H {
            self.draw_tiny(buf, area, cx);
            return hits;
        }
        // a left margin; every pane keeps PANE_GAP columns on its right, which is the right margin of the last one
        let m = PANE_GAP.min(area.width / 16);
        let line_w = area.width.saturating_sub(m + PANE_GAP);
        let (mut top, mut bottom) = (area.y, area.bottom());
        if let Some((level, text)) = self.banner(cx)
            && area.height >= BANNER_MIN_H
        {
            let t = &cx.theme;
            let style = match level {
                Level::Ok => t.accent,
                Level::Warn => t.warn,
                Level::Err => t.err,
            };
            put(
                buf,
                area.x + m,
                top,
                &mid_trunc(&text, usize::from(line_w)),
                area.right(),
                style,
            );
            top += 1;
        }
        if area.height >= REMOTE_MIN_H {
            bottom -= 1;
            self.draw_remote(buf, Rect::new(area.x + m, bottom, line_w, 1), cx);
        }
        // tall screens get a breathing row above the panes and above the remote strip
        if area.height >= 30 {
            top += 1;
            bottom -= 1;
        }
        let inner = Rect::new(area.x + m, top, area.width - m, bottom.saturating_sub(top));
        let body = match rail_mode(area.width) {
            mode @ (RailMode::Full | RailMode::Slim) => {
                let rw = if mode == RailMode::Full {
                    RAIL_W
                } else {
                    RAIL_SLIM
                };
                let rw = rw.min(inner.width / 3);
                self.draw_rail(
                    buf,
                    Rect::new(inner.x, inner.y, rw, inner.height),
                    mode == RailMode::Slim,
                    cx,
                    &mut hits,
                );
                Rect::new(inner.x + rw, inner.y, inner.width - rw, inner.height)
            }
            RailMode::Strip => {
                if inner.height > 0 {
                    self.draw_switcher(
                        buf,
                        Rect::new(inner.x, inner.y, inner.width.saturating_sub(PANE_GAP), 1),
                        cx,
                        &mut hits,
                    );
                }
                Rect::new(
                    inner.x,
                    inner.y + inner.height.min(1),
                    inner.width,
                    inner.height.saturating_sub(1),
                )
            }
        };
        if self.not_repo {
            self.draw_message(
                buf,
                body,
                "Git",
                "not a git repository",
                "run git init in a shell to start one",
                cx,
            );
        } else {
            match self.tab {
                Tab::Status => self.draw_status(buf, body, cx, &mut hits),
                Tab::Log => self.draw_log(buf, body, cx, &mut hits),
                Tab::Branches => self.draw_branches(buf, body, cx, &mut hits),
                Tab::Stash => self.draw_stash(buf, body, cx, &mut hits),
                Tab::Prs => self.draw_prs(buf, body, cx, &mut hits),
                Tab::Issues => self.draw_issues(buf, body, cx, &mut hits),
                Tab::Actions => self.draw_actions(buf, body, cx, &mut hits),
                Tab::Releases => self.draw_releases(buf, body, cx, &mut hits),
                Tab::Review => self.draw_review(buf, body, cx, &mut hits),
            }
        }
        self.draw_overlay(buf, area, cx);
        hits
    }

    pub(super) fn banner(&self, cx: &Ctx) -> Option<(Level, String)> {
        if cx.access.write.is_err() {
            return cx.access.banner.clone();
        }
        if let Some(st) = &self.status {
            if let Some(op) = st.op {
                let n = st.conflicted.len();
                let what = if n > 0 {
                    format!("{n} conflicted")
                } else {
                    "no conflicts left".to_owned()
                };
                return Some((
                    Level::Warn,
                    format!(
                        "{} in progress · {what} · fix, stage, commit · {} to stop",
                        op.label(),
                        op.abort_hint()
                    ),
                ));
            }
            if !st.conflicted.is_empty() {
                return Some((
                    Level::Warn,
                    format!(
                        "{} conflicted: resolve in your editor, then stage",
                        st.conflicted.len()
                    ),
                ));
            }
        }
        cx.access.banner.clone()
    }

    fn draw_tiny(&self, buf: &mut Buffer, area: Rect, cx: &Ctx) {
        let t = &cx.theme;
        let (head, dirty) = match &self.status {
            Some(s) => (
                s.branch
                    .clone()
                    .or_else(|| s.head.clone())
                    .unwrap_or_else(|| "detached".to_owned()),
                s.dirty(),
            ),
            None => ("git".to_owned(), 0),
        };
        let head = clean(&head, 40);
        let line = if dirty > 0 {
            format!("{head} ±{dirty}")
        } else {
            head
        };
        if area.height > 0 {
            put(buf, area.x, area.y, &line, area.right(), t.bold);
        }
        if area.height > 1 {
            put(
                buf,
                area.x,
                area.y + 1,
                "enlarge to use git",
                area.right(),
                t.dim,
            );
        }
    }

    pub(super) fn draw_message(
        &self,
        buf: &mut Buffer,
        body: Rect,
        title: &str,
        head: &str,
        tail: &str,
        cx: &Ctx,
    ) {
        let t = &cx.theme;
        let (head, tail) = (clean(head, 200), clean(tail, 200));
        let (head, tail) = (head.as_str(), tail.as_str());
        let inner = panel(buf, body, title_line(title, t), edge(t, 0.0), t);
        if inner.height == 0 {
            return;
        }
        let mid = inner.y + inner.height / 2;
        let x = |s: &str| inner.x + (inner.width.saturating_sub(str_width(s) as u16)) / 2;
        put(
            buf,
            x(head),
            mid.saturating_sub(u16::from(!tail.is_empty())),
            head,
            inner.right(),
            t.bold,
        );
        if !tail.is_empty() && mid < inner.bottom() {
            put(buf, x(tail), mid + 1, tail, inner.right(), t.dim);
        }
    }

    // ---- status ----

    // the list and the detail side by side; on a narrow body the detail slides in over the list while it is open
    pub(super) fn split(&self, body: Rect, cx: &Ctx) -> (Rect, Option<Rect>) {
        let w = body.width;
        if w < SINGLE_PANE_W {
            let v = val(&self.side_open, cx).clamp(0.0, 1.0);
            let off = ((1.0 - v) * f32::from(w)).round() as u16;
            if v < 0.02 || off >= w {
                return (body, None);
            }
            return (
                body,
                Some(Rect::new(body.x + off, body.y, w - off, body.height)),
            );
        }
        let lw = pct(w, 42).clamp(28, 72).min(w);
        (
            Rect::new(body.x, body.y, lw, body.height),
            Some(Rect::new(body.x + lw, body.y, w - lw, body.height)),
        )
    }

    // 1 for the focused pane, gliding to 0 for the others as focus moves
    pub(super) fn pane_focus(&self, pane: Pane, cx: &Ctx) -> f32 {
        let v = val(&self.focus, cx);
        (1.0 - (v - pane.at()).abs()).clamp(0.0, 1.0)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn list_panel(
        &mut self,
        buf: &mut Buffer,
        rect: Rect,
        title: Line<'static>,
        n: usize,
        row: RowFn,
        empty: &str,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        // clicking between rows focuses the list without selecting anything
        hits.push((rect, Hit::List));
        let inner = panel(
            buf,
            rect,
            title,
            edge(&t, self.pane_focus(Pane::List, cx)),
            &t,
        );
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let h = usize::from(inner.height);
        if self.pane == Pane::List {
            self.view_h = h;
        }
        let nav = {
            let nv = self.nav_of();
            nv.fit(h);
            *nv
        };
        if n == 0 {
            put(buf, inner.x, inner.y, empty, inner.right(), t.dim);
            return;
        }
        for k in 0..h.min(n.saturating_sub(nav.top)) {
            let i = nav.top + k;
            let y = inner.y + k as u16;
            let line = row(self, i, usize::from(inner.width), cx);
            buf.set_line(inner.x, y, &line, inner.width);
            hits.push((
                Rect::new(inner.x.saturating_sub(1), y, inner.width + 2, 1),
                Hit::Row(i),
            ));
        }
        let at = if cx.focused {
            nav.bar.value(cx.now)
        } else {
            nav.bar.to
        };
        let by = (at - nav.top as f32).round();
        if by >= 0.0 && (by as usize) < h.min(n) {
            let y = inner.y + by as u16;
            let x = inner.x.saturating_sub(1);
            buf.set_style(Rect::new(x, y, inner.width + 2, 1), t.sel);
            let marker = if self.pane == Pane::List {
                t.accent
            } else {
                t.dim
            };
            put(buf, x, y, "▌", inner.right(), marker);
        }
    }

    fn draw_status(&mut self, buf: &mut Buffer, body: Rect, cx: &Ctx, hits: &mut Vec<(Rect, Hit)>) {
        let t = cx.theme;
        let (left, right) = self.split(body, cx);
        let empty = if self.loading_status {
            format!("{} reading status", spinner(cx))
        } else if let Some(e) = &self.status_err {
            format!("status failed: {}", clean(&first_line(e), 200))
        } else {
            "working tree clean".to_owned()
        };
        if left.width > 0 {
            // the commit box sits under the list when the pane is tall enough for both
            let box_h = if left.height >= COMMIT_MIN_H {
                COMMIT_H
            } else {
                0
            };
            let list = Rect::new(left.x, left.y, left.width, left.height - box_h);
            let dirty = self.status.as_ref().map_or(0, Status::dirty);
            let title = if dirty > 0 {
                format!("Changes  {dirty}")
            } else {
                "Changes".to_owned()
            };
            let n = self.rows.len();
            self.list_panel(
                buf,
                list,
                title_line(&title, &t),
                n,
                GitView::status_row,
                &empty,
                cx,
                hits,
            );
            if box_h > 0 {
                self.draw_commit_box(buf, Rect::new(left.x, list.bottom(), left.width, box_h), cx);
            }
        }
        let Some(r) = over(buf, left, right) else {
            return;
        };
        let key = self.diff_key.clone();
        let avail = usize::from(r.width.saturating_sub(PANE_GAP));
        let (title, meta, stage) = match &key {
            Some(k) => {
                let st = if k.untracked {
                    "untracked"
                } else if k.staged {
                    "staged"
                } else {
                    "unstaged"
                };
                let counts = self
                    .diff_file
                    .as_ref()
                    .map(|f| format!("  +{} −{}", f.added, f.removed))
                    .unwrap_or_default();
                let rest = format!("  {st}{counts}");
                let path = clean(&k.path, 400);
                let hunks = self.diff.starts.len();
                let meta = (hunks > 0)
                    .then(|| format!("hunk {}/{hunks}", (self.diff.cur + 1).min(hunks)))
                    .filter(|m| str_width(&path) + str_width(&rest) + str_width(m) + 2 < avail);
                let room = avail
                    .saturating_sub(
                        str_width(&rest) + meta.as_ref().map_or(0, |m| str_width(m) + 2),
                    )
                    .max(10);
                (format!("{}{rest}", mid_trunc(&path, room)), meta, true)
            }
            None => ("Diff".to_owned(), None, false),
        };
        let note = if !stage {
            "select a file to see its changes".to_owned()
        } else if self.diff_loading {
            format!("{} loading diff", spinner(cx))
        } else {
            self.diff_file
                .as_ref()
                .and_then(|f| f.note.clone())
                .unwrap_or_else(|| "no changes".to_owned())
        };
        let mut pg = std::mem::take(&mut self.diff);
        let focus = self.pane_focus(Pane::Detail, cx);
        let inner = draw_pager(
            buf,
            r,
            &title,
            meta.as_deref(),
            &mut pg,
            &note,
            self.lines,
            true,
            focus,
            cx,
        );
        self.diff = pg;
        if self.pane == Pane::Detail {
            self.view_h = usize::from(inner.height);
        }
        hits.push((r, Hit::Detail));
    }

    // the commit box: the draft message and the keys that commit or amend; the message is written in the form
    fn draw_commit_box(&self, buf: &mut Buffer, r: Rect, cx: &Ctx) {
        let t = &cx.theme;
        let g = glyphs(t);
        let x = r.x + 1;
        let right = r.right().saturating_sub(PANE_GAP);
        if right <= x + 4 || r.height < COMMIT_H {
            return;
        }
        let w = usize::from(right - x);
        for cx0 in x..right {
            put(buf, cx0, r.y, g.rule, right, t.faint);
        }
        put(
            buf,
            x,
            r.y + 1,
            "COMMIT",
            right,
            t.dim.add_modifier(Modifier::BOLD),
        );
        let staged = self.status.as_ref().map_or(0, |s| s.staged.len());
        let mut meta = if staged > 0 {
            format!("{staged} staged")
        } else {
            "nothing staged".to_owned()
        };
        if self.draft.amend {
            meta.push_str(" · amend");
        }
        if str_width(&meta) + 8 < w {
            put_right(
                buf,
                Rect::new(x, r.y + 1, right - x, 1),
                r.y + 1,
                &meta,
                t.dim,
            );
        }
        let subject = self
            .draft
            .msg
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(clean_line);
        match subject {
            Some(s) => {
                put(buf, x, r.y + 2, &fit(t, &s, w), right, t.text);
                let more = self
                    .draft
                    .msg
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count()
                    .saturating_sub(1);
                if more > 0 {
                    put(
                        buf,
                        x,
                        r.y + 3,
                        &fit(t, &format!("and {more} more lines"), w),
                        right,
                        t.faint,
                    );
                }
            }
            None => {
                put(
                    buf,
                    x,
                    r.y + 2,
                    &fit(t, "no message yet", w),
                    right,
                    t.faint,
                );
            }
        }
        let kx = put(buf, x, r.y + 4, "c", right, t.key);
        let kx = put(buf, kx, r.y + 4, " commit   ", right, t.dim);
        let kx = put(buf, kx, r.y + 4, "C", right, t.key);
        put(buf, kx, r.y + 4, " amend", right, t.dim);
    }

    // per-file added and removed lines, from the status's numstat
    fn file_counts(&self, st: &Status, s: Sect, k: usize) -> Option<(u32, u32)> {
        match s {
            Sect::Staged => st.counts.staged.get(&st.staged[k].path).copied(),
            Sect::Unstaged => st.counts.unstaged.get(&st.unstaged[k].path).copied(),
            Sect::Conflicts | Sect::Untracked => None,
        }
    }

    fn status_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let Some(st) = &self.status else {
            return Line::default();
        };
        match self.rows[i] {
            Row::Head(s, n) => {
                let (name, style) = match s {
                    Sect::Conflicts => ("CONFLICTS", t.err),
                    Sect::Staged => ("STAGED", t.dim),
                    Sect::Unstaged => ("UNSTAGED", t.dim),
                    Sect::Untracked => ("UNTRACKED", t.dim),
                };
                Line::from(Span::styled(
                    format!("{name}  {n}"),
                    style.add_modifier(Modifier::BOLD),
                ))
            }
            Row::File(s, k) => {
                let (code, style, orig) = match s {
                    Sect::Conflicts => ('U', t.err, None),
                    Sect::Staged => {
                        let e = &st.staged[k];
                        (e.code, t.ok, e.orig.as_deref())
                    }
                    Sect::Unstaged => {
                        let e = &st.unstaged[k];
                        (e.code, if e.code == 'D' { t.err } else { t.warn }, None)
                    }
                    Sect::Untracked => ('?', t.dim, None),
                };
                let mut right: Vec<Span<'static>> = Vec::new();
                if let Some((a, d)) = self.file_counts(st, s, k) {
                    if a > 0 {
                        right.push(Span::styled(format!("+{a}"), t.ok));
                    }
                    if d > 0 {
                        right.push(Span::styled(
                            format!("{}−{d}", if a > 0 { " " } else { "" }),
                            t.err,
                        ));
                    }
                }
                let rw: usize = right.iter().map(|s| str_width(&s.content)).sum();
                let path = clean(path_of(st, s, k), 400);
                let room = w.saturating_sub(4 + if rw > 0 { rw + 2 } else { 0 }).max(8);
                let mut spans = vec![
                    Span::styled(format!(" {code} "), style),
                    Span::raw(mid_trunc(&path, room)),
                ];
                if let Some(o) = orig {
                    let used = 3 + str_width(&path).min(room);
                    if w > used + rw + 8 {
                        spans.push(Span::styled(
                            format!(" ← {}", mid_trunc(&clean(o, 200), w - used - rw - 6)),
                            t.dim,
                        ));
                    }
                }
                two_sided(spans, right, w)
            }
        }
    }

    // ---- log ----

    fn draw_log(&mut self, buf: &mut Buffer, body: Rect, cx: &Ctx, hits: &mut Vec<(Rect, Hit)>) {
        let t = cx.theme;
        let (left, right) = self.split(body, cx);
        let empty = if self.log.loading {
            format!("{} loading history", spinner(cx))
        } else {
            "no commits yet".to_owned()
        };
        if left.width > 0 {
            let n = self.log.rows.len();
            self.list_panel(
                buf,
                left,
                title_line("Log", &t),
                n,
                GitView::log_row,
                &empty,
                cx,
                hits,
            );
        }
        let right = over(buf, left, right);
        self.draw_side(buf, right, "select a commit to see it", cx, hits);
    }

    fn draw_side(
        &mut self,
        buf: &mut Buffer,
        right: Option<Rect>,
        none: &str,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let Some(r) = right else {
            return;
        };
        let note = if self.side_loading {
            format!("{} loading", spinner(cx))
        } else if self.side_key.is_none() {
            none.to_owned()
        } else {
            "nothing to show".to_owned()
        };
        let title = if self.side_title.is_empty() {
            "Details".to_owned()
        } else {
            mid_trunc(&self.side_title, usize::from(r.width).saturating_sub(6))
        };
        let mut pg = std::mem::take(&mut self.side);
        let focus = self.pane_focus(Pane::Detail, cx);
        let inner = draw_pager(buf, r, &title, None, &mut pg, &note, None, false, focus, cx);
        self.side = pg;
        if self.pane == Pane::Detail {
            self.view_h = usize::from(inner.height);
        }
        hits.push((r, Hit::Detail));
    }

    fn log_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let r = &self.log.rows[i];
        let mut spans = graph_line(&r.graph, t);
        if !r.is_commit() {
            return Line::from(spans);
        }
        spans.push(Span::raw(" "));
        spans.push(Span::styled(clean(&r.hash, 12), t.warn));
        spans.push(Span::raw(" "));
        if !r.refs.is_empty() {
            let mut badge = String::from("(");
            badge.push_str(
                &r.refs
                    .iter()
                    .map(|x| clean(x, 40))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            badge.push_str(") ");
            let style = if r.refs.iter().any(|x| x.starts_with("HEAD")) {
                t.accent.add_modifier(Modifier::BOLD)
            } else {
                t.info
            };
            spans.push(Span::styled(badge, style));
        }
        spans.push(Span::raw(clean(&r.subject, 200)));
        let now = (cx.wall_ms / 1000) as i64;
        let right = vec![
            Span::styled(clean(&r.author, 20), t.dim),
            Span::styled(format!("  {}", ago(r.when, now)), t.faint),
        ];
        two_sided(spans, right, w)
    }

    // ---- branches ----

    fn draw_branches(
        &mut self,
        buf: &mut Buffer,
        body: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        let title = if self.br_filter.is_empty() {
            "Branches".to_owned()
        } else {
            format!("Branches  /{}", clean(&self.br_filter, 30))
        };
        let empty = if self.br_loaded {
            "no branches match"
        } else {
            "loading branches"
        };
        let (left, right) = self.split(body, cx);
        if left.width > 0 {
            let n = self.br_rows.len();
            self.list_panel(
                buf,
                left,
                title_line(&title, &t),
                n,
                GitView::branch_row,
                empty,
                cx,
                hits,
            );
        }
        if let Some(r) = over(buf, left, right) {
            self.draw_branch_detail(buf, r, cx, hits);
        }
    }

    fn branch_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let Some(bi) = self.br_rows[i] else {
            let remote = self.br_rows[i + 1..]
                .iter()
                .flatten()
                .next()
                .is_some_and(|k| self.branches[*k].remote);
            let n = self.branches.iter().filter(|b| b.remote == remote).count();
            let label = if remote { "REMOTE" } else { "LOCAL" };
            return Line::from(Span::styled(
                format!("{label}  {n}"),
                t.dim.add_modifier(Modifier::BOLD),
            ));
        };
        let b = &self.branches[bi];
        let mark = if b.current { "● " } else { "  " };
        let name_style = if b.current {
            t.accent.add_modifier(Modifier::BOLD)
        } else if b.remote {
            t.dim
        } else {
            t.text
        };
        let mut left = vec![
            Span::styled(format!(" {mark}"), t.accent),
            Span::styled(clean(&b.name, 80), name_style),
        ];
        if b.ahead > 0 {
            left.push(Span::styled(format!("  ↑{}", b.ahead), t.ok));
        }
        if b.behind > 0 {
            left.push(Span::styled(format!(" ↓{}", b.behind), t.warn));
        }
        if b.gone {
            left.push(Span::styled("  gone", t.err));
        }
        let now = (cx.wall_ms / 1000) as i64;
        let right = vec![Span::styled(ago(b.time, now), t.dim)];
        // the tip's subject fills whatever room the name and the age leave
        let used = spans_width(&left) + spans_width(&right) + 4;
        if !b.subject.is_empty() && w > used + 6 {
            left.push(Span::styled(
                format!("  {}", fit(t, &clean(&b.subject, 200), w - used)),
                t.faint,
            ));
        }
        two_sided(left, right, w)
    }

    // the selected branch: its tip, upstream and age, what can be done with it, then the tip commit itself
    fn draw_branch_detail(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = cx.theme;
        let focus = self.pane_focus(Pane::Detail, cx);
        hits.push((r, Hit::Detail));
        let Some(b) = self.sel_branch().cloned() else {
            let inner = panel(buf, r, title_line("Branch", &t), edge(&t, focus), &t);
            if inner.height > 0 {
                let msg = if self.br_loaded {
                    "select a branch"
                } else {
                    "loading branches"
                };
                put(buf, inner.x, inner.y, msg, inner.right(), t.dim);
            }
            return;
        };
        let meta = if b.current {
            Some(Line::from(Span::styled("current", t.accent)))
        } else if b.remote {
            Some(Line::from(Span::styled("remote", t.dim)))
        } else {
            None
        };
        let title = mid_trunc(
            &clean(&b.name, 200),
            usize::from(r.width).saturating_sub(14),
        );
        let inner = panel_meta(buf, r, title_line(&title, &t), meta, edge(&t, focus), &t);
        if inner.height == 0 || inner.width == 0 {
            return;
        }
        let lines = self.branch_lines(&b, usize::from(inner.width), cx);
        let info_h = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .min(inner.height);
        for (k, l) in lines.iter().take(usize::from(info_h)).enumerate() {
            buf.set_line(inner.x, inner.y + k as u16, l, inner.width);
        }
        let below = Rect::new(
            inner.x,
            inner.y + info_h,
            inner.width,
            inner.height - info_h,
        );
        if below.height == 0 {
            return;
        }
        let note = if self.side_loading {
            format!("{} loading the tip commit", spinner(cx))
        } else {
            "no commit to show".to_owned()
        };
        let mut pg = std::mem::take(&mut self.side);
        pager_body(buf, r, below, &mut pg, &note, None, false, cx);
        self.side = pg;
        if self.pane == Pane::Detail {
            self.view_h = usize::from(below.height);
        }
    }

    fn branch_lines(&self, b: &Branch, w: usize, cx: &Ctx) -> Vec<Line<'static>> {
        let t = &cx.theme;
        let label = |s: &str| Span::styled(format!("{s:<10}"), t.dim);
        let now = (cx.wall_ms / 1000) as i64;
        let mut out = Vec::new();
        let mut tip = vec![label("tip"), Span::styled(clean(&b.sha, 12), t.warn)];
        if !b.subject.is_empty() {
            tip.push(Span::raw(format!(
                "  {}",
                fit(t, &clean(&b.subject, 200), w.saturating_sub(24).max(8))
            )));
        }
        out.push(Line::from(tip));
        let mut up = vec![label("upstream")];
        if b.remote {
            up.push(Span::styled("this is a remote-tracking branch", t.dim));
        } else {
            match &b.upstream {
                Some(u) => {
                    up.push(Span::raw(clean(u, 60)));
                    if b.gone {
                        up.push(Span::styled("  gone from the remote", t.err));
                    } else {
                        up.push(Span::styled(
                            format!("  ↑{}", b.ahead),
                            if b.ahead > 0 { t.ok } else { t.dim },
                        ));
                        up.push(Span::styled(
                            format!(" ↓{}", b.behind),
                            if b.behind > 0 { t.warn } else { t.dim },
                        ));
                    }
                }
                None => up.push(Span::styled("none · u sets one", t.dim)),
            }
        }
        out.push(Line::from(up));
        let age = ago(b.time, now);
        if !age.is_empty() {
            let when = if age == "now" {
                "just now".to_owned()
            } else {
                format!("{age} ago")
            };
            out.push(Line::from(vec![
                label("updated"),
                Span::styled(when, t.dim),
            ]));
        }
        let keys: &[(&str, &str)] = if b.current {
            &[("n", "new from here"), ("R", "rename"), ("u", "upstream")]
        } else if b.remote {
            &[
                ("↵", "switch"),
                ("m", "merge"),
                ("b", "rebase"),
                ("u", "track"),
                ("n", "new from it"),
            ]
        } else {
            &[
                ("↵", "switch"),
                ("m", "merge"),
                ("b", "rebase"),
                ("R", "rename"),
                ("u", "upstream"),
                ("D", "delete"),
            ]
        };
        let mut row: Vec<Span<'static>> = Vec::new();
        let mut used = 0;
        for (k, l) in keys {
            let piece = str_width(k) + str_width(l) + 4;
            if used + piece > w {
                break;
            }
            row.push(Span::styled((*k).to_owned(), t.key));
            row.push(Span::styled(format!(" {l}   "), t.dim));
            used += piece;
        }
        out.push(Line::from(row));
        out.push(Line::from(Span::styled(glyphs(t).rule.repeat(w), t.faint)));
        out
    }

    // ---- stash ----

    fn draw_stash(&mut self, buf: &mut Buffer, body: Rect, cx: &Ctx, hits: &mut Vec<(Rect, Hit)>) {
        let t = cx.theme;
        let (left, right) = self.split(body, cx);
        let empty = if self.st_loaded {
            "no stashes: n stashes your changes"
        } else {
            "loading stashes"
        };
        if left.width > 0 {
            let n = self.stashes.len();
            self.list_panel(
                buf,
                left,
                title_line("Stash", &t),
                n,
                GitView::stash_row,
                empty,
                cx,
                hits,
            );
        }
        let right = over(buf, left, right);
        self.draw_side(buf, right, "select a stash to see its changes", cx, hits);
    }

    fn stash_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let s = &self.stashes[i];
        let now = (cx.wall_ms / 1000) as i64;
        let left = vec![
            Span::styled(format!(" {}", s.name), t.warn),
            Span::raw(format!("  {}", clean(&s.message, 200))),
        ];
        two_sided(left, vec![Span::styled(ago(s.when, now), t.dim)], w)
    }

    // ---- pull requests ----

    fn draw_prs(&mut self, buf: &mut Buffer, body: Rect, cx: &Ctx, hits: &mut Vec<(Rect, Hit)>) {
        let t = cx.theme;
        if let ForgeState::Off(why) = &self.forge {
            let why = why.clone();
            self.draw_message(
                buf,
                body,
                "Pull requests",
                "no pull requests here",
                &why,
                cx,
            );
            return;
        }
        let (left, right) = self.split(body, cx);
        let empty = if self.prs.loading || self.prs.loaded.is_none() {
            format!("{} loading pull requests", spinner(cx))
        } else {
            "no pull requests match".to_owned()
        };
        if left.width > 0 {
            let title = format!("Pull requests  {}", FILTERS[self.prs.filter].label());
            let n = self.prs.list.len();
            self.list_panel(
                buf,
                left,
                title_line(&title, &t),
                n,
                GitView::pr_row,
                &empty,
                cx,
                hits,
            );
        }
        let Some(r) = over(buf, left, right) else {
            return;
        };
        if self.prs.patch {
            self.draw_side(buf, Some(r), "no patch", cx, hits);
            return;
        }
        let (title, lines) = self.pr_lines(usize::from(r.width.saturating_sub(4)), cx);
        let focus = self.pane_focus(Pane::Detail, cx);
        let inner = panel(
            buf,
            r,
            title_line(
                &mid_trunc(&title, usize::from(r.width).saturating_sub(4)),
                &t,
            ),
            edge(&t, focus),
            &t,
        );
        if inner.height > 0 {
            let h = usize::from(inner.height);
            if self.pane == Pane::Detail {
                self.view_h = h;
            }
            self.prs.dscroll = self.prs.dscroll.min(lines.len().saturating_sub(h));
            for (k, line) in lines.iter().skip(self.prs.dscroll).take(h).enumerate() {
                buf.set_line(inner.x, inner.y + k as u16, line, inner.width);
            }
        }
        hits.push((r, Hit::Detail));
    }

    fn pr_row(&self, i: usize, w: usize, cx: &Ctx) -> Line<'static> {
        let t = &cx.theme;
        let p = &self.prs.list[i];
        let mut left = vec![Span::styled(format!(" #{} ", p.number), t.info)];
        if p.draft {
            left.push(Span::styled("draft ", t.dim));
        }
        left.push(Span::styled(
            clean(&p.title, 120),
            match p.state {
                PrState::Open => t.text,
                PrState::Merged => t.dim,
                PrState::Closed => t.faint,
            },
        ));
        let mut right = Vec::new();
        match p.state {
            PrState::Merged => right.push(Span::styled("merged", t.info)),
            PrState::Closed => right.push(Span::styled("closed", t.err)),
            PrState::Open => {
                let (g, s) = checks_glyph(p.checks, cx);
                right.push(Span::styled(g, s));
                match p.decision {
                    Decision::Approved => {
                        right.push(Span::styled(format!(" ●{}", p.approvals.max(1)), t.ok))
                    }
                    Decision::ChangesRequested => right.push(Span::styled(" ±", t.err)),
                    Decision::Required => right.push(Span::styled(" ○", t.dim)),
                    Decision::None if p.approvals > 0 => {
                        right.push(Span::styled(format!(" ●{}", p.approvals), t.ok))
                    }
                    Decision::None => {}
                }
            }
        }
        two_sided(left, right, w)
    }

    // the right pane text for the selected pull request
    fn pr_lines(&self, w: usize, cx: &Ctx) -> (String, Vec<Line<'static>>) {
        let t = &cx.theme;
        let Some(p) = self.prs.list.get(self.prs.nav.sel) else {
            return (
                "Pull request".to_owned(),
                vec![Line::from(Span::styled("select a pull request", t.dim))],
            );
        };
        let d = self
            .prs
            .detail
            .as_ref()
            .filter(|d| d.summary.number == p.number);
        let p = d.map_or(p, |d| &d.summary);
        let now = (cx.wall_ms / 1000) as i64;
        let mut out: Vec<Line<'static>> = Vec::new();
        out.push(Line::from(vec![
            Span::styled(clean(&p.head_ref, 60), t.accent),
            Span::styled(" → ", t.dim),
            Span::raw(clean(&p.base_ref, 60)),
            Span::styled(
                format!("  by {}  {}", clean(&p.author, 30), ago(p.updated, now)),
                t.dim,
            ),
            Span::styled(format!("  +{}", p.additions), t.ok),
            Span::styled(format!(" −{}", p.deletions), t.err),
        ]));
        let label = |s: &str| Span::styled(format!("{s:<10}"), t.dim);
        let mut checks = vec![label("Checks")];
        match d {
            Some(d) if !d.checks.is_empty() => {
                for c in &d.checks {
                    let (g, s) = match c.state {
                        CheckState::Pass => ("✓", t.ok),
                        CheckState::Fail => ("✗", t.err),
                        CheckState::Pending => (spinner(cx), t.warn),
                        CheckState::Skipped => ("–", t.dim),
                    };
                    checks.push(Span::styled(g, s));
                    checks.push(Span::raw(format!(" {}  ", clean(&c.name, 40))));
                }
            }
            _ => {
                let (g, s) = checks_glyph(p.checks, cx);
                let c = p.checks;
                checks.push(Span::styled(g, s));
                checks.push(Span::raw(format!(
                    " {} passed  {} failed  {} pending",
                    c.passed, c.failed, c.pending
                )));
            }
        }
        out.extend(wrap_spans(checks, w, 10));
        let review = match p.decision {
            Decision::Approved => "approved".to_owned(),
            Decision::ChangesRequested => "changes requested".to_owned(),
            Decision::Required => "review required".to_owned(),
            Decision::None => "no review yet".to_owned(),
        };
        let mut who = String::new();
        if let Some(d) = d {
            let names: Vec<String> = d
                .reviews
                .iter()
                .filter(|r| r.verdict != Verdict::Pending)
                .map(|r| {
                    format!(
                        "{} {}",
                        clean(&r.author, 20),
                        match r.verdict {
                            Verdict::Approved => "approved",
                            Verdict::ChangesRequested => "asked for changes",
                            Verdict::Dismissed => "dismissed",
                            _ => "commented",
                        }
                    )
                })
                .collect();
            who = names.join(", ");
        }
        let review_line = if who.is_empty() {
            review
        } else {
            format!("{review} · {who}")
        };
        out.push(Line::from(vec![
            label("Review"),
            Span::raw(format!("{review_line} · {} comments", p.comments)),
        ]));
        let (merge_text, merge_style) = match p.mergeable {
            Mergeable::Yes => ("yes", t.ok),
            Mergeable::No => ("conflicts with the base", t.err),
            Mergeable::Unknown => ("checking", t.dim),
        };
        let mut merge = vec![label("Mergeable"), Span::styled(merge_text, merge_style)];
        if let Some(d) = d
            && !d.merge_methods.is_empty()
        {
            let names: Vec<&str> = d.merge_methods.iter().map(|m| m.label()).collect();
            merge.push(Span::styled(
                format!(" · allowed: {}", names.join(", ")),
                t.dim,
            ));
        }
        out.push(Line::from(merge));
        if let Some(r) = self.hub.latest.as_ref().filter(|r| r.branch == p.head_ref) {
            out.push(self.run_line(r, label("Actions"), cx));
        }
        out.push(Line::from(Span::styled("─".repeat(w), t.faint)));
        match d {
            None => out.push(Line::from(Span::styled(
                format!("{} loading details", spinner(cx)),
                t.dim,
            ))),
            Some(d) => {
                if d.body.trim().is_empty() {
                    out.push(Line::from(Span::styled("no description", t.dim)));
                }
                for l in wrap(&clean_block(&d.body), w) {
                    out.push(Line::from(l));
                }
                if !d.files.is_empty() {
                    out.push(Line::default());
                    out.push(Line::from(Span::styled(
                        format!("Files ({})", d.files.len()),
                        t.bold,
                    )));
                    for f in &d.files {
                        let name = mid_trunc(&clean(&f.path, 300), w.saturating_sub(14));
                        out.push(Line::from(vec![
                            Span::raw(format!("  {name} ")),
                            Span::styled(format!("+{}", f.additions), t.ok),
                            Span::styled(format!(" −{}", f.deletions), t.err),
                        ]));
                    }
                    out.push(Line::from(Span::styled(
                        "enter in this pane shows the patch",
                        t.faint,
                    )));
                }
            }
        }
        (format!("#{}  {}", p.number, clean(&p.title, 120)), out)
    }

    // ---- overlays ----

    fn draw_overlay(&mut self, buf: &mut Buffer, area: Rect, cx: &Ctx) {
        let t = cx.theme;
        match self.overlay.as_mut() {
            None => {}
            Some(Overlay::Form(f)) => draw_form(buf, area, f, cx),
            Some(Overlay::Confirm(c)) => {
                let cw = area.width.saturating_sub(4).clamp(20, 64).min(area.width);
                let lines = wrap(&clean_block(&c.body), usize::from(cw.saturating_sub(4)));
                let h = (lines.len() as u16 + 4).min(area.height);
                let r = centered(area, cw, h);
                Clear.render(r, buf);
                let inner = card_panel(buf, r, title_line(&c.title, &t), t.warn);
                for (k, l) in lines
                    .iter()
                    .take(usize::from(inner.height.saturating_sub(1)))
                    .enumerate()
                {
                    put(buf, inner.x, inner.y + k as u16, l, inner.right(), t.text);
                }
                if inner.height > 0 {
                    put(
                        buf,
                        inner.x,
                        inner.bottom() - 1,
                        "y yes   n no",
                        inner.right(),
                        t.dim,
                    );
                }
            }
            Some(Overlay::Card(c)) => {
                let cw = area.width.saturating_sub(4).clamp(20, 90).min(area.width);
                let h = (c.lines.len() as u16 + 4)
                    .clamp(6, area.height.max(6))
                    .min(area.height);
                let r = centered(area, cw, h);
                Clear.render(r, buf);
                let style = match c.level {
                    Level::Ok => t.accent,
                    Level::Warn => t.warn,
                    Level::Err => t.err,
                };
                let inner = card_panel(buf, r, title_line(&c.title, &t), style);
                let rows = usize::from(inner.height.saturating_sub(1));
                c.scroll = c.scroll.min(c.lines.len().saturating_sub(rows.max(1)));
                for (k, l) in c.lines.iter().skip(c.scroll).take(rows).enumerate() {
                    put(buf, inner.x, inner.y + k as u16, l, inner.right(), t.text);
                }
                if inner.height > 0 {
                    put(
                        buf,
                        inner.x,
                        inner.bottom() - 1,
                        "esc close   j/k scroll",
                        inner.right(),
                        t.dim,
                    );
                }
            }
        }
    }
}

// body text from a forge or commit: tabs and control characters never reach the terminal
pub(super) fn clean_block(s: &str) -> String {
    s.lines().map(clean_line).collect::<Vec<_>>().join("\n")
}

fn wrap_spans(spans: Vec<Span<'static>>, w: usize, indent: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (i, s) in spans.into_iter().enumerate() {
        let sw = str_width(&s.content);
        // spans after the label come as glyph and name pairs, which stay together
        if i > 1 && i % 2 == 1 && used + sw > w && used > indent {
            lines.push(Line::from(std::mem::take(&mut cur)));
            cur.push(Span::raw(" ".repeat(indent)));
            used = indent;
        }
        used += sw;
        cur.push(s);
    }
    lines.push(Line::from(cur));
    lines
}

fn checks_glyph(c: crate::git::forge::ChecksSummary, cx: &Ctx) -> (String, Style) {
    let t = &cx.theme;
    if c.failed > 0 {
        ("✗".to_owned(), t.err)
    } else if c.pending > 0 {
        (spinner(cx).to_owned(), t.warn)
    } else if c.total() == 0 {
        ("·".to_owned(), t.dim)
    } else {
        ("✓".to_owned(), t.ok)
    }
}

pub(super) fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let (w, h) = (w.min(area.width), h.min(area.height));
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

// draws a scrollable diff in a panel and returns the area inside
#[allow(clippy::too_many_arguments)]
fn draw_pager(
    buf: &mut Buffer,
    rect: Rect,
    title: &str,
    meta: Option<&str>,
    pg: &mut Pager,
    empty: &str,
    lines: Option<LineSel>,
    marker: bool,
    focus: f32,
    cx: &Ctx,
) -> Rect {
    let t = &cx.theme;
    let meta = meta.map(|m| Line::from(Span::styled(m.to_owned(), t.dim)));
    let inner = panel_meta(buf, rect, title_line(title, t), meta, edge(t, focus), t);
    pager_body(buf, rect, inner, pg, empty, lines, marker, cx);
    inner
}

// the rows of a pager inside `inner`; `rect` is the whole pane, whose bottom edge carries the scroll position
#[allow(clippy::too_many_arguments)]
fn pager_body(
    buf: &mut Buffer,
    rect: Rect,
    inner: Rect,
    pg: &mut Pager,
    empty: &str,
    lines: Option<LineSel>,
    marker: bool,
    cx: &Ctx,
) {
    let t = &cx.theme;
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let h = usize::from(inner.height);
    if pg.disp.is_empty() {
        put(buf, inner.x, inner.y, empty, inner.right(), t.dim);
        return;
    }
    pg.scroll = pg.scroll.min(pg.disp.len().saturating_sub(h));
    let range = lines.map(|l| (l.cursor.min(l.anchor), l.cursor.max(l.anchor), l.cursor));
    for (k, d) in pg.disp.iter().skip(pg.scroll).take(h).enumerate() {
        let y = inner.y + k as u16;
        let (prefix, style) = match d.kind {
            DKind::Add => ("+", t.ok),
            DKind::Del => ("-", t.err),
            DKind::Ctx => (" ", t.text),
            DKind::Hunk => ("", t.accent),
            DKind::File => ("", t.accent.add_modifier(Modifier::BOLD)),
            DKind::Meta => ("", t.text),
            DKind::Note => ("", t.dim),
        };
        let in_hunk = d.hunk == pg.cur
            && matches!(d.kind, DKind::Add | DKind::Del | DKind::Ctx | DKind::Hunk);
        let mut gutter = if marker && in_hunk {
            ("▎", t.accent)
        } else {
            (" ", t.text)
        };
        if let Some((lo, hi, cur)) = range
            && d.hunk == pg.cur
            && matches!(d.kind, DKind::Add | DKind::Del)
            && (lo..=hi).contains(&d.line)
        {
            buf.set_style(Rect::new(inner.x, y, inner.width, 1), t.sel);
            gutter = if d.line == cur {
                ("▌", t.warn)
            } else {
                ("▎", t.warn)
            };
        }
        let x = put(buf, inner.x, y, gutter.0, inner.right(), gutter.1);
        let x = put(buf, x, y, prefix, inner.right(), style);
        put(buf, x, y, &d.text, inner.right(), style);
    }
    if pg.disp.len() > h {
        let pct = (pg.scroll + h).min(pg.disp.len()) * 100 / pg.disp.len();
        let label = format!(" {pct}% ");
        let w = label.len() as u16;
        if rect.width > w + 4 {
            put(
                buf,
                rect.right() - w - 2,
                rect.bottom() - 1,
                &label,
                rect.right() - 1,
                t.dim,
            );
        }
    }
}

fn draw_form(buf: &mut Buffer, area: Rect, f: &mut Form, cx: &Ctx) {
    let t = cx.theme;
    let cw = area.width.saturating_sub(4).clamp(24, 72).min(area.width);
    let iw = usize::from(cw.saturating_sub(4));
    let is_commit = matches!(f.purpose, Purpose::Commit);
    let multi_rows = |max: usize| usize::from(area.height.saturating_sub(8)).clamp(3, max);
    let heights: Vec<usize> = f
        .fields
        .iter()
        .map(|fl| match fl {
            Field::Text { buf, .. } if buf.multi => 1 + multi_rows(if is_commit { 8 } else { 5 }),
            Field::Text { .. } => 2,
            _ => 1,
        })
        .collect();
    let total = heights.iter().sum::<usize>() + 3;
    let r = centered(area, cw, total as u16);
    Clear.render(r, buf);
    let inner = card_panel(buf, r, title_line(&clean(&f.title, 100), &t), t.accent);
    let mut y = inner.y;
    let focus = f.focus;
    let limit = inner.bottom().saturating_sub(1);
    for (i, field) in f.fields.iter_mut().enumerate() {
        if y >= limit {
            break;
        }
        let focused = i == focus;
        let label_style = if focused {
            t.accent.add_modifier(Modifier::BOLD)
        } else {
            t.dim
        };
        match field {
            Field::Text { label, buf: tb } => {
                put(buf, inner.x, y, label, inner.right(), label_style);
                if is_commit && i == 0 {
                    let n = tb.subject_len();
                    let style = if n > SUBJECT_MAX { t.warn } else { t.dim };
                    put_right(
                        buf,
                        Rect::new(inner.x, y, inner.width, 1),
                        y,
                        &format!("{n}/{SUBJECT_MAX}"),
                        style,
                    );
                }
                y += 1;
                let rows = heights[i] - 1;
                let lay = tb.layout(iw.saturating_sub(2));
                if lay.cursor.0 < tb.scroll {
                    tb.scroll = lay.cursor.0;
                } else if lay.cursor.0 >= tb.scroll + rows {
                    tb.scroll = lay.cursor.0 + 1 - rows;
                }
                for k in 0..rows {
                    let yy = y + k as u16;
                    if yy >= limit {
                        break;
                    }
                    let bar = if focused {
                        ("▏", t.accent)
                    } else {
                        (" ", t.dim)
                    };
                    put(buf, inner.x, yy, bar.0, inner.right(), bar.1);
                    if let Some(row) = lay.rows.get(tb.scroll + k) {
                        put(
                            buf,
                            inner.x + 2,
                            yy,
                            &clean(row, 400),
                            inner.right(),
                            t.text,
                        );
                    }
                }
                if focused {
                    let (cr, cc) = lay.cursor;
                    let cy = y + (cr - tb.scroll) as u16;
                    let cxp = inner.x + 2 + cc as u16;
                    if cy < limit && cxp < inner.right() {
                        let cell = &mut buf[(cxp, cy)];
                        cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
                    }
                }
                y += rows as u16;
            }
            Field::Toggle { label, on } => {
                let text = format!("[{}] {label}", if *on { "x" } else { " " });
                put(buf, inner.x, y, &text, inner.right(), label_style);
                y += 1;
            }
            Field::Choice { label, opts, at } => {
                let cur = opts.get(*at).map_or("", String::as_str);
                put(
                    buf,
                    inner.x,
                    y,
                    &format!("{label}  ‹ {cur} ›"),
                    inner.right(),
                    label_style,
                );
                y += 1;
            }
        }
    }
    let hint = if is_commit {
        "ctrl-s commit   tab next field   esc keep draft"
    } else {
        "ctrl-s or enter ok   esc close"
    };
    put(
        buf,
        inner.x,
        inner.bottom().saturating_sub(1),
        hint,
        inner.right(),
        t.dim,
    );
}
