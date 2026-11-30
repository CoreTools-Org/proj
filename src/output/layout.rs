use super::glyph::Glyphs;
use super::style::{Line, Seg, seg};
use crate::tui::{
    theme::Theme,
    widgets::{mid_trunc, str_width},
};
use ratatui::style::Style;

// the one spacing grid: a margin, a gap between columns, padding inside a card
pub const INDENT: usize = 2;
pub const GAP: usize = 2;
pub const PADX: usize = 2;
pub const CARD_MAX: usize = 74;

pub fn spaces(n: usize) -> String {
    " ".repeat(n)
}

fn char_width(c: char) -> usize {
    let mut b = [0u8; 4];
    str_width(c.encode_utf8(&mut b))
}

// cut to `max` columns with `ell` at the end, never mid-glyph
pub fn cut(s: &str, max: usize, ell: &str) -> String {
    if str_width(s) <= max {
        return s.to_owned();
    }
    let ew = str_width(ell);
    if max <= ew {
        return ell.chars().take(max).collect();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw + ew > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push_str(ell);
    out
}

// paths keep their head and tail; the ascii set cuts at the end instead
pub fn fit_text(s: &str, max: usize, g: &Glyphs, mid: bool) -> String {
    if mid && g.unicode {
        mid_trunc(s, max)
    } else {
        cut(s, max, g.ell)
    }
}

// shortens the segments of a line from the right; segments marked keep are never cut
pub fn fit_line(line: &Line, max: usize, ell: &str) -> Line {
    let mut out = Line::new();
    let mut used = 0;
    for s in &line.0 {
        let w = str_width(&s.text);
        if s.keep || used + w <= max {
            used += w;
            out.0.push(s.clone());
            continue;
        }
        let left = max.saturating_sub(used);
        if left > 0 {
            let mut c = s.clone();
            c.text = cut(&s.text, left, ell);
            out.0.push(c);
        }
        break;
    }
    out
}

// drops the spaces a row ends with, so empty last cells leave no trailing blanks
pub fn trim_end(mut line: Line) -> Line {
    while let Some(last) = line.0.last_mut() {
        let t = last.text.trim_end_matches(' ').len();
        last.text.truncate(t);
        if last.text.is_empty() {
            line.0.pop();
        } else {
            break;
        }
    }
    line
}

fn padded(mut line: Line, width: usize) -> Line {
    let w = line.width();
    if w < width {
        line = line.plain(spaces(width - w));
    }
    line
}

// greedy word wrap; a token wider than the width stays whole
pub fn wrap_words(s: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cw = 0;
    for word in s.split_whitespace() {
        let w = str_width(word);
        if cur.is_empty() {
            cur.push_str(word);
            cw = w;
        } else if cw + 1 + w <= width {
            cur.push(' ');
            cur.push_str(word);
            cw += 1 + w;
        } else {
            lines.push(std::mem::take(&mut cur));
            cur.push_str(word);
            cw = w;
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

// text with `code` spans in backticks: the ticks go, the spans take the code style
pub fn rich(text: &str, base: Style, code: Style) -> Vec<Seg> {
    text.split('`')
        .enumerate()
        .filter(|(_, p)| !p.is_empty())
        .map(|(i, p)| seg(p, if i % 2 == 1 { code } else { base }))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

#[derive(Clone, Debug)]
pub struct Col {
    pub title: &'static str,
    pub align: Align,
    pub min: usize,
    pub shrink: bool,
    pub mid: bool,
    // 0 keeps the column; a higher number is dropped first when the terminal is narrow
    pub optional: u8,
}

impl Col {
    pub fn new(title: &'static str) -> Self {
        Self {
            title,
            align: Align::Left,
            min: 0,
            shrink: false,
            mid: false,
            optional: 0,
        }
    }

    pub fn right(mut self) -> Self {
        self.align = Align::Right;
        self
    }

    pub fn shrink(mut self, min: usize) -> Self {
        self.shrink = true;
        self.min = min;
        self
    }

    pub fn mid(mut self) -> Self {
        self.mid = true;
        self
    }

    pub fn optional(mut self, order: u8) -> Self {
        self.optional = order;
        self
    }
}

// sized to content, then the widest shrinkable column gives way, then optional columns drop
fn col_plan(cols: &[Col], rows: &[Vec<Seg>], width: usize, indent: usize) -> Vec<(usize, usize)> {
    let mut w: Vec<usize> = (0..cols.len())
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.get(i))
                .map(|s| str_width(&s.text))
                .chain(std::iter::once(str_width(cols[i].title)))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut keep: Vec<usize> = (0..cols.len()).collect();
    loop {
        let total =
            indent + keep.iter().map(|&i| w[i]).sum::<usize>() + GAP * keep.len().saturating_sub(1);
        if total <= width {
            break;
        }
        let over = total - width;
        let shrinkable = keep
            .iter()
            .copied()
            .filter(|&i| cols[i].shrink && w[i] > cols[i].min)
            .max_by_key(|&i| w[i]);
        if let Some(i) = shrinkable {
            w[i] -= over.min(w[i] - cols[i].min);
            continue;
        }
        let dropped = keep
            .iter()
            .enumerate()
            .filter(|(_, i)| cols[**i].optional > 0)
            .max_by_key(|(_, i)| cols[**i].optional)
            .map(|(pos, _)| pos);
        match dropped {
            Some(pos) => {
                keep.remove(pos);
            }
            None => break,
        }
    }
    keep.into_iter().map(|i| (i, w[i])).collect()
}

fn cell(text: &str, style: Style, w: usize, align: Align, last: bool) -> Vec<Seg> {
    let used = str_width(text);
    let pad = w.saturating_sub(used);
    match align {
        Align::Left if last => vec![seg(text, style)],
        Align::Left => vec![seg(text, style), seg(spaces(pad), Style::new())],
        Align::Right => vec![seg(spaces(pad), Style::new()), seg(text, style)],
    }
}

// a header and aligned rows; an empty row is a blank line, which groups rows without changing the columns
pub fn table(
    cols: &[Col],
    rows: &[Vec<Seg>],
    width: usize,
    indent: usize,
    t: &Theme,
    g: &Glyphs,
) -> Vec<Line> {
    let plan = col_plan(cols, rows, width, indent);
    let mut out = Vec::with_capacity(rows.len() + 1);
    if cols.iter().any(|c| !c.title.is_empty()) {
        let mut h = Line::new().plain(spaces(indent));
        for (n, &(i, w)) in plan.iter().enumerate() {
            if n > 0 {
                h = h.plain(spaces(GAP));
            }
            let title = fit_text(cols[i].title, w, g, false);
            h = h.segs(cell(&title, t.dim, w, cols[i].align, n + 1 == plan.len()));
        }
        out.push(h);
    }
    for row in rows {
        if row.is_empty() {
            out.push(Line::new());
            continue;
        }
        let mut l = Line::new().plain(spaces(indent));
        for (n, &(i, w)) in plan.iter().enumerate() {
            if n > 0 {
                l = l.plain(spaces(GAP));
            }
            let (text, style) = row
                .get(i)
                .map_or((String::new(), Style::new()), |s| (s.text.clone(), s.style));
            let text = fit_text(&text, w, g, cols[i].mid);
            l = l.segs(cell(&text, style, w, cols[i].align, n + 1 == plan.len()));
        }
        out.push(l);
    }
    out
}

// a dim label, padded to the label column, then the value
pub fn kv(label: &str, label_w: usize, value: Vec<Seg>, t: &Theme) -> Line {
    Line::new()
        .s(format!("{label:<label_w$}"), t.dim)
        .plain(spaces(GAP))
        .segs(value)
}

#[derive(Clone, Copy, Debug)]
pub enum BarFill {
    Gradient,
    Solid(Style),
}

// eighth-cell precision in unicode, whole cells in ascii; any non-zero ratio shows at least a sliver
pub fn bar_segs(ratio: f64, w: usize, fill: BarFill, t: &Theme, g: &Glyphs) -> Vec<Seg> {
    if w == 0 {
        return Vec::new();
    }
    let ratio = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (mut full, mut part) = if g.partial() {
        let eighths = (ratio * w as f64 * 8.0).round() as usize;
        (eighths / 8, eighths % 8)
    } else {
        ((ratio * w as f64).round() as usize, 0)
    };
    full = full.min(w);
    if ratio > 0.0 && full == 0 && part == 0 {
        if g.partial() {
            part = 1;
        } else {
            full = 1;
        }
    }
    let style_at = |i: usize| match fill {
        BarFill::Solid(s) => s,
        BarFill::Gradient => t.grad(if w > 1 {
            i as f32 / (w - 1) as f32
        } else {
            0.0
        }),
    };
    let mut segs: Vec<Seg> = (0..full).map(|i| seg(g.fill, style_at(i))).collect();
    let mut used = full;
    if part > 0 && used < w {
        segs.push(seg(g.part[part - 1], style_at(used)));
        used += 1;
    }
    if used < w {
        segs.push(seg(g.track.repeat(w - used), t.faint));
    }
    segs
}

// the bar tint follows how full the quota is
pub fn usage_fill(ratio: f64, t: &Theme) -> BarFill {
    if ratio >= 0.95 {
        BarFill::Solid(t.err)
    } else if ratio >= 0.8 {
        BarFill::Solid(t.warn)
    } else {
        BarFill::Gradient
    }
}

fn rule(n: usize, style: Style, g: &Glyphs) -> Seg {
    seg(g.h.repeat(n), style)
}

// a rounded frame around `body`; a body with a line that must stay whole and cannot fit gets a left rail only
pub fn card(
    title: &str,
    title_style: Style,
    body: &[Line],
    width: usize,
    t: &Theme,
    g: &Glyphs,
) -> Vec<Line> {
    let avail = width.saturating_sub(INDENT);
    let chrome = 2 + 2 * PADX;
    let keep_w = body
        .iter()
        .filter(|l| l.has_keep())
        .map(Line::width)
        .max()
        .unwrap_or(0);
    let body_w = body.iter().map(Line::width).max().unwrap_or(0);
    let title = cut(title, avail.saturating_sub(6), g.ell);
    let title_w = str_width(&title);
    let natural = (body_w + chrome).max(title_w + 6);
    let cap = avail.min(CARD_MAX).max((keep_w + chrome).min(avail));
    let box_w = natural.min(cap);
    let open = keep_w + chrome > avail;
    let b = t.border;
    let lead = || Line::new().plain(spaces(INDENT));
    let mut out = Vec::with_capacity(body.len() + 2);

    let mut top = lead().s(g.tl, b).s(g.h, b);
    if !title.is_empty() {
        top = top.plain(" ").s(title.clone(), title_style).plain(" ");
    }
    if open {
        out.push(top);
        for l in body {
            out.push(
                lead()
                    .s(g.v, b)
                    .plain(spaces(PADX - 1))
                    .segs(l.0.iter().cloned()),
            );
        }
        out.push(lead().s(g.bl, b).s(g.h, b));
        return out;
    }
    let used = if title.is_empty() { 1 } else { title_w + 3 };
    top = top.segs([rule(box_w.saturating_sub(2 + used), b, g), seg(g.tr, b)]);
    out.push(top);
    let content_w = box_w - chrome;
    for l in body {
        let fitted = padded(fit_line(l, content_w, g.ell), content_w);
        out.push(
            lead()
                .s(g.v, b)
                .plain(spaces(PADX))
                .segs(fitted.0)
                .plain(spaces(PADX))
                .s(g.v, b),
        );
    }
    out.push(
        lead()
            .s(g.bl, b)
            .segs([rule(box_w - 2, b, g), seg(g.br, b)]),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::style::strip_ansi;
    use crate::tui::theme::{Depth, Theme};

    fn theme() -> Theme {
        Theme::new(Depth::True)
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    #[test]
    fn cut_keeps_whole_glyphs_and_the_marker() {
        assert_eq!(cut("abcdef", 4, "…"), "abc…");
        assert_eq!(cut("abcdef", 4, "..."), "a...");
        assert_eq!(cut("abc", 3, "…"), "abc");
        assert_eq!(cut("abcdef", 0, "…"), "");
        assert_eq!(str_width(&cut("日本語テキスト", 5, "…")), 5);
        assert_eq!(cut("abcdef", 2, "..."), "..");
    }

    #[test]
    fn words_wrap_without_breaking_a_token() {
        assert_eq!(wrap_words("aa bb cc dd", 5), vec!["aa bb", "cc dd"]);
        assert_eq!(
            wrap_words("tiny supercalifragilistic x", 6),
            vec!["tiny", "supercalifragilistic", "x"]
        );
        assert_eq!(wrap_words("", 10), vec![""]);
    }

    #[test]
    fn rich_text_styles_the_code_spans() {
        let (a, c) = (Style::new(), Style::new().fg(ratatui::style::Color::Cyan));
        let segs = rich("run `proj login` now", a, c);
        assert_eq!(
            segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            ["run ", "proj login", " now"]
        );
        assert_eq!(segs[1].style, c);
        assert_eq!(segs[0].style, a);
    }

    fn row(a: &str, b: &str) -> Vec<Seg> {
        vec![seg(a, Style::new()), seg(b, Style::new())]
    }

    #[test]
    fn tables_align_columns_to_content_and_leave_no_trailing_space() {
        let cols = [Col::new("NAME"), Col::new("SIZE").right()];
        let rows = [row("alpha", "1 B"), row("be", "200 KiB")];
        let t = texts(&table(&cols, &rows, 80, INDENT, &theme(), &Glyphs::UNICODE));
        assert_eq!(
            t,
            ["  NAME      SIZE", "  alpha      1 B", "  be     200 KiB"]
        );
    }

    #[test]
    fn a_narrow_table_shrinks_then_drops_optional_columns() {
        let cols = [
            Col::new("NAME").shrink(6),
            Col::new("MODE"),
            Col::new("HOST").optional(1),
        ];
        let rows = [vec![
            seg("averyveryverylongprojectname", Style::new()),
            seg("cloud", Style::new()),
            seg("online", Style::new()),
        ]];
        let wide = texts(&table(&cols, &rows, 80, INDENT, &theme(), &Glyphs::UNICODE));
        assert!(wide[1].contains("averyveryverylongprojectname") && wide[1].contains("online"));
        let mid = texts(&table(&cols, &rows, 30, INDENT, &theme(), &Glyphs::UNICODE));
        assert!(
            mid[1].contains('…') && mid.iter().all(|l| str_width(l) <= 30),
            "{mid:?}"
        );
        let tiny = texts(&table(&cols, &rows, 12, INDENT, &theme(), &Glyphs::ASCII));
        assert!(
            !tiny[0].contains("HOST") && tiny[1].contains("..."),
            "{tiny:?}"
        );
    }

    #[test]
    fn an_empty_row_is_a_blank_line() {
        let cols = [Col::new("A")];
        let rows = [
            vec![seg("x", Style::new())],
            vec![],
            vec![seg("y", Style::new())],
        ];
        let t = texts(&table(&cols, &rows, 40, INDENT, &theme(), &Glyphs::UNICODE));
        assert_eq!(t, ["  A", "  x", "", "  y"]);
    }

    #[test]
    fn bars_show_partial_cells_a_sliver_and_a_track() {
        let t = theme();
        let text = |r: f64, w: usize, g: &Glyphs| {
            bar_segs(r, w, BarFill::Gradient, &t, g)
                .iter()
                .map(|s| s.text.clone())
                .collect::<String>()
        };
        assert_eq!(text(0.5, 4, &Glyphs::UNICODE), "██░░");
        assert_eq!(text(0.4375, 4, &Glyphs::UNICODE), "█▊░░");
        assert_eq!(text(0.0, 3, &Glyphs::UNICODE), "░░░");
        assert_eq!(text(1.0, 3, &Glyphs::UNICODE), "███");
        assert_eq!(text(0.001, 4, &Glyphs::UNICODE), "▏░░░");
        assert_eq!(text(0.5, 4, &Glyphs::ASCII), "##..");
        assert_eq!(text(0.001, 4, &Glyphs::ASCII), "#...");
        assert_eq!(text(f64::NAN, 2, &Glyphs::ASCII), "..");
        assert!(bar_segs(0.5, 0, BarFill::Gradient, &t, &Glyphs::ASCII).is_empty());
    }

    #[test]
    fn cards_frame_their_body_on_the_grid() {
        let t = theme();
        let body = [
            Line::new().plain("hello"),
            Line::new().plain("a longer line here"),
        ];
        let c = card("Title", t.bold, &body, 80, &t, &Glyphs::UNICODE);
        let plain: Vec<String> = c
            .iter()
            .map(|l| strip_ansi(&crate::output::style::paint(l)))
            .collect();
        assert_eq!(plain[0], format!("  ╭─ Title {}╮", "─".repeat(14)));
        assert_eq!(plain[1], format!("  │  {:<18}  │", "hello"));
        assert_eq!(plain[2], format!("  │  {:<18}  │", "a longer line here"));
        assert_eq!(plain[3], format!("  ╰{}╯", "─".repeat(22)));
        assert!(plain.iter().all(|l| str_width(l) == 26));
    }

    #[test]
    fn a_long_line_is_cut_but_a_kept_token_is_never_cut() {
        let t = theme();
        let long = "x".repeat(200);
        let body = [
            Line::new().plain(long.clone()),
            Line::new().keep("TOKEN-0123456789", Style::new()),
        ];
        let c = card("T", t.bold, &body, 40, &t, &Glyphs::UNICODE);
        let plain = texts(&c);
        assert!(plain.iter().all(|l| str_width(l) <= 40), "{plain:?}");
        assert!(plain.iter().any(|l| l.contains("TOKEN-0123456789")));
        assert!(plain[1].contains('…'));
        let huge = "T".repeat(60);
        let open = card(
            "T",
            t.bold,
            &[Line::new().keep(huge.clone(), Style::new())],
            40,
            &t,
            &Glyphs::ASCII,
        );
        let plain = texts(&open);
        assert!(
            plain[1].contains(&huge) && !plain[1].ends_with('|'),
            "{plain:?}"
        );
        assert!(plain[0].starts_with("  +-") && plain[2].starts_with("  +-"));
    }

    #[test]
    fn the_ascii_card_uses_ascii_only() {
        let t = theme();
        let c = card(
            "Hi",
            t.bold,
            &[Line::new().plain("x")],
            60,
            &t,
            &Glyphs::ASCII,
        );
        assert!(texts(&c).iter().all(|l| l.is_ascii()));
    }
}
