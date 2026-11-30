// a cell is about twice as tall as wide, so a square six columns wide is three rows tall
use super::font::{HERO_ROWS, hero_text, hero_width};
use crate::tui::{
    theme::Theme,
    widgets::{put, str_width},
};
use ratatui::{
    buffer::Buffer,
    style::{Modifier, Style},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Large,
    Medium,
    Bar,
    Compact,
}

// mask per row: f fill, l line, o line over the fill, space nothing
struct Art {
    rows: &'static [&'static str],
    mask: &'static [&'static str],
}

const LARGE: Art = Art {
    rows: &[
        "██████    ",
        "███┌─────┐",
        "███│██   │",
        "   │     │",
        "   └─────┘",
    ],
    mask: &[
        "ffffff    ",
        "fffooollll",
        "fffoff   l",
        "   l     l",
        "   lllllll",
    ],
};
const LARGE_ASCII: Art = Art {
    rows: &[
        "######    ",
        "###+-----+",
        "###|##   |",
        "   |     |",
        "   +-----+",
    ],
    mask: LARGE.mask,
};
const MEDIUM: Art = Art {
    rows: &["████  ", "██┌──┐", "  └──┘"],
    mask: &["ffff  ", "ffooll", "  llll"],
};
const MEDIUM_ASCII: Art = Art {
    rows: &["####  ", "##+--+", "  +--+"],
    mask: MEDIUM.mask,
};
const BAR: Art = Art {
    rows: &["██─┐", " └─┘"],
    mask: &["ffll", " lll"],
};
const BAR_ASCII: Art = Art {
    rows: &["##-+", " +-+"],
    mask: BAR.mask,
};
const COMPACT: Art = Art {
    rows: &["■□"],
    mask: &["fl"],
};
const COMPACT_ASCII: Art = Art {
    rows: &["#o"],
    mask: COMPACT.mask,
};
const WORD: &str = "proj";
const SPACE: u16 = 2;

fn art(size: Size, ascii: bool) -> &'static Art {
    match (size, ascii) {
        (Size::Large, false) => &LARGE,
        (Size::Large, true) => &LARGE_ASCII,
        (Size::Medium, false) => &MEDIUM,
        (Size::Medium, true) => &MEDIUM_ASCII,
        (Size::Bar, false) => &BAR,
        (Size::Bar, true) => &BAR_ASCII,
        (Size::Compact, false) => &COMPACT,
        (Size::Compact, true) => &COMPACT_ASCII,
    }
}

fn gap(size: Size) -> u16 {
    if size == Size::Compact { 1 } else { SPACE }
}

pub fn word_style(t: &Theme) -> Style {
    if t.mono() {
        t.bold
    } else {
        t.accent.patch(t.bold)
    }
}

pub fn logo_size(size: Size, ascii: bool) -> (u16, u16) {
    let (mw, mh) = mark_size(size, ascii);
    let ww = match size {
        Size::Large => hero_width(WORD).unwrap_or(4),
        _ => WORD.len() as u16,
    };
    (
        mw + gap(size) + ww,
        mh.max(if size == Size::Large { HERO_ROWS } else { 1 }),
    )
}

pub fn logo(buf: &mut Buffer, x: u16, y: u16, right: u16, size: Size, t: &Theme) -> u16 {
    let (_, mh) = mark_size(size, t.ascii);
    let mw = mark_only(buf, x, y, right, size, t);
    let wx = x + mw + gap(size);
    match size {
        Size::Large => {
            let wy = y + mh.saturating_sub(HERO_ROWS).div_ceil(2);
            hero_text(buf, wx, wy, WORD, right, t, -1.0).unwrap_or(wx)
        }
        Size::Medium => put(buf, wx, y + 1, WORD, right, word_style(t)),
        Size::Bar | Size::Compact => put(buf, wx, y, WORD, right, word_style(t)),
    }
}

pub fn mark_only(buf: &mut Buffer, x: u16, y: u16, right: u16, size: Size, t: &Theme) -> u16 {
    let a = art(size, t.ascii);
    let fill = if t.mono() { t.bold } else { t.accent };
    let line = if t.mono() { t.text } else { t.bold };
    // a line over the fill keeps the fill behind it: the accent as background, or reversed text without colour
    let over = match t.accent.fg {
        Some(bg) if !t.mono() => line.bg(bg),
        _ => line.add_modifier(Modifier::REVERSED),
    };
    let mut mw = 0u16;
    for (i, (row, mask)) in a.rows.iter().zip(a.mask).enumerate() {
        let mut cx = x;
        for (ch, m) in row.chars().zip(mask.chars()) {
            let mut b = [0u8; 4];
            let s = ch.encode_utf8(&mut b);
            let st = match m {
                'f' => Some(fill),
                'l' => Some(line),
                'o' => Some(over),
                _ => None,
            };
            if let Some(st) = st
                && ch != ' '
            {
                put(buf, cx, y + i as u16, s, right, st);
            }
            cx += str_width(s) as u16;
        }
        mw = mw.max(cx - x);
    }
    mw
}

