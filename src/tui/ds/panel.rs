// titled boxes and the breakpoint tiling every page lays out with
use super::{
    grid::{columns, heights},
    tokens::fit,
};
use crate::tui::{
    theme::Theme,
    widgets::{put, str_width},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};

pub const TWO_WIDTH: u16 = 110;
pub const FULL_WIDTH: u16 = 160;
pub const FULL_HEIGHT: u16 = 40;
// the rows and columns a box's border takes, and the text inset inside it
pub const BORDER_ROWS: u16 = 2;
pub const INSET_X: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Breakpoint {
    Compact,
    Two,
    Full,
}

impl Breakpoint {
    // `w` and `h` are the terminal's, so every page switches at the same sizes
    pub fn of(w: u16, h: u16) -> Self {
        if w >= FULL_WIDTH && h >= FULL_HEIGHT {
            Self::Full
        } else if w >= TWO_WIDTH {
            Self::Two
        } else {
            Self::Compact
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Two => "two-column",
            Self::Full => "full",
        }
    }
}

struct Edges {
    h: &'static str,
    v: &'static str,
    tl: &'static str,
    tr: &'static str,
    bl: &'static str,
    br: &'static str,
}

const ROUND: Edges = Edges {
    h: "─",
    v: "│",
    tl: "╭",
    tr: "╮",
    bl: "╰",
    br: "╯",
};
const PLAIN: Edges = Edges {
    h: "-",
    v: "|",
    tl: "+",
    tr: "+",
    bl: "+",
    br: "+",
};

// a rounded box with its title, an optional count and right-hand meta set into the top border
pub struct Panel<'a> {
    title: &'a str,
    count: Option<String>,
    meta: &'a str,
    focused: bool,
}

impl<'a> Panel<'a> {
    pub fn new(title: &'a str) -> Self {
        Self {
            title,
            count: None,
            meta: "",
            focused: false,
        }
    }

    pub fn count(mut self, n: impl ToString) -> Self {
        self.count = Some(n.to_string());
        self
    }

    pub fn meta(mut self, meta: &'a str) -> Self {
        self.meta = meta;
        self
    }

    pub fn focused(mut self, on: bool) -> Self {
        self.focused = on;
        self
    }

    // the text area inside the border and its inset
    pub fn inner(area: Rect) -> Rect {
        if area.width <= 2 * INSET_X || area.height < BORDER_ROWS {
            return Rect::new(area.x, area.y, 0, 0);
        }
        Rect::new(
            area.x + INSET_X,
            area.y + 1,
            area.width - 2 * INSET_X,
            area.height - BORDER_ROWS,
        )
    }

    // draws the box and returns `inner`
    pub fn draw(&self, buf: &mut Buffer, area: Rect, t: &Theme) -> Rect {
        let area = area.intersection(buf.area);
        if area.width < 4 || area.height < BORDER_ROWS {
            return Rect::new(area.x, area.y, 0, 0);
        }
        let e = if t.ascii { &PLAIN } else { &ROUND };
        let edge = if self.focused { t.accent } else { t.faint };
        let (l, r, top, bot) = (area.x, area.right() - 1, area.y, area.bottom() - 1);
        let right = area.right();
        for x in l + 1..r {
            put(buf, x, top, e.h, right, edge);
            put(buf, x, bot, e.h, right, edge);
        }
        for y in top + 1..bot {
            put(buf, l, y, e.v, right, edge);
            put(buf, r, y, e.v, right, edge);
        }
        put(buf, l, top, e.tl, right, edge);
        put(buf, r, top, e.tr, right, edge);
        put(buf, l, bot, e.bl, right, edge);
        put(buf, r, bot, e.br, right, edge);
        self.label(buf, area, t);
        Self::inner(area)
    }

    fn label(&self, buf: &mut Buffer, area: Rect, t: &Theme) {
        let y = area.y;
        let start = area.x + 2;
        let end = area.right().saturating_sub(2);
        if start + 4 > end {
            return;
        }
        let mw = str_width(self.meta) as u16;
        let cw = self.count.as_deref().map_or(0, |c| str_width(c) as u16 + 1);
        let title_w = str_width(self.title) as u16;
        // the meta goes first when the title and count would be cut for it
        let show_meta = mw > 0 && start + title_w + cw + 2 + mw + 3 <= end;
        let title_end = if show_meta { end - mw - 3 } else { end };
        // labels sit on border cells, so they start from a reset style rather than inheriting the edge colour
        let title_style = if self.focused {
            Style::reset().patch(t.accent).patch(t.bold)
        } else {
            Style::reset().patch(t.text)
        };
        let room = usize::from(title_end.saturating_sub(start + 2));
        let title = fit(t, self.title, room.saturating_sub(usize::from(cw)));
        let mut x = put(buf, start, y, " ", title_end, t.faint);
        x = put(buf, x, y, &title, title_end, title_style);
        if let Some(c) = &self.count
            && x + 1 + (str_width(c) as u16) < title_end
        {
            x = put(buf, x, y, " ", title_end, t.faint);
            x = put(buf, x, y, c, title_end, t.dim);
        }
        put(buf, x, y, " ", title_end, t.faint);
        if show_meta {
            let mx = end - mw - 1;
            put(buf, mx - 1, y, " ", end, t.faint);
            put(buf, mx, y, self.meta, end, t.dim);
            put(buf, mx + mw, y, " ", end, t.faint);
        }
    }
}

