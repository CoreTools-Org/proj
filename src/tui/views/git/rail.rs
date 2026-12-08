use super::draw::{ago, panel, spinner, verb};
use super::hubdraw::outcome_glyph;
use super::*;
use crate::git::forge::CheckState;
use crate::tui::{
    ds::glyphs,
    widgets::{put, str_width},
};
use ratatui::{
    buffer::Buffer,
    style::{Modifier, Style},
    text::{Line, Span},
};

const MAX_DOTS: usize = 8;
// between the segments of a remote row
const SEG_GAP: &str = "  ";
// the Git box shows its group labels and the gap between the groups from this many text rows
const GROUPS_H: u16 = 12;

#[derive(Clone, Copy)]
enum RailRow {
    Label(&'static str),
    Gap,
    Entry(Tab),
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| str_width(&s.content)).sum()
}

impl GitView {
    // the count or state a rail entry shows; None while it is unknown or nothing
    pub(super) fn rail_count(&self, tab: Tab, cx: &Ctx) -> Option<(String, Style)> {
        let t = &cx.theme;
        let n = |n: usize| (n > 0).then(|| (n.to_string(), t.dim));
        match tab {
            Tab::Status => {
                let st = self.status.as_ref()?;
                if !st.conflicted.is_empty() {
                    return Some((st.dirty().to_string(), t.err));
                }
                n(st.dirty())
            }
            Tab::Log => None,
            Tab::Branches => self
                .br_loaded
                .then(|| self.branches.iter().filter(|b| !b.remote).count())
                .and_then(n),
            Tab::Stash => self.st_loaded.then_some(self.stashes.len()).and_then(n),
            Tab::Prs => self.prs.loaded.and(Some(self.prs.list.len())).and_then(n),
            Tab::Issues => self
                .hub
                .issues
                .loaded
                .and(Some(self.hub.issues.list.len()))
                .and_then(n),
            Tab::Actions => self
                .hub
                .latest
                .as_ref()
                .map(|r| outcome_glyph(r.outcome(), cx)),
            Tab::Releases => self
                .hub
                .releases
                .loaded
                .and(Some(self.hub.releases.list.len()))
                .and_then(n),
            Tab::Review => {
                let fresh = self.hub.review.loaded.is_some()
                    && self.hub.review.loaded_for == self.review_target();
                fresh
                    .then(|| {
                        self.hub
                            .review
                            .threads
                            .iter()
                            .filter(|th| !th.resolved)
                            .count()
                    })
                    .and_then(n)
            }
        }
    }

    // the Git box: the local and github groups, the open entry on the selection surface
    pub(super) fn draw_rail(
        &self,
        buf: &mut Buffer,
        area: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = &cx.theme;
        hits.push((area, Hit::Rail));
        let focused = self.pane == Pane::Rail;
        let r = panel("Git", None, "").focused(focused).draw(buf, area, t);
        if r.width < 3 || r.height == 0 {
            return;
        }
        let mut rows: Vec<RailRow> = Vec::new();
        let roomy = r.height >= GROUPS_H;
        if roomy {
            rows.push(RailRow::Label("LOCAL"));
        }
        rows.extend(Tab::LOCAL.iter().map(|t| RailRow::Entry(*t)));
        if roomy {
            rows.push(RailRow::Gap);
            rows.push(RailRow::Label("GITHUB"));
        }
        rows.extend(Tab::GITHUB.iter().map(|t| RailRow::Entry(*t)));
        // a short rail scrolls so the open entry stays on screen
        let h = usize::from(r.height);
        let at = rows
            .iter()
            .position(|row| matches!(row, RailRow::Entry(x) if *x == self.tab))
            .unwrap_or(0);
        let top = (at + 1).saturating_sub(h);
        let g = glyphs(t);
        let right = r.right();
        for (k, row) in rows.iter().skip(top).take(h).enumerate() {
            let y = r.y + k as u16;
            match *row {
                RailRow::Label(text) => {
                    put(buf, r.x, y, text, right, t.dim);
                }
                RailRow::Gap => {}
                RailRow::Entry(tab) => {
                    let sel = tab == self.tab;
                    if sel {
                        buf.set_style(Rect::new(r.x, y, r.width, 1), t.sel);
                        let marker = if focused { t.accent } else { t.dim };
                        put(buf, r.x, y, g.bar_lead, right, marker);
                    }
                    let style = if sel { t.bold } else { t.soft };
                    let label = tab.rail_label();
                    let lx = r.x + 2;
                    put(buf, lx, y, label, right, style);
                    if let Some((text, cs)) = self.rail_count(tab, cx) {
                        let cw = str_width(&text) as u16;
                        let cx0 = right.saturating_sub(cw);
                        if cx0 > lx + str_width(label) as u16 {
                            put(buf, cx0, y, &text, right, cs);
                        }
                    }
                    hits.push((Rect::new(r.x, y, r.width, 1), Hit::Tab(tab.index())));
                }
            }
        }
    }

