use super::tokens::{Level, fit, glyphs, surface};
use crate::{
    settings::Motion,
    tui::{
        anim::{FOCUS, Glide, SPARK as EIGHTHS_UP},
        theme::Theme,
        widgets::{Fill, bar, put, str_width},
    },
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use std::time::Instant;

// an open section: a title, optional meta on the right, and a hairline under them. returns the body under the line
pub fn section(buf: &mut Buffer, area: Rect, title: &str, meta: &str, t: &Theme) -> Rect {
    if area.height == 0 || area.width == 0 {
        return Rect::new(area.x, area.y, area.width, 0);
    }
    let right = area.right();
    let mw = str_width(meta) as u16;
    let show = mw > 0 && mw + 2 < area.width;
    let room = if show {
        area.width - mw - 2
    } else {
        area.width
    };
    put(
        buf,
        area.x,
        area.y,
        &fit(t, title, usize::from(room)),
        area.x + room,
        t.bold,
    );
    if show {
        put(buf, right - mw, area.y, meta, right, t.dim);
    }
    if area.height > 1 {
        let g = glyphs(t);
        for x in area.x..right {
            put(buf, x, area.y + 1, g.rule, right, t.faint);
        }
    }
    let top = 2.min(area.height);
    Rect::new(area.x, area.y + top, area.width, area.height - top)
}

// takes the same two rows a bordered box did, so row counts computed for a box still hold
pub struct Section<'a> {
    title: ratatui::text::Line<'a>,
    meta: Option<ratatui::text::Line<'a>>,
    rule: Style,
    glyph: &'static str,
    inset: u16,
}

impl<'a> Section<'a> {
    pub fn new(title: impl Into<ratatui::text::Line<'a>>, t: &Theme) -> Self {
        Self {
            title: title.into(),
            meta: None,
            rule: t.faint,
            glyph: glyphs(t).rule,
            inset: 0,
        }
    }

    // text on the right of the title row
    pub fn meta(mut self, meta: impl Into<ratatui::text::Line<'a>>) -> Self {
        self.meta = Some(meta.into());
        self
    }

    // the focused section's hairline carries this style, usually the accent
    pub fn focus(mut self, s: Style) -> Self {
        self.rule = s;
        self
    }

    pub fn inset(mut self, cols: u16) -> Self {
        self.inset = cols;
        self
    }

    pub fn inner(&self, area: Rect) -> Rect {
        let top = 2.min(area.height);
        let side = if area.width > 2 * self.inset {
            self.inset
        } else {
            0
        };
        Rect::new(
            area.x + side,
            area.y + top,
            area.width - 2 * side,
            area.height - top,
        )
    }
}

// titles written for box borders carry padding spaces; an open section starts flush
fn trimmed(l: ratatui::text::Line<'_>) -> ratatui::text::Line<'_> {
    let mut spans = l.spans;
    while spans.first().is_some_and(|s| s.content.trim().is_empty()) {
        spans.remove(0);
    }
    while spans.last().is_some_and(|s| s.content.trim().is_empty()) {
        spans.pop();
    }
    if let Some(s) = spans.first_mut() {
        s.content = s.content.trim_start().to_owned().into();
    }
    if let Some(s) = spans.last_mut() {
        s.content = s.content.trim_end().to_owned().into();
    }
    ratatui::text::Line::from(spans)
}

impl ratatui::widgets::Widget for Section<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(buf.area);
        if area.height == 0 || area.width == 0 {
            return;
        }
        let title = trimmed(self.title);
        let meta = self.meta.map(trimmed);
        let mw = meta.as_ref().map_or(0, |m| m.width() as u16);
        let show = mw > 0 && mw + 2 < area.width;
        let room = if show {
            area.width - mw - 2
        } else {
            area.width
        };
        buf.set_line(area.x, area.y, &title, room);
        if let (true, Some(m)) = (show, &meta) {
            buf.set_line(area.right() - mw, area.y, m, mw);
        }
        if area.height > 1 {
            for x in area.left()..area.right() {
                buf[(x, area.y + 1)]
                    .set_symbol(self.glyph)
                    .set_style(self.rule);
            }
        }
    }
}

