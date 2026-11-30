use super::grid::Viewport;
use crate::{
    settings::Motion,
    tui::{
        dither::{Blend, mix_cell},
        theme::{Depth, Theme},
    },
};
use ratatui::{
    buffer::{Buffer, Cell},
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind},
    layout::Rect,
    style::Modifier,
};
use std::time::Instant;

// rows one wheel notch moves
pub const WHEEL: u16 = 3;
// how much of an edge row shows while more content waits beyond it
const EDGE: f32 = 0.55;

#[derive(Clone, Debug)]
pub struct Page {
    view: Viewport,
    height: u16,
    total: u16,
}

impl Page {
    pub fn new(now: Instant) -> Self {
        Self {
            view: Viewport::new(now),
            height: 0,
            total: 0,
        }
    }

    // the window and canvas heights of this frame; a canvas that shrank pulls the offset back at once
    pub fn measure(&mut self, height: u16, total: u16, now: Instant) {
        self.height = height;
        self.total = total;
        self.view.clamp(height, total, now);
    }

    pub fn overflows(&self) -> bool {
        self.total > self.height
    }

    // the width a canvas gets inside `area`: one column goes to the scrollbar when the content is taller
    pub fn inner_width(area: Rect, total: u16) -> u16 {
        if total > area.height {
            area.width.saturating_sub(2)
        } else {
            area.width
        }
    }

    pub fn offset(&self, now: Instant) -> u16 {
        self.view.value(now)
    }

    pub fn target(&self) -> u16 {
        self.view.target()
    }

    // keeps canvas rows top..bottom on screen, the way focus moves
    pub fn follow(&mut self, top: u16, bottom: u16, now: Instant, motion: Motion) {
        self.view
            .follow(top, bottom, self.height, self.total, now, motion);
    }

    pub fn to(&mut self, want: u16, now: Instant, motion: Motion) {
        self.view.to(want, self.height, self.total, now, motion);
    }

    pub fn by(&mut self, d: i32, now: Instant, motion: Motion) {
        let want = (i32::from(self.view.target()) + d).max(0) as u16;
        self.to(want, now, motion);
    }

    // page up and down, home and end; true when the key was a page key
    pub fn key(&mut self, k: &KeyEvent, now: Instant, motion: Motion) -> bool {
        if k.kind == KeyEventKind::Release || k.modifiers.intersects(KeyModifiers::ALT) {
            return false;
        }
        let page = i32::from(self.height.saturating_sub(2).max(1));
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::PageDown => self.by(page, now, motion),
            KeyCode::PageUp => self.by(-page, now, motion),
            KeyCode::Char('d') if ctrl => self.by(page / 2, now, motion),
            KeyCode::Char('u') if ctrl => self.by(-page / 2, now, motion),
            KeyCode::Home => self.to(0, now, motion),
            KeyCode::End => self.to(u16::MAX, now, motion),
            _ => return false,
        }
        true
    }

    // the wheel; true when it moved the page
    pub fn wheel(&mut self, kind: MouseEventKind, now: Instant, motion: Motion) -> bool {
        let before = self.view.target();
        match kind {
            MouseEventKind::ScrollDown => self.by(i32::from(WHEEL), now, motion),
            MouseEventKind::ScrollUp => self.by(-i32::from(WHEEL), now, motion),
            _ => return false,
        }
        self.view.target() != before
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.view.moving(now)
    }

    // where a canvas rectangle lands on screen this frame, clipped to the window
    pub fn on_screen(&self, r: Rect, area: Rect, now: Instant) -> Option<Rect> {
        let off = i32::from(self.offset(now));
        let top = i32::from(r.y) - off + i32::from(area.y);
        let bottom = top + i32::from(r.height);
        let (a, b) = (
            top.max(i32::from(area.y)),
            bottom.min(i32::from(area.bottom())),
        );
        (b > a).then(|| Rect::new(r.x, a as u16, r.width, (b - a) as u16))
    }

    // copies the window of `canvas` into `area`, fades the edges with more beyond them and draws the scrollbar
    pub fn blit(&self, buf: &mut Buffer, area: Rect, canvas: &Buffer, now: Instant, t: &Theme) {
        let area = area.intersection(buf.area);
        let exact = self.view.exact(now);
        let off = exact.round() as u16;
        let cw = canvas.area.width.min(area.width);
        for vy in 0..area.height {
            let cy = vy + off;
            if cy >= canvas.area.bottom() {
                break;
            }
            for dx in 0..cw {
                let (sx, x) = (canvas.area.x + dx, area.x + dx);
                if sx < canvas.area.right() {
                    buf[(x, area.y + vy)].clone_from(&canvas[(sx, cy)]);
                }
            }
        }
        if !self.overflows() || area.height < 3 {
            return;
        }
        let more_above = off > 0;
        let more_below = u32::from(off) + u32::from(area.height) < u32::from(self.total);
        let rows = Rect::new(area.x, area.y, cw, area.height);
        if more_above {
            fade_row(buf, rows, area.y, EDGE, t);
        }
        if more_below {
            fade_row(buf, rows, area.bottom() - 1, EDGE, t);
        }
        scrollbar(
            buf,
            Rect::new(area.right() - 1, area.y, 1, area.height),
            exact,
            area.height,
            self.total,
            t,
        );
    }
}

