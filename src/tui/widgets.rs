use super::anim::{EIGHTHS, Hist, SPARK, spark_level};
use super::theme::{Rgb, Theme};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding},
};

pub fn str_width(s: &str) -> usize {
    Span::raw(s).width()
}

fn char_width(c: char) -> usize {
    let mut b = [0u8; 4];
    str_width(c.encode_utf8(&mut b))
}

// keeps the head and the tail, which carry the most meaning in paths
pub fn mid_trunc(s: &str, max: usize) -> String {
    if str_width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let keep = max - 1;
    let head_w = keep - keep / 2;
    let mut head = String::with_capacity(max * 2);
    let mut w = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw > head_w {
            break;
        }
        head.push(c);
        w += cw;
    }
    let tail_w = keep - w;
    let mut tail: Vec<char> = Vec::with_capacity(tail_w);
    let mut tw = 0;
    for c in s.chars().rev() {
        let cw = char_width(c);
        if tw + cw > tail_w {
            break;
        }
        tail.push(c);
        tw += cw;
    }
    head.push('…');
    head.extend(tail.into_iter().rev());
    head
}

// writes clipped to both the buffer and the given right edge; returns the next column
pub fn put(buf: &mut Buffer, x: u16, y: u16, s: &str, right: u16, style: Style) -> u16 {
    let a = buf.area;
    let right = right.min(a.right());
    if y < a.top() || y >= a.bottom() || x < a.left() || x >= right {
        return x;
    }
    buf.set_stringn(x, y, s, usize::from(right - x), style).0
}

// like `put`, but a string that does not fit before `right` ends in an ellipsis instead of being cut
pub fn put_fit(buf: &mut Buffer, x: u16, y: u16, s: &str, right: u16, style: Style) -> u16 {
    let room = usize::from(right.min(buf.area.right()).saturating_sub(x));
    put(buf, x, y, &ellipsize(s, room), right, style)
}

pub fn put_right(buf: &mut Buffer, area: Rect, y: u16, s: &str, style: Style) -> u16 {
    let w = (str_width(s) as u16).min(area.width);
    let x = area.right() - w;
    put(buf, x, y, s, area.right(), style);
    x
}

pub fn gradient(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    s: &str,
    right: u16,
    t: &Theme,
    base: Style,
) -> u16 {
    let n = s.chars().count().max(2) - 1;
    let mut cx = x;
    let mut b = [0u8; 4];
    for (i, c) in s.chars().enumerate() {
        let st = base.patch(t.grad(i as f32 / n as f32));
        cx = put(buf, cx, y, c.encode_utf8(&mut b), right, st);
    }
    cx
}

pub enum Fill {
    Gradient,
    Solid(Rgb),
}

// smooth horizontal bar with eighth-cell precision
pub fn bar(buf: &mut Buffer, area: Rect, ratio: f64, t: &Theme, fill: &Fill) {
    let w = usize::from(area.width);
    if w == 0 || area.height == 0 || area.y >= buf.area.bottom() {
        return;
    }
    let eighths = (ratio.clamp(0.0, 1.0) * (w * 8) as f64).round() as usize;
    let (full, part) = (eighths / 8, eighths % 8);
    let track = t.track();
    let y = area.y;
    for i in 0..w {
        let x = area.x + i as u16;
        if x >= buf.area.right() {
            break;
        }
        let colour = match fill {
            Fill::Gradient => t.grad_at(i as f32 / (w.max(2) - 1) as f32),
            Fill::Solid(c) => *c,
        };
        let cell = &mut buf[(x, y)];
        cell.reset();
        if i < full || (i == full && part > 0) {
            let glyph = if i < full { "█" } else { EIGHTHS[part - 1] };
            cell.set_symbol(glyph);
            cell.set_style(t.fg(colour));
            if let Some(bg) = track {
                cell.bg = bg;
            }
        } else if let Some(bg) = track {
            cell.bg = bg;
        } else {
            cell.set_symbol("·");
            cell.set_style(t.faint);
        }
    }
}

