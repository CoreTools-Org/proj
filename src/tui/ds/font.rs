// eight-pixel grid folded into four rows of half blocks; every stroke is one pixel so the weight never changes
use crate::tui::{
    theme::{Theme, WHITE},
    widgets::put,
};
use ratatui::buffer::Buffer;

pub const HERO_ROWS: u16 = 4;
const GAP: u16 = 1;

// pixel rows top to bottom; rows left out are blank
type Glyph = (char, &'static [&'static str]);

const UPPER: [Glyph; 26] = [
    ('A', &[".##.", "#..#", "#..#", "####", "#..#", "#..#"]),
    ('B', &["###.", "#..#", "###.", "#..#", "#..#", "###."]),
    ('C', &[".###", "#...", "#...", "#...", "#...", ".###"]),
    ('D', &["###.", "#..#", "#..#", "#..#", "#..#", "###."]),
    ('E', &["####", "#...", "###.", "#...", "#...", "####"]),
    ('F', &["####", "#...", "###.", "#...", "#...", "#..."]),
    ('G', &[".###", "#...", "#...", "#.##", "#..#", ".###"]),
    ('H', &["#..#", "#..#", "####", "#..#", "#..#", "#..#"]),
    ('I', &["###", ".#.", ".#.", ".#.", ".#.", "###"]),
    ('J', &["...#", "...#", "...#", "...#", "#..#", ".##."]),
    ('K', &["#..#", "#.#.", "##..", "#.#.", "#..#", "#..#"]),
    ('L', &["#...", "#...", "#...", "#...", "#...", "####"]),
    ('M', &["#...#", "##.##", "#.#.#", "#...#", "#...#", "#...#"]),
    ('N', &["#...#", "##..#", "#.#.#", "#..##", "#...#", "#...#"]),
    ('O', &[".##.", "#..#", "#..#", "#..#", "#..#", ".##."]),
    ('P', &["###.", "#..#", "#..#", "###.", "#...", "#..."]),
    ('Q', &[".##.", "#..#", "#..#", "#..#", "#.#.", ".#.#"]),
    ('R', &["###.", "#..#", "#..#", "###.", "#.#.", "#..#"]),
    ('S', &[".###", "#...", ".##.", "...#", "...#", "###."]),
    ('T', &["#####", "..#..", "..#..", "..#..", "..#..", "..#.."]),
    ('U', &["#..#", "#..#", "#..#", "#..#", "#..#", ".##."]),
    ('V', &["#...#", "#...#", "#...#", ".#.#.", ".#.#.", "..#.."]),
    ('W', &["#...#", "#...#", "#...#", "#.#.#", "##.##", "#...#"]),
    ('X', &["#...#", ".#.#.", "..#..", "..#..", ".#.#.", "#...#"]),
    ('Y', &["#...#", ".#.#.", "..#..", "..#..", "..#..", "..#.."]),
    ('Z', &["####", "...#", "..#.", ".#..", "#...", "####"]),
];

const LOWER: [Glyph; 26] = [
    ('a', &["....", "....", ".###", "#..#", "#..#", ".###"]),
    ('b', &["#...", "#...", "###.", "#..#", "#..#", "###."]),
    ('c', &["...", "...", ".##", "#..", "#..", ".##"]),
    ('d', &["...#", "...#", ".###", "#..#", "#..#", ".###"]),
    ('e', &["....", "....", ".##.", "####", "#...", ".###"]),
    ('f', &[".##", "#..", "###", "#..", "#..", "#.."]),
    (
        'g',
        &[
            "....", "....", ".###", "#..#", "#..#", ".###", "...#", ".##.",
        ],
    ),
    ('h', &["#...", "#...", "###.", "#..#", "#..#", "#..#"]),
    ('i', &["#", ".", "#", "#", "#", "#"]),
    ('j', &[".#", "..", ".#", ".#", ".#", ".#", ".#", "#."]),
    ('k', &["#..", "#..", "#.#", "##.", "#.#", "#.#"]),
    ('l', &["#.", "#.", "#.", "#.", "#.", ".#"]),
    ('m', &[".....", ".....", "####.", "#.#.#", "#.#.#", "#.#.#"]),
    ('n', &["....", "....", "###.", "#..#", "#..#", "#..#"]),
    ('o', &["....", "....", ".##.", "#..#", "#..#", ".##."]),
    (
        'p',
        &[
            "....", "....", "###.", "#..#", "#..#", "###.", "#...", "#...",
        ],
    ),
    (
        'q',
        &[
            "....", "....", ".###", "#..#", "#..#", ".###", "...#", "...#",
        ],
    ),
    ('r', &["....", "....", "#.##", "##..", "#...", "#..."]),
    ('s', &["....", "....", ".###", "##..", "..##", "###."]),
    ('t', &[".#.", ".#.", "###", ".#.", ".#.", "..#"]),
    ('u', &["....", "....", "#..#", "#..#", "#..#", ".###"]),
    ('v', &[".....", ".....", "#...#", "#...#", ".#.#.", "..#.."]),
    ('w', &[".....", ".....", "#...#", "#.#.#", "#.#.#", ".#.#."]),
    ('x', &["....", "....", "#..#", ".##.", ".##.", "#..#"]),
    (
        'y',
        &[
            "....", "....", "#..#", "#..#", "#..#", ".###", "...#", ".##.",
        ],
    ),
    ('z', &["....", "....", "####", "..#.", ".#..", "####"]),
];

