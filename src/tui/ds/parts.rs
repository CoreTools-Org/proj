use super::tokens::{fit, glyphs};
use crate::tui::{
    theme::Theme,
    widgets::{Fill, bar, put, str_width},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};

// a bar that falls back to ascii
fn meter(buf: &mut Buffer, r: Rect, ratio: f64, t: &Theme) {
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
