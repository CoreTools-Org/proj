// nothing here asks for a frame once settled
use crate::{
    settings::Motion,
    tui::{
        anim::{ease_out, progress},
        dither::{Blend, mix_cell},
        theme::Theme,
    },
};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
};
use std::time::{Duration, Instant};

pub const STAGGER: Duration = Duration::from_millis(45);
pub const ENTER: Duration = Duration::from_millis(360);
pub const RISE: f32 = 1.0;

#[derive(Clone, Copy, Debug, Default)]
pub struct Enter {
    start: Option<Instant>,
}

impl Enter {
    // starts once; later calls keep the first start so a refresh does not replay the entrance
    pub fn begin(&mut self, now: Instant) {
        self.start.get_or_insert(now);
    }

    pub fn restart(&mut self, now: Instant) {
        self.start = Some(now);
    }

    pub fn started(&self) -> bool {
        self.start.is_some()
    }

    pub fn at(&self, i: usize, now: Instant, motion: Motion) -> f32 {
        let Some(s) = self.start else { return 1.0 };
        if motion == Motion::Off {
            return 1.0;
        }
        ease_out(progress(s + STAGGER * i as u32, now, ENTER))
    }

    pub fn moving(&self, n: usize, now: Instant, motion: Motion) -> bool {
        match self.start {
            Some(s) if motion != Motion::Off && n > 0 => now < s + STAGGER * (n as u32 - 1) + ENTER,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Reveal {
    start: Option<Instant>,
    dur: Duration,
}

impl Reveal {
    pub fn new(dur: Duration) -> Self {
        Self { start: None, dur }
    }

    pub fn begin(&mut self, now: Instant) {
        self.start = Some(now);
    }

    // a draw-in is movement, so only full motion runs it
    pub fn at(&self, now: Instant, motion: Motion) -> f32 {
        match self.start {
            Some(s) if motion == Motion::Full => ease_out(progress(s, now, self.dur)),
            _ => 1.0,
        }
    }

    pub fn moving(&self, now: Instant, motion: Motion) -> bool {
        matches!(self.start, Some(s) if motion == Motion::Full && now < s + self.dur)
    }
}

pub fn appear(buf: &mut Buffer, r: Rect, p: f32, motion: Motion, t: &Theme) {
    let r = r.intersection(buf.area);
    if p >= 1.0 || r.area() == 0 {
        return;
    }
    let mode = Blend::for_theme(t);
    let lift = if motion == Motion::Full {
        ((1.0 - p) * RISE).round() as u16
    } else {
        0
    };
    let mut drawn = Vec::with_capacity(usize::from(r.width) * usize::from(r.height));
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            drawn.push(buf[(x, y)].clone());
        }
    }
    let blank = Cell::default();
    let w = usize::from(r.width);
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            let src = y
                .checked_sub(lift)
                .filter(|sy| *sy >= r.y)
                .map(|sy| &drawn[usize::from(sy - r.y) * w + usize::from(x - r.x)]);
            let target = src.unwrap_or(&blank);
            let mut c = Cell::default();
            mix_cell(&mut c, &blank, target, p, x - r.x, y - r.y, mode);
            buf[(x, y)] = c;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::style::Style;

    #[test]
    fn components_start_on_a_stagger_and_all_settle() {
        let t0 = Instant::now();
        let mut e = Enter::default();
        assert_eq!(
            e.at(3, t0, Motion::Full),
            1.0,
            "nothing to enter before it starts"
        );
        e.begin(t0);
        assert_eq!(e.at(0, t0, Motion::Full), 0.0);
        let mid = t0 + STAGGER * 2;
        assert!(e.at(0, mid, Motion::Full) > e.at(1, mid, Motion::Full));
        assert!(e.at(1, mid, Motion::Full) > e.at(2, mid, Motion::Full));
        assert_eq!(
            e.at(2, mid, Motion::Full),
            0.0,
            "the third starts at its own time"
        );
        let end = t0 + STAGGER * 5 + ENTER;
        assert!(e.moving(6, t0 + STAGGER * 5, Motion::Full));
        assert!(!e.moving(6, end, Motion::Full));
        assert!((0..6).all(|i| e.at(i, end, Motion::Full) == 1.0));
        e.begin(end);
        assert_eq!(
            e.at(0, end, Motion::Full),
            1.0,
            "a second begin keeps the first start"
        );
        assert!(!e.moving(6, t0, Motion::Off), "off never moves");
        assert_eq!(e.at(5, t0, Motion::Off), 1.0);
    }

    #[test]
    fn appear_fades_and_rises_only_at_full_motion() {
        let t = Theme::new(Depth::Mono);
        let r = Rect::new(0, 0, 6, 3);
        let mut base = Buffer::empty(r);
        base.set_string(0, 0, "abcdef", Style::new());
        let mut full = base.clone();
        appear(&mut full, r, 0.0, Motion::Full, &t);
        assert!(
            (0..6).all(|x| full[(x, 0)].symbol() == " "),
            "nothing shows at the start"
        );
        let mut risen = base.clone();
        appear(&mut risen, r, 0.4, Motion::Reduced, &t);
        assert!(
            (0..6).all(|x| risen[(x, 1)].symbol() == " "),
            "reduced motion never moves rows"
        );
        let mut done = base.clone();
        appear(&mut done, r, 1.0, Motion::Full, &t);
        assert_eq!(done, base);
    }

    #[test]
    fn a_reveal_runs_once_and_is_instant_with_motion_off() {
        let t0 = Instant::now();
        let mut r = Reveal::new(Duration::from_millis(500));
        assert_eq!(r.at(t0, Motion::Full), 1.0);
        r.begin(t0);
        assert!(r.at(t0 + Duration::from_millis(100), Motion::Full) < 1.0);
        assert!(r.moving(t0, Motion::Full) && !r.moving(t0 + Duration::from_secs(1), Motion::Full));
        assert_eq!(r.at(t0, Motion::Off), 1.0);
        assert_eq!(
            r.at(t0, Motion::Reduced),
            1.0,
            "reduced motion lands at once"
        );
        assert!(!r.moving(t0, Motion::Reduced));
    }
}