// a bright head sweeping along the track, for waits with no known length
pub fn sweep(buf: &mut Buffer, area: Rect, phase: f32, t: &Theme) {
    let w = area.width;
    if w == 0 || area.y >= buf.area.bottom() {
        return;
    }
    let head = phase.fract() * (f32::from(w) + 8.0) - 4.0;
    let track = t.track();
    for i in 0..w {
        let x = area.x + i;
        if x >= buf.area.right() {
            break;
        }
        let d = (f32::from(i) - head).abs();
        let cell = &mut buf[(x, area.y)];
        cell.reset();
        if let Some(bg) = track {
            cell.bg = bg;
        }
        if d < 4.0 {
            let glow = 1.0 - d / 4.0;
            cell.set_symbol(if glow > 0.5 { "█" } else { "▓" });
            let c = t.grad_at(f32::from(i) / f32::from(w.max(2) - 1));
            let rgb = t.tone_rgb(super::theme::TRACK).mix(c, glow);
            cell.set_style(t.fg(rgb));
            if t.mono() {
                cell.set_symbol(if glow > 0.5 { "█" } else { "░" });
            }
        } else if track.is_none() {
            cell.set_symbol("·");
            cell.set_style(t.faint);
        }
    }
}

// newest sample on the right; zero samples draw as a faint baseline
pub fn spark(buf: &mut Buffer, area: Rect, h: &Hist, max: f32, t: &Theme, colour: Option<Rgb>) {
    let w = usize::from(area.width);
    if w == 0 || area.y >= buf.area.bottom() {
        return;
    }
    let n = h.len().min(w);
    let first = h.len() - n;
    for i in 0..w {
        let x = area.x + i as u16;
        if x >= buf.area.right() {
            break;
        }
        let slot = (i + n).checked_sub(w).map(|k| h.get(first + k));
        let cell = &mut buf[(x, area.y)];
        match slot.and_then(|v| spark_level(v, max)) {
            Some(l) => {
                let c = colour.unwrap_or_else(|| t.grad_at(l as f32 / 7.0));
                cell.set_symbol(SPARK[l]).set_style(t.fg(c));
            }
            None => {
                cell.set_symbol("▁").set_style(t.faint);
            }
        }
    }
}

// the grid every screen shares, in cells
pub const PAD: u16 = 1;
pub const COL_GAP: usize = 2;
// first columns of a table row: the selection bar and one space
pub const LEAD: u16 = 2;

// cuts to `max` display columns with a trailing ellipsis, never mid-glyph
pub fn ellipsize(s: &str, max: usize) -> String {
    if str_width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

// ellipsized, then padded with spaces to exactly `w` columns
pub fn pad_to(s: &str, w: usize) -> String {
    let mut out = ellipsize(s, w);
    let used = str_width(&out);
    out.extend(std::iter::repeat_n(' ', w.saturating_sub(used)));
    out
}

pub fn right_pad(s: &str, w: usize) -> String {
    let t = ellipsize(s, w);
    let used = str_width(&t);
    let mut out = " ".repeat(w.saturating_sub(used));
    out.push_str(&t);
    out
}

// a rounded panel; `ring` is the focus tween, 0 idle and 1 focused
pub fn panel_block<'a>(title: &'a str, t: &Theme, ring: f32) -> Block<'a> {
    let mut b = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.ring(ring))
        .padding(Padding::horizontal(PAD));
    if !title.is_empty() {
        b = b.title(Line::from(vec![
            Span::raw(" "),
            Span::styled(title, t.bold),
            Span::raw(" "),
        ]));
    }
    b
}