pub fn mark_size(size: Size, ascii: bool) -> (u16, u16) {
    let a = art(size, ascii);
    (
        a.rows.iter().map(|r| str_width(r)).max().unwrap_or(0) as u16,
        a.rows.len() as u16,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::layout::Rect;

    const SIZES: [Size; 4] = [Size::Large, Size::Medium, Size::Bar, Size::Compact];

    fn text(b: &Buffer) -> Vec<String> {
        (0..b.area.height)
            .map(|y| {
                (0..b.area.width)
                    .map(|x| b[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn every_size_fits_its_stated_box_in_every_depth() {
        for size in SIZES {
            for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
                for ascii in [false, true] {
                    let t = Theme::new(depth).with_ascii(ascii);
                    let (w, h) = logo_size(size, ascii);
                    let mut buf = Buffer::empty(Rect::new(0, 0, w + 4, h + 2));
                    let end = logo(&mut buf, 0, 0, w + 4, size, &t);
                    assert_eq!(end, w, "{size:?} {depth:?} ascii={ascii}");
                    let rows = text(&buf);
                    assert!(
                        rows[h as usize..].iter().all(|r| r.trim().is_empty()),
                        "{size:?}: nothing below the logo"
                    );
                    if ascii {
                        assert!(rows.iter().all(|r| r.is_ascii()), "{rows:?}");
                    }
                }
            }
        }
        assert_eq!(logo_size(Size::Compact, false).1, 1);
        assert_eq!(
            mark_size(Size::Bar, false).1,
            2,
            "the top bar mark spans two rows"
        );
    }

    #[test]
    fn masks_match_their_art_cell_for_cell() {
        for size in SIZES {
            for ascii in [false, true] {
                let a = art(size, ascii);
                assert_eq!(a.rows.len(), a.mask.len(), "{size:?}");
                for (r, m) in a.rows.iter().zip(a.mask.iter()) {
                    assert_eq!(r.chars().count(), m.chars().count(), "{size:?} {r:?}");
                    for (c, k) in r.chars().zip(m.chars()) {
                        assert_eq!(
                            c == ' ',
                            k == ' ',
                            "{size:?} {r:?}: blank cells and blank mask agree"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_large_squares_keep_square_corners_and_truly_overlap() {
        let t = Theme::new(Depth::True);
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 5));
        logo(&mut buf, 0, 0, 40, Size::Large, &t);
        let rows = text(&buf);
        assert!(
            rows[0].starts_with("██████"),
            "a solid filled square: {:?}",
            rows[0]
        );
        assert!(rows[2].starts_with("███│██"), "{:?}", rows[2]);
        assert!(rows[4].starts_with("   └─────┘"), "{:?}", rows[4]);
        assert!(
            rows.iter()
                .all(|r| !r.contains(['╭', '╮', '╰', '╯', '▟', '▙', '▜', '▛'])),
            "no rounded corners: {rows:?}"
        );
        let accent = t.accent.fg.unwrap();
        assert_eq!(buf[(1, 1)].fg, accent, "the fill takes the accent");
        assert_eq!(
            (buf[(3, 1)].symbol(), buf[(3, 1)].bg),
            ("┌", accent),
            "the outline's corner lies over the fill"
        );
        assert_eq!(
            buf[(9, 1)].bg,
            ratatui::style::Color::Reset,
            "outside the fill the outline has no background"
        );
        // the fill is six columns by three rows, square in two-to-one cells, and so is the outline's centre line
        let filled = |m: &str| m.chars().filter(|c| matches!(c, 'f' | 'o')).count();
        assert_eq!(
            LARGE.mask.iter().map(|m| filled(m)).collect::<Vec<_>>(),
            [6, 6, 6, 0, 0]
        );
        assert_eq!(
            (
                rows[1].chars().position(|c| c == '┌'),
                rows[1].chars().position(|c| c == '┐')
            ),
            (Some(3), Some(9))
        );
        assert_eq!(
            (rows[1].chars().nth(3), rows[4].chars().nth(3)),
            (Some('┌'), Some('└')),
            "rows one to four: three rows apart, as wide as six columns"
        );
        assert_eq!(
            buf[(12, 2)].symbol(),
            "█",
            "the wordmark is drawn beside the mark"
        );
        assert_eq!(
            buf[(12, 2)].fg,
            t.grad(0.0).fg.unwrap(),
            "the wordmark starts on the accent"
        );
    }

    #[test]
    fn the_bar_mark_runs_from_the_filled_tile_down_to_the_outline_and_mono_reverses_the_overlap() {
        let t = Theme::new(Depth::True);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 2));
        logo(&mut buf, 0, 0, 12, Size::Bar, &t);
        let rows = text(&buf);
        assert!(rows[0].starts_with("██─┐  proj"), "{:?}", rows[0]);
        assert!(rows[1].starts_with(" └─┘"), "{:?}", rows[1]);
        assert_eq!(buf[(0, 0)].fg, t.accent.fg.unwrap());
        let wx = rows[0]
            .find("proj")
            .map(|b| rows[0][..b].chars().count() as u16)
            .unwrap();
        assert_eq!(
            buf[(wx, 0)].fg,
            t.accent.fg.unwrap(),
            "the wordmark is coloured"
        );
        let m = Theme::new(Depth::Mono);
        let mut mb = Buffer::empty(Rect::new(0, 0, 12, 5));
        logo(&mut mb, 0, 0, 12, Size::Large, &m);
        assert!(
            mb[(3, 1)].modifier.contains(Modifier::REVERSED),
            "without colour the overlap is reversed"
        );
    }
}