// the selected row never fades
pub fn list_edges(
    buf: &mut Buffer,
    rows: Rect,
    top: usize,
    shown: usize,
    len: usize,
    sel: Option<usize>,
    t: &Theme,
) {
    if shown < 3 || rows.height < 3 {
        return;
    }
    if top > 0 && sel != Some(top) {
        fade_row(buf, rows, rows.y, EDGE, t);
    }
    let last = top + shown - 1;
    if top + shown < len && sel != Some(last) {
        fade_row(buf, rows, rows.y + shown as u16 - 1, EDGE, t);
    }
}

// dims one row toward the background; in true colour it fades, elsewhere it turns dim so glyphs never change
fn fade_row(buf: &mut Buffer, rows: Rect, y: u16, keep: f32, t: &Theme) {
    if y < rows.y || y >= rows.bottom() {
        return;
    }
    let mode = Blend::for_theme(t);
    let blank = Cell::default();
    for x in rows.left()..rows.right() {
        let cell = buf[(x, y)].clone();
        if cell.symbol().trim().is_empty() {
            continue;
        }
        if t.depth == Depth::True {
            let mut out = Cell::default();
            mix_cell(
                &mut out,
                &blank,
                &cell,
                keep.max(0.5),
                x - rows.x,
                y - rows.y,
                mode,
            );
            buf[(x, y)] = out;
        } else {
            buf[(x, y)].modifier.insert(Modifier::DIM);
        }
    }
}