// splits `area` top to bottom: each part gets its minimum, the spare height goes by `grow`
pub fn rows(area: Rect, parts: &[(u16, u16)]) -> Vec<Rect> {
    let hs = heights(parts, area.height, 0);
    let mut y = area.y;
    hs.iter()
        .map(|h| {
            let h = (*h).min(area.bottom().saturating_sub(y));
            let r = Rect::new(area.x, y, area.width, h);
            y += h;
            r
        })
        .collect()
}

// splits `area` left to right in the same way
pub fn cols(area: Rect, parts: &[(u16, u16)]) -> Vec<Rect> {
    let ws = heights(parts, area.width, 0);
    let mut x = area.x;
    ws.iter()
        .map(|w| {
            let w = (*w).min(area.right().saturating_sub(x));
            let r = Rect::new(x, area.y, w, area.height);
            x += w;
            r
        })
        .collect()
}

// `n` equal columns with no gap, the remainder on the left
pub fn even(area: Rect, n: usize) -> Vec<Rect> {
    columns(area.x, area.width, n, 0)
        .into_iter()
        .map(|(x, w)| Rect::new(x, area.y, w, area.height))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;

    fn plain(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn breakpoints_switch_at_the_stated_sizes() {
        assert_eq!(Breakpoint::of(109, 60), Breakpoint::Compact);
        assert_eq!(Breakpoint::of(110, 20), Breakpoint::Two);
        assert_eq!(Breakpoint::of(200, 39), Breakpoint::Two);
        assert_eq!(Breakpoint::of(160, 40), Breakpoint::Full);
    }

    #[test]
    fn a_panel_frames_its_area_with_the_title_count_and_meta_in_the_top_border() {
        let t = Theme::new(Depth::Mono);
        let area = Rect::new(0, 0, 40, 4);
        let mut buf = Buffer::empty(area);
        let inner = Panel::new("Projects")
            .count(3)
            .meta("/ filter")
            .draw(&mut buf, area, &t);
        assert_eq!(inner, Rect::new(2, 1, 36, 2));
        let out = plain(&buf);
        assert_eq!(out[0], "╭─ Projects 3 ────────────── / filter ─╮");
        assert_eq!(out[1], "│                                      │");
        assert_eq!(out[3], "╰──────────────────────────────────────╯");
    }

    #[test]
    fn a_narrow_panel_drops_its_meta_before_cutting_the_title() {
        let t = Theme::new(Depth::Mono);
        let area = Rect::new(0, 0, 20, 3);
        let mut buf = Buffer::empty(area);
        Panel::new("Projects")
            .meta("12 edits · 14 days")
            .draw(&mut buf, area, &t);
        assert_eq!(plain(&buf)[0], "╭─ Projects ───────╮");
    }

    #[test]
    fn titles_read_in_the_text_colour_not_the_border_grey() {
        let t = Theme::new(Depth::True);
        let area = Rect::new(0, 0, 30, 3);
        let mut buf = Buffer::empty(area);
        Panel::new("Activity").draw(&mut buf, area, &t);
        let title = &buf[(3, 0)];
        assert_eq!(title.symbol(), "A");
        assert_ne!(
            title.fg,
            buf[(1, 0)].fg,
            "the title is not drawn in the border colour"
        );
        let mut buf = Buffer::empty(area);
        Panel::new("Activity")
            .focused(true)
            .draw(&mut buf, area, &t);
        assert_eq!(Some(buf[(3, 0)].fg), t.accent.fg);
        assert!(
            buf[(3, 0)]
                .modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
    }

    #[test]
    fn ascii_panels_use_plain_corners() {
        let t = Theme::new(Depth::Mono).with_ascii(true);
        let area = Rect::new(0, 0, 12, 3);
        let mut buf = Buffer::empty(area);
        Panel::new("Git").draw(&mut buf, area, &t);
        assert!(plain(&buf).iter().all(|l| l.is_ascii()));
        assert_eq!(plain(&buf)[0], "+- Git ----+");
    }

    #[test]
    fn rows_and_cols_cover_the_area_exactly_and_honour_minimums() {
        let area = Rect::new(3, 5, 100, 30);
        let r = rows(area, &[(6, 3), (4, 2)]);
        assert_eq!(r.iter().map(|r| r.height).sum::<u16>(), 30);
        assert!(r[0].height >= 6 && r[1].height >= 4);
        assert_eq!(r[1].bottom(), area.bottom());
        let c = cols(area, &[(20, 3), (20, 2)]);
        assert_eq!(c[0].x, 3);
        assert_eq!(c[1].right(), area.right());
        assert_eq!(c.iter().map(|c| c.width).sum::<u16>(), 100);
        let e = even(area, 3);
        assert_eq!(e.iter().map(|c| c.width).sum::<u16>(), 100);
    }
}