    // on a compact screen the rail is one row of sub view names, one group at a time
    pub(super) fn draw_switcher(
        &self,
        buf: &mut Buffer,
        strip: Rect,
        cx: &Ctx,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let t = &cx.theme;
        hits.push((strip, Hit::Rail));
        let shown: &[Tab] = if self.tab.is_hub() || self.tab == Tab::Prs {
            &Tab::GITHUB
        } else {
            &Tab::LOCAL
        };
        let mut x = strip.x + 1;
        for tab in shown {
            let label = format!(" {} ", tab.label());
            let w = str_width(&label) as u16;
            if x + w > strip.right() {
                break;
            }
            let style = if *tab == self.tab {
                let base = if self.pane == Pane::Rail {
                    t.accent
                } else {
                    t.bold
                };
                base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                t.dim
            };
            put(buf, x, strip.y, &label, strip.right(), style);
            hits.push((Rect::new(x, strip.y, w, 1), Hit::Tab(tab.index())));
            x += w;
        }
    }

    // one dot per check of a pull request: the detail's own checks when loaded, else the summary's counts
    pub(super) fn check_dots(&self, p: &PrSummary, cx: &Ctx) -> Vec<Span<'static>> {
        let t = &cx.theme;
        let g = glyphs(t);
        let pending = if t.ascii { "." } else { "◌" };
        let glyph = |s: &CheckState| match s {
            CheckState::Pass => (g.on, t.ok),
            CheckState::Fail => (g.on, t.err),
            CheckState::Pending => (pending, t.warn),
            CheckState::Skipped => (g.off, t.faint),
        };
        let mut dots: Vec<(&'static str, Style)> = match self
            .prs
            .detail
            .as_ref()
            .filter(|d| d.summary.number == p.number)
        {
            Some(d) if !d.checks.is_empty() => d.checks.iter().map(|c| glyph(&c.state)).collect(),
            _ => {
                let c = p.checks;
                let mut v = Vec::new();
                for (n, s) in [
                    (c.passed, CheckState::Pass),
                    (c.failed, CheckState::Fail),
                    (c.pending, CheckState::Pending),
                    (c.skipped, CheckState::Skipped),
                ] {
                    v.extend(std::iter::repeat_n(glyph(&s), n as usize));
                }
                v
            }
        };
        let more = dots.len().saturating_sub(MAX_DOTS);
        dots.truncate(MAX_DOTS);
        let mut out = Vec::new();
        for (i, (s, st)) in dots.into_iter().enumerate() {
            if i > 0 {
                out.push(Span::raw(" "));
            }
            out.push(Span::styled(s, st));
        }
        if more > 0 {
            out.push(Span::styled(format!(" +{more}"), t.dim));
        }
        out
    }