// a centred modal card with an accent gradient edge; returns the inside
pub fn card(f: &mut Frame, area: Rect, w: u16, h: u16, title: &str, t: &Theme) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.accent)
        .title(
            Line::from(vec![
                Span::raw(" "),
                Span::styled(title, t.bold),
                Span::raw(" "),
            ])
            .centered(),
        )
        .padding(Padding::horizontal(2));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if !t.mono() {
        let buf = f.buffer_mut();
        let span = f32::from(rect.width.max(2) - 1);
        for y in rect.top()..rect.bottom() {
            for x in rect.left()..rect.right() {
                let edge = y == rect.top()
                    || y + 1 == rect.bottom()
                    || x == rect.left()
                    || x + 1 == rect.right();
                let cell = &mut buf[(x, y)];
                if edge
                    && cell.modifier.is_empty()
                    && cell
                        .symbol()
                        .chars()
                        .all(|c| ('\u{2500}'..='\u{257f}').contains(&c))
                {
                    cell.fg = t.color(t.grad_at(f32::from(x - rect.x) / span));
                }
            }
        }
    }
    inner
}

// `label  value` on one row, the label dim and padded to `label_w`; returns the next column
#[derive(Clone, Copy, Debug)]
pub struct KvRow<'a> {
    pub label: &'a str,
    pub label_w: usize,
    pub value: &'a str,
    pub style: Style,
}

pub fn kv(buf: &mut Buffer, x: u16, y: u16, right: u16, row: KvRow, t: &Theme) -> u16 {
    let KvRow {
        label,
        label_w,
        value,
        style: vstyle,
    } = row;
    let x = put(buf, x, y, &pad_to(label, label_w), right, t.dim);
    let x = put(buf, x, y, " ", right, Style::new());
    let room = usize::from(right.saturating_sub(x));
    put(buf, x, y, &ellipsize(value, room), right, vstyle)
}

// `label  ████░░░░  text` on one row; the bar takes what the label and text leave
pub fn gauge(
    buf: &mut Buffer,
    area: Rect,
    label: &str,
    label_w: usize,
    ratio: f64,
    text: &str,
    t: &Theme,
) {
    if area.width == 0 {
        return;
    }
    let right = area.right();
    let x = put(buf, area.x, area.y, &pad_to(label, label_w), right, t.dim);
    let x = x + 1;
    let tw = str_width(text) as u16;
    let bar_w = right
        .saturating_sub(x + tw + 1)
        .max(4)
        .min(right.saturating_sub(x));
    bar(
        buf,
        Rect::new(x, area.y, bar_w, 1),
        ratio,
        t,
        &Fill::Gradient,
    );
    put(buf, x + bar_w + 1, area.y, text, right, t.text);
}

#[derive(Clone, Debug, Default)]
pub struct Txt {
    pub text: String,
    pub style: Style,
}

impl Txt {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Col<'a> {
    pub title: &'a str,
    pub w: u16,
    // takes the space the fixed columns leave
    pub flex: bool,
    pub right: bool,
    // columns with the highest prio are dropped first when the pane is narrow
    pub prio: u8,
}

impl<'a> Col<'a> {
    pub fn fixed(title: &'a str, w: u16, prio: u8) -> Self {
        Self {
            title,
            w,
            flex: false,
            right: false,
            prio,
        }
    }

    pub fn flex(title: &'a str, min: u16) -> Self {
        Self {
            title,
            w: min,
            flex: true,
            right: false,
            prio: 0,
        }
    }

    pub fn right(mut self) -> Self {
        self.right = true;
        self
    }
}

// (column index, x offset, width) for the columns that fit `width`
pub fn col_layout(cols: &[Col], width: u16) -> Vec<(usize, u16, u16)> {
    let avail = usize::from(width.saturating_sub(LEAD));
    let mut keep: Vec<usize> = (0..cols.len()).collect();
    let need = |keep: &[usize]| {
        keep.iter().map(|&i| usize::from(cols[i].w)).sum::<usize>()
            + COL_GAP * keep.len().saturating_sub(1)
    };
    while need(&keep) > avail && keep.len() > 1 {
        let Some(drop) = keep
            .iter()
            .copied()
            .filter(|&i| !cols[i].flex)
            .max_by_key(|&i| (cols[i].prio, i))
        else {
            break;
        };
        keep.retain(|&i| i != drop);
    }
    let fixed: usize = keep
        .iter()
        .filter(|&&i| !cols[i].flex)
        .map(|&i| usize::from(cols[i].w))
        .sum();
    let gaps = COL_GAP * keep.len().saturating_sub(1);
    let flex_n = keep.iter().filter(|&&i| cols[i].flex).count().max(1);
    let spare = avail.saturating_sub(fixed + gaps);
    let mut x = LEAD;
    let mut out = Vec::with_capacity(keep.len());
    for &i in &keep {
        let w = if cols[i].flex {
            (spare / flex_n) as u16
        } else {
            cols[i].w
        };
        let w = w.min(width.saturating_sub(x));
        out.push((i, x, w));
        x += w + COL_GAP as u16;
    }
    out
}

