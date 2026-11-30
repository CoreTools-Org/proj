// view-switch compositing: whole-buffer slides, and component-aware enters where each part fades and moves as a unit
use super::{
    anim::ease_out,
    dither::{Blend, mix_cell},
};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    text::Span,
};

// how far a part travels as it enters, in cells
const SHIFT_X: f32 = 4.0;
const SHIFT_Y: f32 = 2.0;
// the latest a part may start, as a share of the transition; the rest is every part's own run
const SPREAD: f32 = 0.4;
// the stagger between neighbouring parts when there are few of them
const STEP: f32 = 0.08;
// the outgoing frame is gone by this share of the transition
const OUT_BY: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub rect: Rect,
    // the same rectangle was on screen before: it stays put and its content morphs
    pub shared: bool,
    // when this part starts, as a share of the transition
    pub delay: f32,
}

fn sym(b: &Buffer, x: u16, y: u16) -> &str {
    b[(x, y)].symbol()
}

// rounded boxes drawn in the frame
pub fn boxes(buf: &Buffer) -> Vec<Rect> {
    let a = buf.area;
    let mut out = Vec::new();
    for y in a.top()..a.bottom() {
        for x in a.left()..a.right() {
            if sym(buf, x, y) != "╭" {
                continue;
            }
            let mut x2 = x + 1;
            while x2 < a.right() && !matches!(sym(buf, x2, y), "╮" | "╭") {
                x2 += 1;
            }
            if x2 >= a.right() || sym(buf, x2, y) != "╮" {
                continue;
            }
            let mut y2 = y + 1;
            while y2 < a.bottom() && sym(buf, x, y2) == "│" {
                y2 += 1;
            }
            if y2 < a.bottom() && sym(buf, x, y2) == "╰" && sym(buf, x2, y2) == "╯" {
                out.push(Rect::new(x, y, x2 - x + 1, y2 - y + 1));
            }
        }
    }
    out
}

fn inside(r: &Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

// the frame's parts in reading order: the known rectangles (or the boxes found), then bands of loose rows around them
pub fn parts(buf: &Buffer, known: &[Rect]) -> Vec<Rect> {
    let a = buf.area;
    let mut v: Vec<Rect> = if known.is_empty() {
        boxes(buf)
    } else {
        known
            .iter()
            .map(|r| r.intersection(a))
            .filter(|r| r.area() > 0)
            .collect()
    };
    let mut band: Option<(u16, u16)> = None;
    let mut loose = Vec::new();
    for y in a.top()..a.bottom() {
        let busy = (a.left()..a.right())
            .any(|x| !v.iter().any(|r| inside(r, x, y)) && !sym(buf, x, y).trim().is_empty());
        band = match (band, busy) {
            (None, true) => Some((y, y)),
            (Some((s, _)), true) => Some((s, y)),
            (Some((s, e)), false) => {
                loose.push(Rect::new(a.x, s, a.width, e - s + 1));
                None
            }
            (None, false) => None,
        };
    }
    if let Some((s, e)) = band {
        loose.push(Rect::new(a.x, s, a.width, e - s + 1));
    }
    v.extend(loose);
    v.sort_by_key(|r| (r.y, r.x));
    v.dedup();
    v
}

// pairs the incoming parts with the outgoing ones and staggers the new ones in reading order
pub fn plan(before: &[Rect], after: &[Rect]) -> Vec<Part> {
    let fresh = after.iter().filter(|r| !before.contains(r)).count();
    let step = if fresh > 1 {
        STEP.min(SPREAD / (fresh - 1) as f32)
    } else {
        0.0
    };
    let mut k = 0;
    after
        .iter()
        .map(|r| {
            let shared = before.contains(r);
            let delay = if shared {
                0.0
            } else {
                k += 1;
                (k - 1) as f32 * step
            };
            Part {
                rect: *r,
                shared,
                delay,
            }
        })
        .collect()
}

// a part's own eased progress at overall progress `p`
pub fn local(p: f32, delay: f32) -> f32 {
    let win = (1.0 - SPREAD).max(0.05);
    ease_out(((p - delay) / win).clamp(0.0, 1.0))
}

fn wide(sym: &str) -> bool {
    Span::raw(sym).width() > 1
}

// at p >= 1 next is untouched
pub fn enter_parts(
    prev: &Buffer,
    next: &mut Buffer,
    p: f32,
    dir: Option<Dir>,
    plan: &[Part],
    mode: Blend,
) {
    if prev.area != next.area || p >= 1.0 {
        return;
    }
    let area = next.area;
    let fresh = next.clone();
    let blank = Cell::default();
    let p = p.max(0.0);
    let gone = ease_out((p / OUT_BY).clamp(0.0, 1.0));
    let mut faded = Cell::default();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let owner = plan.iter().rev().find(|pt| inside(&pt.rect, x, y));
            let (lx, ly) = (x - area.x, y - area.y);
            let before = &prev[(x, y)];
            let out = match owner {
                None => {
                    let mut c = Cell::default();
                    mix_cell(&mut c, before, &fresh[(x, y)], local(p, 0.0), lx, ly, mode);
                    c
                }
                Some(pt) if pt.shared => {
                    let mut c = Cell::default();
                    mix_cell(&mut c, before, &fresh[(x, y)], local(p, 0.0), lx, ly, mode);
                    c
                }
                Some(pt) => {
                    let e = local(p, pt.delay);
                    let (dx, dy) = match dir {
                        Some(Dir::Left) => ((SHIFT_X * (1.0 - e)).round() as i32, 0),
                        Some(Dir::Right) => (-(SHIFT_X * (1.0 - e)).round() as i32, 0),
                        Some(Dir::Up) => (0, (SHIFT_Y * (1.0 - e)).round() as i32),
                        Some(Dir::Down) => (0, -(SHIFT_Y * (1.0 - e)).round() as i32),
                        None => (0, 0),
                    };
                    let (sx, sy) = (i32::from(x) - dx, i32::from(y) - dy);
                    let src = if sx >= i32::from(pt.rect.x)
                        && sx < i32::from(pt.rect.right())
                        && sy >= i32::from(pt.rect.y)
                        && sy < i32::from(pt.rect.bottom())
                    {
                        &fresh[(sx as u16, sy as u16)]
                    } else {
                        &blank
                    };
                    mix_cell(&mut faded, before, &blank, gone, lx, ly, mode);
                    let mut c = Cell::default();
                    mix_cell(&mut c, &faded, src, e, lx, ly, mode);
                    c
                }
            };
            next[(x, y)] = out;
        }
    }
    // a wide glyph whose partner cell was overwritten would spill into its neighbour
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if wide(next[(x, y)].symbol())
                && (x + 1 >= area.right() || !next[(x + 1, y)].symbol().trim().is_empty())
            {
                next[(x, y)].set_symbol(" ");
            }
        }
    }
}

