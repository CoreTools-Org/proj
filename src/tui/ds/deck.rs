use super::tokens::{fit, glyphs};
use crate::tui::{
    anim::{HISTORY, Hist},
    theme::Theme,
    widgets::{Col, LEAD, TableView, Txt, put, spark, str_width, table},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};

// where text starts in a list row, past the selection bar; labels, headings and strips line up with it
pub const INSET: u16 = LEAD;
// the gap between items laid out on one line, like peers or machines
pub const ITEM_GAP: u16 = 5;

// the hairline under a caps section, from where its label starts
pub fn caps_rule(area: Rect) -> Rect {
    let x = area.x + INSET.min(area.width);
    Rect::new(x, area.y + 1, area.right() - x, 1)
}

// starts at the text inset so the label sits over the list's first column; returns the full-width body
pub fn caps_section(
    buf: &mut Buffer,
    area: Rect,
    title: &str,
    count: &str,
    meta: &str,
    t: &Theme,
) -> Rect {
    if area.height == 0 || area.width <= INSET {
        return Rect::new(area.x, area.y, area.width, 0);
    }
    let right = area.right();
    let x0 = area.x + INSET;
    let mw = str_width(meta) as u16;
    let show_meta = mw > 0 && x0 + mw + 2 < right;
    let room = if show_meta { right - mw - 2 } else { right };
    let x = put(
        buf,
        x0,
        area.y,
        &fit(
            t,
            &title.to_uppercase(),
            usize::from(room.saturating_sub(x0)),
        ),
        room,
        t.dim,
    );
    if !count.is_empty() && x + 2 < room {
        put(buf, x + 2, area.y, count, room, t.text);
    }
    if show_meta {
        put(buf, right - mw, area.y, meta, right, t.faint);
    }
    if area.height > 1 {
        let g = glyphs(t);
        let r = caps_rule(area);
        for cx in r.x..r.right() {
            put(buf, cx, r.y, g.rule, right, t.faint);
        }
    }
    let top = 2.min(area.height);
    Rect::new(area.x, area.y + top, area.width, area.height - top)
}

// a table without its header row: the same columns, selection bar and gliding highlight as `table`. returns rows drawn
pub fn rows_table(
    buf: &mut Buffer,
    area: Rect,
    cols: &[Col],
    rows: &[Vec<Txt>],
    view: TableView,
    t: &Theme,
) -> usize {
    if area.width == 0 || area.height == 0 {
        return 0;
    }
    let full = Rect::new(area.x, 0, area.width, area.height + 1);
    let mut tmp = Buffer::empty(full);
    let shown = table(&mut tmp, full, cols, rows, view, t);
    for dy in 0..area.height {
        let y = area.y + dy;
        if y >= buf.area.bottom() {
            break;
        }
        for x in area.left()..area.right().min(buf.area.right()) {
            buf[(x, y)].clone_from(&tmp[(x, dy + 1)]);
        }
    }
    shown
}

// `▰▰▰▱▱▱` with the share filled in the accent; ascii draws `#` and `.`. returns the column after it
pub fn blocks(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    cells: u16,
    ratio: f64,
    right: u16,
    t: &Theme,
) -> u16 {
    let full = (ratio.clamp(0.0, 1.0) * f64::from(cells)).round() as u16;
    let (on, off) = if t.ascii { ("#", ".") } else { ("▰", "▱") };
    let fill = if t.mono() { t.bold } else { t.accent };
    let mut cx = x;
    for i in 0..cells {
        cx = put(
            buf,
            cx,
            y,
            if i < full { on } else { off },
            right,
            if i < full { fill } else { t.faint },
        );
    }
    cx
}

// a headline meter four rows tall: the label, the figure, the blocks with the percentage, and what it is out of
pub struct Meter<'a> {
    pub label: &'a str,
    pub value: &'a str,
    pub ratio: Option<f64>,
    pub under: &'a str,
}

pub const METER_ROWS: u16 = 4;

pub fn meter4(buf: &mut Buffer, r: Rect, m: &Meter, t: &Theme) {
    if r.height == 0 || r.width == 0 {
        return;
    }
    let right = r.right();
    let w = usize::from(r.width);
    put(
        buf,
        r.x,
        r.y,
        &fit(t, &m.label.to_uppercase(), w),
        right,
        t.dim,
    );
    if r.height > 1 {
        put(buf, r.x, r.y + 1, &fit(t, m.value, w), right, t.bold);
    }
    if r.height > 2
        && let Some(ratio) = m.ratio
    {
        let pct = format!("{:.0}%", ratio.clamp(0.0, 1.0) * 100.0);
        let cells = r.width.saturating_sub(str_width(&pct) as u16 + 2).min(10);
        let end = blocks(buf, r.x, r.y + 2, cells, ratio, right, t);
        put(buf, end + 2, r.y + 2, &pct, right, t.dim);
    }
    if r.height > 3 && !m.under.is_empty() {
        put(buf, r.x, r.y + 3, &fit(t, m.under, w), right, t.dim);
    }
}