// the row a section's hairline sits on, for the focus line
pub fn rule_of(area: Rect) -> Rect {
    Rect::new(area.x, area.y + 1, area.width, 1)
}

// an accent line that glides from one section's hairline to the next as focus moves
#[derive(Clone, Debug)]
pub struct FocusLine {
    x: Glide,
    y: Glide,
    w: Glide,
    primed: bool,
}

impl FocusLine {
    pub fn new(now: Instant) -> Self {
        Self {
            x: Glide::new(0.0, now),
            y: Glide::new(0.0, now),
            w: Glide::new(0.0, now),
            primed: false,
        }
    }

    pub fn to(&mut self, r: Rect, now: Instant, motion: Motion) {
        let (x, y, w) = (f32::from(r.x), f32::from(r.y), f32::from(r.width));
        if !self.primed {
            self.x.jump(x, now);
            self.y.jump(y, now);
            self.w.jump(w, now);
            self.primed = true;
            return;
        }
        self.x.set_for(x, now, FOCUS * 2, motion);
        self.y.set_for(y, now, FOCUS * 2, motion);
        self.w.set_for(w, now, FOCUS * 2, motion);
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.x.moving(now) || self.y.moving(now) || self.w.moving(now)
    }

    // draws over hairlines and blank cells only, so text it passes over mid-flight stays legible
    pub fn draw(&self, buf: &mut Buffer, clip: Rect, now: Instant, t: &Theme) {
        if !self.primed {
            return;
        }
        let g = glyphs(t);
        let y = self.y.value(now).round() as u16;
        let x0 = self.x.value(now).round() as u16;
        let w = self.w.value(now).round() as u16;
        if y < clip.y || y >= clip.bottom() {
            return;
        }
        let end = (x0 + w).min(clip.right());
        for x in x0.max(clip.x)..end {
            let s = buf[(x, y)].symbol();
            if s == g.rule || s == g.rule_focus || s.trim().is_empty() {
                put(buf, x, y, g.rule_focus, end, t.accent);
            }
        }
    }
}

// a small tag; washed accent where colour allows, bracketed otherwise
pub fn badge(buf: &mut Buffer, x: u16, y: u16, text: &str, right: u16, t: &Theme) -> u16 {
    match surface(t, Level::Raised).and_then(|_| t.wash(crate::tui::theme::ACCENT, 0.14)) {
        Some(bg) => put(
            buf,
            x,
            y,
            &format!(" {text} "),
            right,
            t.accent.patch(t.bold).bg(bg),
        ),
        None if t.mono() || t.ascii => put(buf, x, y, &format!("[{text}]"), right, t.bold),
        None => put(
            buf,
            x,
            y,
            &format!(" {text} "),
            right,
            t.accent
                .patch(t.bold)
                .add_modifier(ratatui::style::Modifier::REVERSED),
        ),
    }
}

// a number in the body style with its label after it, dim: "3 machines"
pub fn stat(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    value: &str,
    label: &str,
    right: u16,
    t: &Theme,
) -> u16 {
    let x = put(buf, x, y, value, right, t.bold);
    let x = put(buf, x, y, " ", right, Style::new());
    put(buf, x, y, label, right, t.dim)
}

// a bar that falls back to ascii
pub fn meter(buf: &mut Buffer, r: Rect, ratio: f64, t: &Theme) {
    if !t.ascii {
        bar(buf, r, ratio, t, &Fill::Gradient);
        return;
    }
    let full = (ratio.clamp(0.0, 1.0) * f64::from(r.width)).round() as u16;
    for i in 0..r.width {
        let (s, st) = if i < full {
            ("#", t.accent)
        } else {
            (".", t.faint)
        };
        put(buf, r.x + i, r.y, s, r.right(), st);
    }
}