const DIGITS: [Glyph; 10] = [
    ('0', &[".##.", "#..#", "#.##", "##.#", "#..#", ".##."]),
    ('1', &[".#.", "##.", ".#.", ".#.", ".#.", "###"]),
    ('2', &[".##.", "#..#", "...#", "..#.", ".#..", "####"]),
    ('3', &["###.", "...#", ".##.", "...#", "...#", "###."]),
    ('4', &["#..#", "#..#", "####", "...#", "...#", "...#"]),
    ('5', &["####", "#...", "###.", "...#", "...#", "###."]),
    ('6', &[".##.", "#...", "###.", "#..#", "#..#", ".##."]),
    ('7', &["####", "...#", "..#.", ".#..", ".#..", ".#.."]),
    ('8', &[".##.", "#..#", ".##.", "#..#", "#..#", ".##."]),
    ('9', &[".##.", "#..#", "#..#", ".###", "...#", ".##."]),
];

const MARKS: [Glyph; 18] = [
    (' ', &["..", "..", "..", "..", "..", ".."]),
    ('.', &[".", ".", ".", ".", ".", "#"]),
    (',', &["..", "..", "..", "..", "..", ".#", "#."]),
    ('\'', &["#", "#"]),
    ('"', &["#.#", "#.#"]),
    ('!', &["#", "#", "#", "#", ".", "#"]),
    ('?', &[".##.", "#..#", "..#.", ".#..", "....", ".#.."]),
    ('-', &["...", "...", "...", "###"]),
    (
        '_',
        &["....", "....", "....", "....", "....", "....", "####"],
    ),
    (':', &[".", ".", "#", ".", ".", "#"]),
    (';', &["..", "..", ".#", "..", "..", ".#", "#."]),
    ('/', &["...#", "...#", "..#.", ".#..", "#...", "#..."]),
    ('(', &[".#", "#.", "#.", "#.", "#.", ".#"]),
    (')', &["#.", ".#", ".#", ".#", ".#", "#."]),
    ('&', &[".#...", "#.#..", ".#...", "#.#.#", "#..#.", ".##.#"]),
    ('+', &["...", "...", ".#.", "###", ".#.", "..."]),
    ('=', &["...", "...", "###", "...", "###", "..."]),
    ('#', &[".#.#.", "#####", ".#.#.", ".#.#.", "#####", ".#.#."]),
];

fn rows(c: char) -> Option<&'static [&'static str]> {
    [&UPPER[..], &LOWER[..], &DIGITS[..], &MARKS[..]]
        .into_iter()
        .flatten()
        .find(|(k, _)| *k == c)
        .map(|(_, g)| *g)
}

fn width_of(g: &[&str]) -> u16 {
    g.iter().map(|r| r.len()).max().unwrap_or(0) as u16
}

pub fn supports(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| rows(c).is_some())
}

// columns `text` takes in the hero face; None when a character has no glyph
pub fn hero_width(text: &str) -> Option<u16> {
    let mut w = 0u16;
    for (i, c) in text.chars().enumerate() {
        w += width_of(rows(c)?) + if i > 0 { GAP } else { 0 };
    }
    Some(w)
}

fn px(g: &[&str], row: usize, col: usize) -> bool {
    g.get(row)
        .is_some_and(|l| l.as_bytes().get(col) == Some(&b'#'))
}

// one cell from its two pixels: half blocks, or plain ascii that keeps the same silhouette
fn cell(top: bool, bot: bool, ascii: bool) -> Option<&'static str> {
    match (top, bot, ascii) {
        (false, false, _) => None,
        (true, true, false) => Some("█"),
        (true, false, false) => Some("▀"),
        (false, true, false) => Some("▄"),
        (true, true, true) => Some("#"),
        (true, false, true) => Some("\""),
        (false, true, true) => Some("."),
    }
}

