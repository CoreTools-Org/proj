// `top` is where the window is going, `top_at` where it is drawn this frame
use crate::{
    settings::Motion,
    tui::anim::{GLIDE, Glide},
};
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct ListNav {
    pub sel: usize,
    pub top: usize,
    bar: Glide,
    scroll: Glide,
    // identifies the selected row across refreshes, so new data never moves the highlight
    key: Option<String>,
}

impl ListNav {
    pub fn new(now: Instant) -> Self {
        Self {
            sel: 0,
            top: 0,
            bar: Glide::new(0.0, now),
            scroll: Glide::new(0.0, now),
            key: None,
        }
    }

    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    fn fit(&mut self, h: usize) {
        if h == 0 {
            return;
        }
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + h {
            self.top = self.sel + 1 - h;
        }
    }

    // a long jump takes a little longer, so pages read as movement rather than a cut
    fn glide_window(&mut self, now: Instant, motion: Motion) {
        let from = self.scroll.target();
        let rows = (self.top as f32 - from).abs();
        let dur = GLIDE.mul_f32((1.0 + rows.sqrt() * 0.5).min(3.0));
        self.scroll.set_for(self.top as f32, now, dur, motion);
    }

    pub fn set(&mut self, to: usize, len: usize, h: usize, now: Instant, motion: Motion) {
        self.sel = to.min(len.saturating_sub(1));
        self.fit(h);
        self.bar.set_for(self.sel as f32, now, GLIDE, motion);
        self.glide_window(now, motion);
    }

    pub fn step(&mut self, d: isize, len: usize, h: usize, now: Instant, motion: Motion) {
        let to = (self.sel as isize + d).clamp(0, len.saturating_sub(1) as isize) as usize;
        self.set(to, len, h, now, motion);
    }

    pub fn page(&mut self, down: bool, len: usize, h: usize, now: Instant, motion: Motion) {
        let by = h.saturating_sub(1).max(1) as isize;
        self.step(if down { by } else { -by }, len, h, now, motion);
    }

    // moves the window without moving the selection past it, the way a wheel scrolls a list
    pub fn scroll(&mut self, d: isize, len: usize, h: usize, now: Instant, motion: Motion) {
        let max = len.saturating_sub(h.max(1));
        self.top = (self.top as isize + d).clamp(0, max as isize) as usize;
        if h > 0 {
            let lo = self.top;
            let hi = (self.top + h).min(len).saturating_sub(1);
            let sel = self.sel.clamp(lo, hi.max(lo));
            if sel != self.sel {
                self.sel = sel.min(len.saturating_sub(1));
                self.bar.set_for(self.sel as f32, now, GLIDE, motion);
            }
        }
        self.glide_window(now, motion);
    }

    // after the room for rows changed (a resize): the window stays inside the list and keeps the selection in view
    pub fn refit(&mut self, len: usize, h: usize, now: Instant, motion: Motion) {
        if h == 0 {
            return;
        }
        let before = self.top;
        self.top = self.top.min(len.saturating_sub(h));
        self.fit(h);
        if self.top != before {
            self.glide_window(now, motion);
        }
    }

    // after the rows changed: stay on the row with the remembered key, else keep the index in range
    pub fn restore(&mut self, keys: &[String], h: usize, now: Instant, motion: Motion) {
        let at = self
            .key
            .as_ref()
            .and_then(|k| keys.iter().position(|x| x == k));
        let to = at.unwrap_or(self.sel).min(keys.len().saturating_sub(1));
        self.sel = to;
        self.key = keys.get(to).cloned();
        self.fit(h);
        self.bar.set_for(to as f32, now, GLIDE, motion);
        self.glide_window(now, motion);
    }

    // call after a selection change so the key follows the row
    pub fn remember(&mut self, keys: &[String]) {
        self.key = keys.get(self.sel).cloned();
    }

    pub fn bar(&self, now: Instant) -> f32 {
        self.bar.value(now)
    }

    // the eased window position, in rows; the fraction is how far the next row has slid in
    pub fn offset(&self, now: Instant) -> f32 {
        self.scroll.value(now).max(0.0)
    }