// label and figure on one row, the bar under them
pub fn gauge2(buf: &mut Buffer, r: Rect, label: &str, ratio: f64, figure: &str, t: &Theme) {
    if r.height == 0 || r.width == 0 {
        return;
    }
    let right = r.right();
    let fw = str_width(figure) as u16;
    put(
        buf,
        r.x,
        r.y,
        &fit(t, label, usize::from(r.width.saturating_sub(fw + 1))),
        right,
        t.dim,
    );
    if fw < r.width {
        put(buf, right - fw, r.y, figure, right, t.text);
    }
    if r.height > 1 {
        meter(buf, Rect::new(r.x, r.y + 1, r.width, 1), ratio, t);
    }
}

// vertical bars, one per value, `r.height` rows tall in eighths. `reveal` 0..1 draws them in from the left
pub fn bars(buf: &mut Buffer, r: Rect, values: &[u64], reveal: f32, t: &Theme) {
    let n = values.len();
    if n == 0 || r.width == 0 || r.height == 0 {
        return;
    }
    let gap = if usize::from(r.width) >= n * 3 { 1 } else { 0 };
    let slots = super::grid::columns(r.x, r.width, n.min(usize::from(r.width)), gap);
    let max = values.iter().copied().max().unwrap_or(0).max(1) as f64;
    let levels = f64::from(r.height) * 8.0;
    let shown = reveal.clamp(0.0, 1.0) * n as f32;
    for (i, (v, (x, w))) in values.iter().zip(slots).enumerate() {
        let grow = (shown - i as f32).clamp(0.0, 1.0);
        if grow <= 0.0 {
            continue;
        }
        let colour = if t.mono() {
            t.bold
        } else {
            t.grad(i as f32 / (n.max(2) - 1) as f32)
        };
        let eighths = if *v == 0 {
            0
        } else {
            ((*v as f64 / max) * levels * f64::from(grow))
                .round()
                .max(1.0) as u16
        };
        for row in 0..r.height {
            let y = r.bottom() - 1 - row;
            let have = eighths.saturating_sub(row * 8).min(8);
            let (sym, st) = match (have, t.ascii) {
                (0, _) if row == 0 => (if t.ascii { "_" } else { "▁" }, t.faint),
                (0, _) => continue,
                (_, true) => ("#", colour),
                (h, false) => (EIGHTHS_UP[usize::from(h) - 1], colour),
            };
            for dx in 0..w {
                put(buf, x + dx, y, sym, x + w, st);
            }
        }
    }
}

// `key label` as a target; selected draws the label bold on the selection surface
#[allow(clippy::too_many_arguments)]
pub fn button(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    key: &str,
    label: &str,
    selected: bool,
    right: u16,
    t: &Theme,
) -> u16 {
    let base = if selected { t.sel } else { Style::new() };
    let x0 = x;
    let x = put(buf, x, y, key, right, base.patch(t.key));
    let x = put(buf, x, y, "  ", right, base);
    let end = put(
        buf,
        x,
        y,
        label,
        right,
        base.patch(if selected { t.bold } else { t.text }),
    );
    if selected {
        put(
            buf,
            x0.saturating_sub(1),
            y,
            glyphs(t).bar_lead,
            right,
            t.sel.patch(t.accent),
        );
    }
    end
}

// a quiet message where a list would be
pub fn empty(buf: &mut Buffer, r: Rect, text: &str, hint: &str, t: &Theme) {
    if r.height == 0 {
        return;
    }
    put(
        buf,
        r.x,
        r.y,
        &fit(t, text, usize::from(r.width)),
        r.right(),
        t.dim,
    );
    if !hint.is_empty() && r.height > 1 {
        put(
            buf,
            r.x,
            r.y + 1,
            &fit(t, hint, usize::from(r.width)),
            r.right(),
            t.faint,
        );
    }
}

// a thin vertical divider, for side-by-side regions that need one
pub fn vrule(buf: &mut Buffer, x: u16, y: u16, h: u16, t: &Theme) {
    let s = if t.ascii { "|" } else { "│" };
    for dy in 0..h {
        put(buf, x, y + dy, s, x + 1, t.faint);
    }
}