// `shine` < 0 means no glint; None when a character has no glyph
pub fn hero_text(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    text: &str,
    right: u16,
    t: &Theme,
    shine: f32,
) -> Option<u16> {
    let total = hero_width(text)?;
    let mut cx = x;
    for (i, c) in text.chars().enumerate() {
        let g = rows(c)?;
        if i > 0 {
            cx += GAP;
        }
        let gw = width_of(g);
        for col in 0..gw {
            let pos = f32::from(cx + col - x) / f32::from(total.max(2) - 1);
            let mut rgb = t.grad_at(pos);
            if shine >= 0.0 {
                let glint = 1.0 - ((pos - shine).abs() * 6.0).min(1.0);
                rgb = rgb.mix(t.tone_rgb(WHITE), glint * 0.5);
            }
            let style = if t.mono() { t.bold } else { t.fg(rgb) };
            for row in 0..HERO_ROWS {
                let (r, c) = (usize::from(row) * 2, usize::from(col));
                let Some(sym) = cell(px(g, r, c), px(g, r + 1, c), t.ascii) else {
                    continue;
                };
                let cxx = cx + col;
                if cxx < right {
                    put(buf, cxx, y + row, sym, right, style);
                }
            }
        }
        cx += gw;
    }
    Some(cx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::layout::Rect;

    fn ink(buf: &Buffer) -> usize {
        buf.content.iter().filter(|c| c.symbol() != " ").count()
    }

    #[test]
    fn every_ascii_letter_digit_and_common_mark_has_a_glyph_with_ink() {
        let t = Theme::new(Depth::True);
        for c in ('a'..='z').chain('A'..='Z').chain('0'..='9') {
            let s = c.to_string();
            let w = hero_width(&s).unwrap_or_else(|| panic!("{c} has no glyph"));
            assert!((1..=5).contains(&w), "{c}: {w}");
            let mut buf = Buffer::empty(Rect::new(0, 0, w, HERO_ROWS));
            hero_text(&mut buf, 0, 0, &s, w, &t, -1.0).unwrap();
            assert!(ink(&buf) >= 3, "{c} drew {} cells", ink(&buf));
        }
        for c in ".,'\"!?-_:;/()&+=#".chars() {
            assert!(supports(&c.to_string()), "{c} has no glyph");
        }
        assert!(supports("Hello, world!") && !supports("Zoë") && !supports(""));
    }

    #[test]
    fn every_glyph_sits_on_the_eight_pixel_grid_with_even_rows() {
        for (c, g) in UPPER.iter().chain(&LOWER).chain(&DIGITS).chain(&MARKS) {
            assert!(
                g.len() <= usize::from(HERO_ROWS) * 2,
                "{c} is taller than the grid"
            );
            let w = g[0].len();
            assert!(
                g.iter()
                    .all(|r| r.len() == w && r.bytes().all(|b| b == b'#' || b == b'.')),
                "{c} has ragged rows"
            );
        }
        for (c, g) in UPPER.iter().chain(&DIGITS) {
            assert!(
                g.len() == 6 && g[0].contains('#') && g[5].contains('#'),
                "{c} spans the full cap height"
            );
        }
        for c in "acemnorsuvwxz".chars() {
            let g = rows(c).unwrap();
            assert!(
                !g[0].contains('#')
                    && !g[1].contains('#')
                    && g[2].contains('#')
                    && g[5].contains('#'),
                "{c} keeps the x-height"
            );
        }
    }

    #[test]
    fn widths_add_a_gap_between_glyphs_and_descenders_reach_the_last_row() {
        assert_eq!(hero_width("ab"), Some(4 + 1 + 4));
        assert_eq!(hero_width("i"), Some(1));
        let t = Theme::new(Depth::Mono);
        let last = HERO_ROWS - 1;
        let low = |b: &Buffer| (0..4).any(|x| b[(x, last)].symbol() != " ");
        for c in ["g", "p", "q", "y", "j"] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 4, HERO_ROWS));
            hero_text(&mut buf, 0, 0, c, 4, &t, -1.0);
            assert!(low(&buf), "{c} hangs below the line");
        }
        for c in ["a", "A", "x", "7"] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 4, HERO_ROWS));
            hero_text(&mut buf, 0, 0, c, 4, &t, -1.0);
            assert!(!low(&buf), "{c} sits on the line");
        }
    }

    #[test]
    fn ascii_terminals_get_plain_characters_and_the_right_edge_clips() {
        let t = Theme::new(Depth::Mono).with_ascii(true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, HERO_ROWS));
        hero_text(&mut buf, 0, 0, "Zak", 6, &t, -1.0);
        assert!(buf.content.iter().all(|c| c.symbol().is_ascii()));
        assert!((6..20).all(|x| (0..HERO_ROWS).all(|y| buf[(x, y)].symbol() == " ")));
        assert_eq!(
            (buf[(0, 0)].symbol(), buf[(3, 0)].symbol()),
            ("\"", "#"),
            "the top half of a cell is a quote, a full cell a hash"
        );
    }
}