// a one-column bar: a faint track and a thumb sized to the share of the canvas on screen
pub fn scrollbar(buf: &mut Buffer, r: Rect, off: f32, view: u16, total: u16, t: &Theme) {
    if r.height == 0 || r.width == 0 || total <= view {
        return;
    }
    let h = f32::from(r.height);
    let thumb = (h * f32::from(view) / f32::from(total)).clamp(1.0, h);
    let room = h - thumb;
    let span = f32::from(total - view).max(1.0);
    let start = (off.clamp(0.0, span) / span * room).round();
    let (track, knob) = if t.ascii { ("|", "#") } else { ("│", "┃") };
    for i in 0..r.height {
        let y = r.y + i;
        let fi = f32::from(i);
        let on = fi >= start && fi < start + thumb.round().max(1.0);
        let (s, st) = if on { (knob, t.dim) } else { (track, t.faint) };
        if y < buf.area.bottom() && r.x < buf.area.right() {
            buf[(r.x, y)].set_symbol(s).set_style(st);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;
    use std::time::Duration;

    fn canvas(w: u16, h: u16) -> Buffer {
        let mut b = Buffer::empty(Rect::new(0, 0, w, h));
        for y in 0..h {
            b.set_string(0, y, format!("row{y:02}"), Style::new());
        }
        b
    }

    fn col(b: &Buffer, x: u16) -> String {
        (b.area.top()..b.area.bottom())
            .map(|y| b[(x, y)].symbol())
            .collect()
    }

    fn line(b: &Buffer, y: u16) -> String {
        (b.area.left()..b.area.right())
            .map(|x| b[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn a_tall_canvas_shows_a_window_and_a_scrollbar_and_a_short_one_neither() {
        let t = Theme::new(Depth::Mono);
        let now = Instant::now();
        let mut p = Page::new(now);
        let area = Rect::new(0, 0, 12, 5);
        p.measure(5, 20, now);
        assert!(p.overflows());
        assert_eq!(Page::inner_width(area, 20), 10);
        let mut b = Buffer::empty(area);
        p.blit(&mut b, area, &canvas(10, 20), now, &t);
        assert_eq!(line(&b, 0).trim_end_matches(['│', '┃']).trim_end(), "row00");
        assert_eq!(col(&b, 11), "┃││││", "the thumb starts at the top");
        let mut q = Page::new(now);
        q.measure(5, 3, now);
        assert!(!q.overflows());
        assert_eq!(Page::inner_width(area, 3), 12);
        let mut s = Buffer::empty(area);
        q.blit(&mut s, area, &canvas(12, 3), now, &t);
        assert_eq!(col(&s, 11), "     ");
    }

    #[test]
    fn page_keys_and_the_wheel_move_and_clamp_and_ease_at_full_motion() {
        let t0 = Instant::now();
        let mut p = Page::new(t0);
        p.measure(10, 50, t0);
        let k = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        assert!(p.key(&k(KeyCode::PageDown), t0, Motion::Off));
        assert_eq!(p.offset(t0), 8);
        assert!(p.key(&k(KeyCode::End), t0, Motion::Off));
        assert_eq!(p.offset(t0), 40, "end shows the last full window");
        assert!(p.key(&k(KeyCode::Home), t0, Motion::Off));
        assert_eq!(p.offset(t0), 0);
        assert!(
            !p.wheel(MouseEventKind::ScrollUp, t0, Motion::Off),
            "already at the top"
        );
        assert!(p.wheel(MouseEventKind::ScrollDown, t0, Motion::Off));
        assert_eq!(p.offset(t0), WHEEL);
        assert!(!p.key(&k(KeyCode::Char('x')), t0, Motion::Off));
        p.key(&k(KeyCode::End), t0, Motion::Full);
        assert!(p.moving(t0 + Duration::from_millis(20)));
        let mid = p.offset(t0 + Duration::from_millis(60));
        assert!(mid > WHEEL && mid < 40, "{mid}");
        assert_eq!(p.offset(t0 + Duration::from_secs(2)), 40);
        assert!(!p.moving(t0 + Duration::from_secs(2)));
    }

    #[test]
    fn a_shrinking_canvas_pulls_the_window_back_and_on_screen_clips() {
        let t0 = Instant::now();
        let mut p = Page::new(t0);
        p.measure(10, 50, t0);
        p.to(30, t0, Motion::Off);
        p.measure(10, 20, t0);
        assert_eq!(p.offset(t0), 10);
        let area = Rect::new(0, 4, 40, 10);
        assert_eq!(
            p.on_screen(Rect::new(2, 12, 5, 4), area, t0),
            Some(Rect::new(2, 6, 5, 4))
        );
        assert_eq!(
            p.on_screen(Rect::new(2, 8, 5, 4), area, t0),
            Some(Rect::new(2, 4, 5, 2)),
            "clipped at the top"
        );
        assert_eq!(p.on_screen(Rect::new(2, 0, 5, 4), area, t0), None);
        p.follow(18, 20, t0, Motion::Off);
        assert_eq!(p.offset(t0), 10);
        p.to(0, t0, Motion::Off);
        p.follow(15, 17, t0, Motion::Off);
        assert_eq!(
            p.offset(t0),
            7,
            "focus below the window scrolls it into view"
        );
    }

    #[test]
    fn edges_with_more_beyond_them_fade_without_changing_glyphs() {
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            let t = Theme::new(depth);
            let now = Instant::now();
            let mut p = Page::new(now);
            let area = Rect::new(0, 0, 12, 5);
            p.measure(5, 20, now);
            p.to(5, now, Motion::Off);
            let mut b = Buffer::empty(area);
            p.blit(&mut b, area, &canvas(10, 20), now, &t);
            assert!(line(&b, 0).starts_with("row05"), "{depth:?}");
            assert!(line(&b, 4).starts_with("row09"), "{depth:?}");
            if depth != Depth::True {
                assert!(b[(0, 0)].modifier.contains(Modifier::DIM));
                assert!(!b[(0, 2)].modifier.contains(Modifier::DIM));
            }
        }
    }
}