    // the remote box: the branch and where it stands against its upstream, with the last fetch in the border;
    // the pull request goes on a second row when the box has one
    pub(super) fn draw_remote(&self, buf: &mut Buffer, area: Rect, cx: &Ctx) {
        let t = &cx.theme;
        let now = (cx.wall_ms / 1000) as i64;
        let fetch = self
            .status
            .as_ref()
            .map(|st| match st.fetched.map(|at| ago(at, now)) {
                Some(a) if a == "now" => "fetched just now".to_owned(),
                Some(a) if !a.is_empty() => format!("last fetch {a} ago"),
                _ => "never fetched".to_owned(),
            })
            .unwrap_or_default();
        let r = panel("Remote", None, &fetch).draw(buf, area, t);
        if r.width == 0 || r.height == 0 {
            return;
        }
        let mut segs: Vec<(u8, Vec<Span<'static>>)> = Vec::new();
        if let Some(st) = &self.status {
            let name = st
                .branch
                .clone()
                .or_else(|| st.head.as_ref().map(|h| format!("({h})")))
                .unwrap_or_else(|| "no commits".to_owned());
            segs.push((8, vec![Span::styled(clean(&name, 40), t.bold)]));
            match &st.upstream {
                Some(up) => {
                    segs.push((2, vec![Span::styled(format!("→ {}", clean(up, 40)), t.dim)]));
                    let ahead = if st.ahead > 0 { t.ok } else { t.dim };
                    let behind = if st.behind > 0 { t.warn } else { t.dim };
                    segs.push((
                        7,
                        vec![
                            Span::styled(format!("↑{}", st.ahead), ahead),
                            Span::styled(" to push", t.dim),
                        ],
                    ));
                    segs.push((
                        7,
                        vec![
                            Span::styled(format!("↓{}", st.behind), behind),
                            Span::styled(" to pull", t.dim),
                        ],
                    ));
                }
                None if st.branch.is_some() => segs.push((
                    6,
                    vec![
                        Span::styled("not on the remote yet · ", t.dim),
                        Span::styled("P", t.key),
                        Span::styled(" pushes it", t.dim),
                    ],
                )),
                None => {}
            }
        }
        let mut pr: Vec<(u8, Vec<Span<'static>>)> = Vec::new();
        if let Some(p) = &self.current_pr {
            pr.push((6, vec![Span::styled(format!("PR #{}", p.number), t.text)]));
            pr.push((1, vec![Span::styled(clean(&p.title, 60), t.dim)]));
            let dots = self.check_dots(p, cx);
            if !dots.is_empty() {
                let mut s = vec![Span::styled("checks ", t.dim)];
                s.extend(dots);
                pr.push((5, s));
            }
        }
        let busy: Vec<Span<'static>> = if self.busy() {
            let op = self
                .pending
                .first()
                .or(self.fpending.first())
                .copied()
                .unwrap_or("");
            let text = if op.is_empty() {
                format!("{} reading", spinner(cx))
            } else {
                format!("{} {}", spinner(cx), verb(op))
            };
            vec![Span::styled(text, t.warn)]
        } else {
            Vec::new()
        };
        let bw = spans_width(&busy);
        let avail = usize::from(r.width).saturating_sub(if bw > 0 { bw + 2 } else { 0 });
        let two_rows = r.height >= 2;
        if !two_rows {
            segs.append(&mut pr);
        }
        buf.set_line(r.x, r.y, &fit_segs(segs, avail), r.width);
        if two_rows {
            buf.set_line(r.x, r.y + 1, &fit_segs(pr, usize::from(r.width)), r.width);
        }
        if bw > 0 && usize::from(r.width) > bw {
            buf.set_line(r.right() - bw as u16, r.y, &Line::from(busy), bw as u16);
        }
    }
}

// the segments that fit `avail` columns, the lowest priority going first, joined by gaps
fn fit_segs(mut segs: Vec<(u8, Vec<Span<'static>>)>, avail: usize) -> Line<'static> {
    let total = |segs: &[(u8, Vec<Span<'static>>)]| {
        segs.iter().map(|(_, s)| spans_width(s)).sum::<usize>()
            + SEG_GAP.len() * segs.len().saturating_sub(1)
    };
    while total(segs.as_slice()) > avail && segs.len() > 1 {
        let low = segs.iter().map(|(p, _)| *p).min().unwrap_or(0);
        if let Some(i) = segs.iter().rposition(|(p, _)| *p == low) {
            segs.remove(i);
        }
    }
    let mut line: Vec<Span<'static>> = Vec::new();
    for (i, (_, s)) in segs.into_iter().enumerate() {
        if i > 0 {
            line.push(Span::raw(SEG_GAP));
        }
        line.extend(s);
    }
    Line::from(line)
}