#[derive(Clone, Copy, Debug)]
pub struct TableView {
    pub top: usize,
    pub bar_row: Option<f32>,
    pub focused: bool,
}

// a header row then data rows; `bar_row` is the (animated) selected row index. returns rows drawn
pub fn table(
    buf: &mut Buffer,
    area: Rect,
    cols: &[Col],
    rows: &[Vec<Txt>],
    view: TableView,
    t: &Theme,
) -> usize {
    let TableView {
        top,
        bar_row,
        focused,
    } = view;
    if area.width == 0 || area.height == 0 {
        return 0;
    }
    let lay = col_layout(cols, area.width);
    let right = area.right();
    for &(i, x, w) in &lay {
        let c = &cols[i];
        let s = if c.right {
            right_pad(c.title, usize::from(w))
        } else {
            pad_to(c.title, usize::from(w))
        };
        put(buf, area.x + x, area.y, &s, right, t.dim);
    }
    let body = usize::from(area.height.saturating_sub(1));
    let shown = rows.len().saturating_sub(top).min(body);
    let bar_at = bar_row.map(|v| v.round().max(0.0) as usize);
    // while the bar glides between rows, the row it is leaving or reaching keeps a share of the highlight
    let glow = |idx: usize| -> Option<Style> {
        let v = bar_row?.max(0.0);
        if t.depth != super::theme::Depth::True {
            return None;
        }
        let (lo, frac) = (v.floor() as usize, v - v.floor());
        let w = if frac < 0.02 || frac > 0.98 {
            return None;
        } else if idx == lo {
            1.0 - frac
        } else if idx == lo + 1 {
            frac
        } else {
            return None;
        };
        Some(Style::new().bg(t.color_raw(t.bg_rgb().mix(t.tone_rgb(super::theme::TRACK), w))))
    };
    for k in 0..shown {
        let y = area.y + 1 + k as u16;
        let idx = top + k;
        let on = bar_at == Some(idx);
        if !on && let Some(st) = glow(idx) {
            for x in area.x..right {
                buf[(x, y)].set_style(st);
            }
        }
        if on {
            for x in area.x..right {
                let cell = &mut buf[(x, y)];
                cell.set_style(t.sel);
            }
            let bar_style = if focused { t.accent } else { t.dim };
            put(buf, area.x, y, "▌", right, t.sel.patch(bar_style));
        }
        for &(i, x, w) in &lay {
            let Some(cell) = rows[idx].get(i) else {
                continue;
            };
            let s = if cols[i].right {
                right_pad(&cell.text, usize::from(w))
            } else {
                pad_to(&cell.text, usize::from(w))
            };
            let st = if on {
                t.sel.patch(cell.style)
            } else {
                cell.style
            };
            put(buf, area.x + x, y, &s, right, st);
        }
    }
    shown
}