pub fn dot(on: bool, t: &Theme) -> (&'static str, Style) {
    let g = glyphs(t);
    if on { (g.on, t.ok) } else { (g.off, t.faint) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;

    fn row(b: &Buffer, y: u16) -> String {
        (b.area.left()..b.area.right())
            .map(|x| b[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn a_section_is_a_title_a_hairline_and_a_body() {
        let t = Theme::new(Depth::Mono);
        let mut b = Buffer::empty(Rect::new(0, 0, 30, 6));
        let body = section(&mut b, Rect::new(0, 0, 30, 6), "Machines", "3 online", &t);
        assert_eq!(body, Rect::new(0, 2, 30, 4));
        assert!(row(&b, 0).starts_with("Machines") && row(&b, 0).ends_with("3 online"));
        assert_eq!(row(&b, 1), "─".repeat(30));
        let mut n = Buffer::empty(Rect::new(0, 0, 12, 3));
        section(
            &mut n,
            Rect::new(0, 0, 12, 3),
            "A very long title indeed",
            "",
            &t,
        );
        assert!(row(&n, 0).contains('…'));
    }

    #[test]
    fn the_section_widget_takes_a_boxs_rows_and_trims_padded_titles() {
        let t = Theme::new(Depth::Mono);
        let area = Rect::new(0, 0, 30, 6);
        let s = Section::new(ratatui::text::Line::from(" Activity "), &t)
            .meta(" 3/256 ")
            .inset(1);
        assert_eq!(
            s.inner(area),
            Rect::new(1, 2, 28, 4),
            "two rows on top like a box's two borders, inset a column"
        );
        let mut b = Buffer::empty(area);
        ratatui::widgets::Widget::render(s, area, &mut b);
        assert!(
            row(&b, 0).starts_with("Activity") && row(&b, 0).trim_end().ends_with("3/256"),
            "{}",
            row(&b, 0)
        );
        assert_eq!(row(&b, 1), "─".repeat(30));
        let ascii = Theme::new(Depth::Mono).with_ascii(true);
        let mut a = Buffer::empty(area);
        ratatui::widgets::Widget::render(Section::new("Log", &ascii), area, &mut a);
        assert_eq!(row(&a, 1), "-".repeat(30));
        assert_eq!(
            Section::new("x", &t).inset(4).inner(Rect::new(0, 0, 6, 3)),
            Rect::new(0, 2, 6, 1),
            "too narrow to inset"
        );
    }

    #[test]
    fn bars_scale_to_the_peak_and_draw_in_from_the_left() {
        let t = Theme::new(Depth::Mono);
        let mut b = Buffer::empty(Rect::new(0, 0, 4, 2));
        bars(&mut b, Rect::new(0, 0, 4, 2), &[0, 1, 2, 4], 1.0, &t);
        assert_eq!(row(&b, 1), "▁▄██");
        assert_eq!(row(&b, 0), "   █");
        let mut half = Buffer::empty(Rect::new(0, 0, 4, 2));
        bars(&mut half, Rect::new(0, 0, 4, 2), &[4, 4, 4, 4], 0.5, &t);
        assert_eq!(row(&half, 1), "██  ");
    }

    #[test]
    fn the_focus_line_glides_and_settles_on_the_new_rule() {
        let t = Theme::new(Depth::True);
        let t0 = Instant::now();
        let mut f = FocusLine::new(t0);
        f.to(Rect::new(0, 1, 10, 1), t0, Motion::Full);
        assert!(!f.moving(t0), "the first target is a jump");
        f.to(Rect::new(20, 1, 10, 1), t0, Motion::Full);
        assert!(f.moving(t0 + FOCUS / 2));
        let mut b = Buffer::empty(Rect::new(0, 0, 40, 3));
        let area = b.area;
        f.draw(&mut b, area, t0 + FOCUS * 4, &t);
        assert_eq!(
            row(&b, 1),
            format!("{}{}{}", " ".repeat(20), "━".repeat(10), " ".repeat(10))
        );
        let mut off = FocusLine::new(t0);
        off.to(Rect::new(0, 1, 10, 1), t0, Motion::Off);
        off.to(Rect::new(20, 1, 10, 1), t0, Motion::Off);
        assert!(!off.moving(t0));
    }
}