// a metric three rows tall: the uppercase label, the figure, and a sparkline of its recent samples
pub fn metric(
    buf: &mut Buffer,
    r: Rect,
    label: &str,
    value: &str,
    value_style: Style,
    hist: &Hist,
    t: &Theme,
) {
    if r.height == 0 || r.width == 0 {
        return;
    }
    let right = r.right();
    let w = usize::from(r.width);
    put(
        buf,
        r.x,
        r.y,
        &fit(t, &label.to_uppercase(), w),
        right,
        t.dim,
    );
    if r.height > 1 {
        put(buf, r.x, r.y + 1, &fit(t, value, w), right, value_style);
    }
    if r.height > 2 {
        let sw = r
            .width
            .saturating_sub(super::tokens::GUTTER)
            .clamp(1, HISTORY as u16);
        spark(
            buf,
            Rect::new(r.x, r.y + 2, sw, 1),
            hist,
            hist.max(),
            t,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;

    fn row(b: &Buffer, y: u16) -> String {
        (b.area.left()..b.area.right())
            .map(|x| b[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn a_caps_section_is_an_inset_uppercase_label_with_its_count_and_a_rule() {
        let t = Theme::new(Depth::Mono);
        let mut b = Buffer::empty(Rect::new(0, 0, 40, 4));
        let body = caps_section(
            &mut b,
            Rect::new(0, 0, 40, 4),
            "Projects",
            "7",
            "/ filter",
            &t,
        );
        assert_eq!(body, Rect::new(0, 2, 40, 2));
        assert!(row(&b, 0).starts_with("  PROJECTS  7"), "{:?}", row(&b, 0));
        assert!(row(&b, 0).ends_with("/ filter"));
        assert_eq!(row(&b, 1), format!("  {}", "─".repeat(38)));
        assert_eq!(caps_rule(Rect::new(0, 0, 40, 4)), Rect::new(2, 1, 38, 1));
    }

    #[test]
    fn a_headless_table_puts_its_first_row_where_the_header_would_be() {
        let t = Theme::new(Depth::Mono);
        let mut b = Buffer::empty(Rect::new(0, 0, 20, 3));
        let rows = vec![
            vec![Txt::new("alpha", t.text)],
            vec![Txt::new("beta", t.text)],
        ];
        let n = rows_table(
            &mut b,
            Rect::new(0, 1, 20, 2),
            &[Col::flex("NAME", 4)],
            &rows,
            TableView {
                top: 0,
                bar_row: Some(0.0),
                focused: true,
            },
            &t,
        );
        assert_eq!(n, 2);
        assert_eq!(row(&b, 0), "");
        assert_eq!(row(&b, 1), "▌ alpha");
        assert_eq!(row(&b, 2), "  beta");
    }

    #[test]
    fn meters_fill_blocks_by_share_and_fall_back_to_ascii() {
        let t = Theme::new(Depth::True);
        let mut b = Buffer::empty(Rect::new(0, 0, 20, 4));
        meter4(
            &mut b,
            Rect::new(0, 0, 20, 4),
            &Meter {
                label: "storage",
                value: "38 GiB",
                ratio: Some(0.38),
                under: "of 100 GiB",
            },
            &t,
        );
        assert_eq!(row(&b, 0), "STORAGE");
        assert_eq!(row(&b, 1), "38 GiB");
        assert_eq!(row(&b, 2), "▰▰▰▰▱▱▱▱▱▱  38%");
        assert_eq!(row(&b, 3), "of 100 GiB");
        let a = Theme::new(Depth::Mono).with_ascii(true);
        let mut ab = Buffer::empty(Rect::new(0, 0, 10, 1));
        blocks(&mut ab, 0, 0, 4, 0.5, 10, &a);
        assert_eq!(row(&ab, 0), "##..");
    }

    #[test]
    fn a_metric_shows_its_label_figure_and_a_sparkline() {
        let t = Theme::new(Depth::True);
        let mut h = Hist::default();
        for v in [1.0, 3.0, 2.0, 8.0] {
            h.push(v);
        }
        let mut b = Buffer::empty(Rect::new(0, 0, 14, 3));
        metric(
            &mut b,
            Rect::new(0, 0, 14, 3),
            "sent",
            "2.4 GiB",
            t.bold,
            &h,
            &t,
        );
        assert_eq!(row(&b, 0), "SENT");
        assert_eq!(row(&b, 1), "2.4 GiB");
        assert!(row(&b, 2).ends_with('█'), "{:?}", row(&b, 2));
    }
}