    // the first row drawn this frame
    pub fn top_at(&self, now: Instant) -> usize {
        self.offset(now).round() as usize
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.bar.moving(now) || self.scroll.moving(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn stepping_clamps_and_scrolls_the_window() {
        let t = Instant::now();
        let mut n = ListNav::new(t);
        n.step(-1, 10, 4, t, Motion::Full);
        assert_eq!((n.sel, n.top), (0, 0));
        for _ in 0..6 {
            n.step(1, 10, 4, t, Motion::Full);
        }
        assert_eq!((n.sel, n.top), (6, 3));
        n.page(true, 10, 4, t, Motion::Full);
        assert_eq!(n.sel, 9);
        n.step(5, 10, 4, t, Motion::Full);
        assert_eq!(n.sel, 9);
    }

    #[test]
    fn the_selection_follows_its_row_when_the_list_changes() {
        let t = Instant::now();
        let mut n = ListNav::new(t);
        let a = keys(&["a", "b", "c"]);
        n.set(1, 3, 5, t, Motion::Off);
        n.remember(&a);
        n.restore(&keys(&["new", "a", "b", "c"]), 5, t, Motion::Off);
        assert_eq!(n.sel, 2, "b moved down one row and the bar went with it");
        n.restore(&keys(&["a", "c"]), 5, t, Motion::Off);
        assert_eq!(n.sel, 1, "a removed row falls back to its index, clamped");
        n.restore(&keys(&[]), 5, t, Motion::Off);
        assert_eq!(n.sel, 0);
    }

    #[test]
    fn the_bar_glides_at_full_motion_and_jumps_otherwise() {
        let t = Instant::now();
        let mut n = ListNav::new(t);
        n.set(4, 10, 8, t, Motion::Full);
        let mid = n.bar(t + Duration::from_millis(40));
        assert!(mid > 0.0 && mid < 4.0, "{mid}");
        assert!(n.moving(t + Duration::from_millis(40)));
        assert_eq!(n.bar(t + GLIDE * 2), 4.0);
        let mut j = ListNav::new(t);
        j.set(4, 10, 8, t, Motion::Reduced);
        assert_eq!(j.bar(t), 4.0);
        assert!(!j.moving(t));
    }

    #[test]
    fn the_window_glides_through_the_rows_between_and_lands_on_top() {
        let t = Instant::now();
        let mut n = ListNav::new(t);
        n.set(39, 40, 10, t, Motion::Full);
        assert_eq!(n.top, 30);
        assert_eq!(n.top_at(t), 0, "the window starts where it was");
        let mid = n.offset(t + GLIDE);
        assert!(mid > 0.0 && mid < 30.0, "{mid}");
        assert!(n.moving(t + GLIDE));
        assert_eq!(n.top_at(t + GLIDE * 4), 30);
        assert!(!n.moving(t + GLIDE * 4));
        let mut off = ListNav::new(t);
        off.set(39, 40, 10, t, Motion::Off);
        assert_eq!(off.top_at(t), 30, "no motion lands at once");
    }

    #[test]
    fn a_resize_keeps_the_selection_in_view_and_the_window_inside_the_list() {
        let t = Instant::now();
        let mut n = ListNav::new(t);
        n.set(15, 20, 16, t, Motion::Off);
        assert_eq!((n.sel, n.top), (15, 0));
        n.refit(20, 6, t, Motion::Off);
        assert_eq!(
            (n.sel, n.top),
            (15, 10),
            "a shorter window follows the selection"
        );
        n.refit(20, 30, t, Motion::Off);
        assert_eq!(n.top, 0, "a taller one shows the list from its start");
        n.refit(20, 0, t, Motion::Off);
        assert_eq!(n.top, 0, "no room leaves the window alone");
        assert_eq!(n.top_at(t), 0);
    }

    #[test]
    fn a_wheel_scroll_moves_the_window_and_keeps_the_selection_inside_it() {
        let t = Instant::now();
        let mut n = ListNav::new(t);
        n.scroll(5, 20, 4, t, Motion::Off);
        assert_eq!((n.top, n.sel), (5, 5));
        n.scroll(100, 20, 4, t, Motion::Off);
        assert_eq!((n.top, n.sel), (16, 16), "never past the last full window");
        n.set(18, 20, 4, t, Motion::Off);
        n.scroll(-3, 20, 4, t, Motion::Off);
        assert_eq!((n.top, n.sel), (13, 16));
    }
}