// the direction the old content moves: Left means the new view enters from the right
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

// a copy of the cells of `r`, keeping absolute coordinates so it pastes back in place
pub fn extract(buf: &Buffer, r: Rect) -> Buffer {
    let mut out = Buffer::default();
    extract_into(buf, r, &mut out);
    out
}

pub(super) fn extract_into(buf: &Buffer, r: Rect, out: &mut Buffer) {
    let r = r.intersection(buf.area);
    out.resize(r);
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            out[(x, y)].clone_from(&buf[(x, y)]);
        }
    }
}

// writes `src` into `dst`, never outside either area
pub fn paste(dst: &mut Buffer, src: &Buffer) {
    let r = src.area.intersection(dst.area);
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            dst[(x, y)].clone_from(&src[(x, y)]);
        }
    }
}

// writes the frame between `prev` and `next` for progress `p` into `next`; at p >= 1 `next` is untouched
pub fn slide_into(prev: &Buffer, next: &mut Buffer, p: f32, dir: Dir) {
    if prev.area != next.area || p >= 1.0 {
        return;
    }
    let area = next.area;
    let (w, h) = (usize::from(area.width), usize::from(area.height));
    if w == 0 || h == 0 {
        return;
    }
    let fresh = next.clone();
    let p = p.max(0.0);
    let horizontal = matches!(dir, Dir::Left | Dir::Right);
    let span = if horizontal { w } else { h };
    let off = ((p * span as f32).round() as usize).min(span);
    // for each destination cell: where it reads from, and whether that is the new view
    let pick = |x: usize, y: usize| -> (usize, usize, bool) {
        match dir {
            Dir::Left => {
                if x + off < w {
                    (x + off, y, false)
                } else {
                    (x + off - w, y, true)
                }
            }
            Dir::Right => {
                if x >= off {
                    (x - off, y, false)
                } else {
                    (x + w - off, y, true)
                }
            }
            Dir::Up => {
                if y + off < h {
                    (x, y + off, false)
                } else {
                    (x, y + off - h, true)
                }
            }
            Dir::Down => {
                if y >= off {
                    (x, y - off, false)
                } else {
                    (x, y + h - off, true)
                }
            }
        }
    };
    for y in 0..h {
        let mut last_new: Option<bool> = None;
        for x in 0..w {
            let (sx, sy, is_new) = pick(x, y);
            let (ax, ay) = (area.x + sx as u16, area.y + sy as u16);
            let src = if is_new {
                &fresh[(ax, ay)]
            } else {
                &prev[(ax, ay)]
            };
            let dst = &mut next[(area.x + x as u16, area.y + y as u16)];
            dst.clone_from(src);
            // a wide glyph cut by the seam would leave half of itself behind
            if horizontal && x > 0 && last_new.is_some_and(|n| n != is_new) {
                let before = &mut next[(area.x + x as u16 - 1, area.y + y as u16)];
                if wide(before.symbol()) {
                    before.set_symbol(" ");
                }
            }
            last_new = Some(is_new);
        }
        let end = &mut next[(area.x + w as u16 - 1, area.y + y as u16)];
        if horizontal && wide(end.symbol()) {
            end.set_symbol(" ");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn filled(area: Rect, text: &str) -> Buffer {
        let mut b = Buffer::empty(area);
        for y in area.top()..area.bottom() {
            b.set_string(area.x, y, text, Style::new());
        }
        b
    }

    fn row(b: &Buffer, y: u16) -> String {
        (b.area.left()..b.area.right())
            .map(|x| b[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn progress_zero_is_the_old_view_and_one_is_the_new_view_exactly() {
        let a = Rect::new(2, 1, 8, 3);
        let prev = filled(a, "aaaaaaaa");
        for dir in [Dir::Left, Dir::Right, Dir::Up, Dir::Down] {
            let mut next = filled(a, "bbbbbbbb");
            slide_into(&prev, &mut next, 0.0, dir);
            assert_eq!(next, prev, "{dir:?} at 0");
            let mut next = filled(a, "bbbbbbbb");
            slide_into(&prev, &mut next, 1.0, dir);
            assert_eq!(next, filled(a, "bbbbbbbb"), "{dir:?} at 1");
        }
    }

    #[test]
    fn a_left_slide_pushes_the_old_view_out_and_the_new_one_in_from_the_right() {
        let a = Rect::new(0, 0, 8, 1);
        let prev = filled(a, "aaaaaaaa");
        let mut next = filled(a, "bbbbbbbb");
        slide_into(&prev, &mut next, 0.5, Dir::Left);
        assert_eq!(row(&next, 0), "aaaabbbb");
        let mut next = filled(a, "bbbbbbbb");
        slide_into(&prev, &mut next, 0.5, Dir::Right);
        assert_eq!(row(&next, 0), "bbbbaaaa");
    }

    #[test]
    fn a_vertical_slide_moves_whole_rows() {
        let a = Rect::new(0, 0, 4, 4);
        let prev = filled(a, "aaaa");
        let mut next = filled(a, "bbbb");
        slide_into(&prev, &mut next, 0.5, Dir::Up);
        assert_eq!(
            [row(&next, 0), row(&next, 1), row(&next, 2), row(&next, 3)],
            ["aaaa", "aaaa", "bbbb", "bbbb"]
        );
    }

    #[test]
    fn wide_glyphs_are_never_split_by_the_seam() {
        let a = Rect::new(0, 0, 8, 1);
        let prev = filled(a, "日本語日");
        let next0 = filled(a, "日本語日");
        for step in 0..=20 {
            let mut next = next0.clone();
            slide_into(&prev, &mut next, step as f32 / 20.0, Dir::Left);
            let cells: Vec<&str> = (0..8).map(|x| next[(x, 0)].symbol()).collect();
            for (i, c) in cells.iter().enumerate() {
                if wide(c) {
                    assert!(i + 1 < 8 && cells[i + 1] == " ", "step {step}: {cells:?}");
                }
            }
        }
    }

    fn boxed(area: Rect, at: Rect, label: &str) -> Buffer {
        let mut b = Buffer::empty(area);
        let (r, bt) = (at.right() - 1, at.bottom() - 1);
        for x in at.x..=r {
            b[(x, at.y)].set_symbol("─");
            b[(x, bt)].set_symbol("─");
        }
        for y in at.y..=bt {
            b[(at.x, y)].set_symbol("│");
            b[(r, y)].set_symbol("│");
        }
        b[(at.x, at.y)].set_symbol("╭");
        b[(r, at.y)].set_symbol("╮");
        b[(at.x, bt)].set_symbol("╰");
        b[(r, bt)].set_symbol("╯");
        b.set_string(at.x + 1, at.y + 1, label, Style::new());
        b
    }

    #[test]
    fn boxes_and_loose_bands_are_found_in_reading_order() {
        let area = Rect::new(0, 0, 30, 10);
        let mut b = boxed(area, Rect::new(2, 3, 10, 4), "a");
        let other = boxed(area, Rect::new(14, 3, 10, 4), "b");
        for y in 3..7 {
            for x in 14..24 {
                b[(x, y)].clone_from(&other[(x, y)]);
            }
        }
        b.set_string(0, 0, "title", Style::new());
        b.set_string(0, 8, "footer", Style::new());
        assert_eq!(boxes(&b), [Rect::new(2, 3, 10, 4), Rect::new(14, 3, 10, 4)]);
        let p = parts(&b, &[]);
        assert_eq!(
            p,
            [
                Rect::new(0, 0, 30, 1),
                Rect::new(2, 3, 10, 4),
                Rect::new(14, 3, 10, 4),
                Rect::new(0, 8, 30, 1)
            ]
        );
        assert_eq!(
            parts(&b, &[Rect::new(2, 3, 22, 4)])[1],
            Rect::new(2, 3, 22, 4),
            "known parts win over found boxes"
        );
    }

    #[test]
    fn new_parts_stagger_and_shared_parts_start_at_once() {
        let a = Rect::new(0, 0, 10, 2);
        let b = Rect::new(10, 0, 10, 2);
        let c = Rect::new(0, 2, 20, 4);
        let pl = plan(&[a], &[a, b, c]);
        assert!(pl[0].shared && pl[0].delay == 0.0);
        assert!(!pl[1].shared && pl[1].delay == 0.0);
        assert!(pl[2].delay > pl[1].delay && pl[2].delay <= SPREAD);
        let many: Vec<Rect> = (0..12).map(|i| Rect::new(0, i, 5, 1)).collect();
        let pl = plan(&[], &many);
        assert!(
            pl.last().unwrap().delay <= SPREAD + 1e-6,
            "a long list never runs past the spread"
        );
        assert!(pl.windows(2).all(|w| w[1].delay > w[0].delay));
        assert_eq!(local(1.0, SPREAD), 1.0, "every part lands by the end");
        assert_eq!(local(0.1, 0.2), 0.0, "a part waits for its turn");
    }

    #[test]
    fn entering_parts_fade_and_travel_then_land_exactly() {
        let area = Rect::new(0, 0, 24, 6);
        let prev = filled(area, "oooooooooooooooooooooooo");
        let target = boxed(area, Rect::new(2, 1, 12, 4), "new");
        let pl = plan(&[], &parts(&target, &[]));
        let mode = Blend::Dither;
        let mut early = target.clone();
        enter_parts(&prev, &mut early, 0.05, Some(Dir::Left), &pl, mode);
        assert_ne!(early, target, "the start is not the end");
        let mut end = target.clone();
        enter_parts(&prev, &mut end, 1.0, Some(Dir::Left), &pl, mode);
        assert_eq!(end, target);
        let mut mid = target.clone();
        enter_parts(&prev, &mut mid, 0.5, None, &pl, mode);
        assert!(
            (0..24).all(|x| mid[(x, 0)].symbol() != "o" || x >= 24),
            "the outgoing frame is gone by the middle"
        );
    }

    #[test]
    fn nothing_is_written_outside_the_rectangle() {
        let full = Rect::new(0, 0, 12, 5);
        let mut frame = filled(full, "xxxxxxxxxxxx");
        let inner = Rect::new(3, 1, 6, 3);
        let prev = filled(inner, "pppppp");
        let mut next = extract(&frame, inner);
        next.set_string(3, 1, "nnnnnn", Style::new());
        slide_into(&prev, &mut next, 0.4, Dir::Left);
        paste(&mut frame, &next);
        assert_eq!(row(&frame, 0), "xxxxxxxxxxxx");
        assert_eq!(row(&frame, 4), "xxxxxxxxxxxx");
        assert_eq!(frame[(2, 2)].symbol(), "x");
        assert_eq!(frame[(9, 2)].symbol(), "x");
    }
}