const GLYPHS: [(char, [&str; 5]); 37] = [
    ('0', [".###.", "#..##", "#.#.#", "##..#", ".###."]),
    ('1', ["..#..", ".##..", "..#..", "..#..", ".###."]),
    ('2', ["####.", "....#", ".###.", "#....", "#####"]),
    ('3', ["####.", "....#", ".###.", "....#", "####."]),
    ('4', ["#..#.", "#..#.", "#####", "...#.", "...#."]),
    ('5', ["#####", "#....", "####.", "....#", "####."]),
    ('6', [".###.", "#....", "####.", "#...#", ".###."]),
    ('7', ["#####", "...#.", "..#..", ".#...", ".#..."]),
    ('8', [".###.", "#...#", ".###.", "#...#", ".###."]),
    ('9', [".###.", "#...#", ".####", "....#", ".###."]),
    ('A', [".###.", "#...#", "#####", "#...#", "#...#"]),
    ('B', ["####.", "#...#", "####.", "#...#", "####."]),
    ('C', [".####", "#....", "#....", "#....", ".####"]),
    ('D', ["####.", "#...#", "#...#", "#...#", "####."]),
    ('E', ["#####", "#....", "####.", "#....", "#####"]),
    ('F', ["#####", "#....", "####.", "#....", "#...."]),
    ('G', [".####", "#....", "#..##", "#...#", ".###."]),
    ('H', ["#...#", "#...#", "#####", "#...#", "#...#"]),
    ('I', [".###.", "..#..", "..#..", "..#..", ".###."]),
    ('J', ["..###", "...#.", "...#.", "#..#.", ".##.."]),
    ('K', ["#..#.", "#.#..", "##...", "#.#..", "#..#."]),
    ('L', ["#....", "#....", "#....", "#....", "#####"]),
    ('M', ["#...#", "##.##", "#.#.#", "#...#", "#...#"]),
    ('N', ["#...#", "##..#", "#.#.#", "#..##", "#...#"]),
    ('O', [".###.", "#...#", "#...#", "#...#", ".###."]),
    ('P', ["####.", "#...#", "####.", "#....", "#...."]),
    ('Q', [".###.", "#...#", "#.#.#", "#..#.", ".##.#"]),
    ('R', ["####.", "#...#", "####.", "#..#.", "#...#"]),
    ('S', [".####", "#....", ".###.", "....#", "####."]),
    ('T', ["#####", "..#..", "..#..", "..#..", "..#.."]),
    ('U', ["#...#", "#...#", "#...#", "#...#", ".###."]),
    ('V', ["#...#", "#...#", "#...#", ".#.#.", "..#.."]),
    ('W', ["#...#", "#...#", "#.#.#", "##.##", "#...#"]),
    ('X', ["#...#", ".#.#.", "..#..", ".#.#.", "#...#"]),
    ('Y', ["#...#", ".#.#.", "..#..", "..#..", "..#.."]),
    ('Z', ["#####", "...#.", "..#..", ".#...", "#####"]),
    ('?', [".###.", "#...#", "..##.", ".....", "..#.."]),
];
const DASH: [&str; 5] = ["...", "...", "###", "...", "..."];

pub(crate) fn glyph(c: char) -> Option<&'static [&'static str; 5]> {
    if c == '-' {
        return Some(&DASH);
    }
    GLYPHS.iter().find(|(g, _)| *g == c).map(|(_, rows)| rows)
}

pub const BIG_ROWS: u16 = 3;

pub fn big_width(text: &str) -> Option<u16> {
    let mut w = 0u16;
    for (i, c) in text.chars().enumerate() {
        w += glyph(c)?[0].len() as u16 + u16::from(i > 0);
    }
    Some(w)
}

// five-pixel-tall glyphs folded into three rows of half blocks, shaded with the accent gradient
pub fn big_text(buf: &mut Buffer, x: u16, y: u16, text: &str, t: &Theme, shine: f32) {
    let Some(total) = big_width(text) else {
        return;
    };
    let mut cx = x;
    for (i, c) in text.chars().enumerate() {
        let Some(g) = glyph(c) else {
            return;
        };
        if i > 0 {
            cx += 1;
        }
        let gw = g[0].len() as u16;
        for col in 0..gw {
            let pos = f32::from(cx + col - x) / f32::from(total.max(2) - 1);
            let mut rgb = t.grad_at(pos);
            let glint = 1.0 - ((pos - shine).abs() * 6.0).min(1.0);
            rgb = rgb.mix(t.tone_rgb(super::theme::WHITE), glint * 0.55);
            let style = t.fg(rgb);
            for row in 0..BIG_ROWS {
                let px = |r: usize| {
                    g.get(r)
                        .is_some_and(|l| l.as_bytes()[usize::from(col)] == b'#')
                };
                let (top, bot) = (px(usize::from(row) * 2), px(usize::from(row) * 2 + 1));
                let sym = match (top, bot) {
                    (true, true) => "█",
                    (true, false) => "▀",
                    (false, true) => "▄",
                    (false, false) => continue,
                };
                put(buf, cx + col, y + row, sym, cx + col + 1, style);
            }
        }
        cx += gw;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn middle_truncation_keeps_both_ends_and_fits() {
        assert_eq!(mid_trunc("/a/b", 10), "/a/b");
        let s = mid_trunc("/Users/someone/Projects/Rust/code-syncer", 20);
        assert_eq!(str_width(&s), 20);
        assert!(s.starts_with("/Users/som") && s.ends_with("de-syncer") && s.contains('…'));
        assert_eq!(str_width(&mid_trunc("日本語日本語日本語", 7)), 7);
        assert_eq!(mid_trunc("abc", 0), "");
        assert_eq!(mid_trunc("abcdef", 1), "…");
    }

    #[test]
    fn put_fit_ends_a_long_string_in_an_ellipsis_and_leaves_a_short_one_whole() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 2));
        let end = put_fit(&mut buf, 2, 0, "projects and sharing", 12, Style::new());
        assert_eq!(row(&buf, 0).trim_end(), "  projects …");
        assert_eq!(end, 12);
        let end = put_fit(&mut buf, 2, 1, "short", 12, Style::new());
        assert_eq!(row(&buf, 1).trim_end(), "  short");
        assert_eq!(end, 7);
        assert_eq!(put_fit(&mut buf, 12, 1, "x", 12, Style::new()), 12);
    }

    #[test]
    fn bar_resolves_eighths_of_a_cell() {
        let t = Theme::new(Depth::Mono);
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        bar(
            &mut buf,
            Rect::new(0, 0, 10, 1),
            0.4625,
            &t,
            &Fill::Gradient,
        );
        assert_eq!(row(&buf, 0), "████▋·····");
        bar(&mut buf, Rect::new(0, 0, 10, 1), 1.0, &t, &Fill::Gradient);
        assert_eq!(row(&buf, 0), "██████████");
        bar(&mut buf, Rect::new(0, 0, 10, 1), -1.0, &t, &Fill::Gradient);
        assert_eq!(row(&buf, 0), "··········");
    }

    #[test]
    fn big_code_renders_every_sas_symbol() {
        let t = Theme::new(Depth::True);
        let alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        assert_eq!(big_width("ABCD-EFGH"), Some(8 * 5 + 3 + 8));
        assert_eq!(big_width("ab"), None);
        for c in alphabet.chars() {
            let s = c.to_string();
            let mut buf = Buffer::empty(Rect::new(0, 0, 5, 3));
            big_text(&mut buf, 0, 0, &s, &t, 0.0);
            let ink = buf.content.iter().filter(|c| c.symbol() != " ").count();
            assert!(ink >= 5, "{c} drew {ink} cells");
        }
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 3));
        big_text(&mut buf, 0, 0, "1", &t, 0.0);
        assert_eq!(row(&buf, 0), " ▄█  ");
        assert_eq!(row(&buf, 2), " ▀▀▀ ");
    }

    #[test]
    fn spark_draws_newest_on_the_right() {
        let t = Theme::new(Depth::Mono);
        let mut h = Hist::default();
        for v in [0.0, 1.0, 8.0] {
            h.push(v);
        }
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 1));
        spark(&mut buf, Rect::new(0, 0, 5, 1), &h, h.max(), &t, None);
        assert_eq!(row(&buf, 0), "▁▁▁▁█");
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
        spark(&mut buf, Rect::new(0, 0, 2, 1), &h, h.max(), &t, None);
        assert_eq!(row(&buf, 0), "▁█");
    }
}
