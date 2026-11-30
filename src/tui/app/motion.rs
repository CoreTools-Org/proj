use super::settings::Settings;
use crate::tui::{
    anim::{self, FRAME, SLIDE, TRANSITION},
    compose::{self, Dir, Part},
    dither::Blend,
};
use ratatui::{buffer::Buffer, layout::Rect};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Slide(Dir),
    Dissolve,
}

pub struct Transition {
    pub kind: Kind,
    pub start: Instant,
    pub dur: Duration,
    pub from: Buffer,
    // the parts the old frame was made of, as its view reported them
    pub from_parts: Vec<Rect>,
    // worked out on the first frame of the new view
    plan: Option<(Vec<Part>, Blend)>,
}

#[derive(Default)]
pub struct Motion {
    pub trans: Option<Transition>,
}

impl Motion {
    // what a switch looks like under these settings; None jumps straight to the new view
    pub fn kind_for(s: &Settings, dir: Dir, focused: bool) -> Option<Kind> {
        if !s.animated() || !focused {
            return None;
        }
        if s.glides() && !s.depth_is_mono() {
            Some(Kind::Slide(dir))
        } else {
            Some(Kind::Dissolve)
        }
    }

    pub fn begin(&mut self, from: Buffer, kind: Kind, now: Instant) {
        self.begin_with(from, Vec::new(), kind, now);
    }

    pub fn begin_with(&mut self, from: Buffer, from_parts: Vec<Rect>, kind: Kind, now: Instant) {
        let dur = match kind {
            Kind::Slide(_) => SLIDE,
            Kind::Dissolve => TRANSITION,
        };
        self.trans = Some(Transition {
            kind,
            start: now,
            dur,
            from,
            from_parts,
            plan: None,
        });
    }

    pub fn active(&self, now: Instant) -> bool {
        self.trans.as_ref().is_some_and(|t| now < t.start + t.dur)
    }

    // frames keep coming while a transition runs and the terminal is focused; nothing is scheduled otherwise
    pub fn deadline(&self, now: Instant, focused: bool) -> Option<Instant> {
        (focused && self.active(now)).then_some(now + FRAME)
    }

    // composes the transition over `next` in place, finding its parts from the boxes drawn; false once it is over
    pub fn apply(&mut self, next: &mut Buffer, now: Instant) -> bool {
        self.apply_parts(next, &[], now)
    }

    // as `apply`, with the parts the new view reported
    pub fn apply_parts(&mut self, next: &mut Buffer, parts: &[Rect], now: Instant) -> bool {
        let Some(t) = &mut self.trans else {
            return false;
        };
        let p = anim::progress(t.start, now, t.dur);
        if p >= 1.0 || t.from.area != next.area {
            self.trans = None;
            return false;
        }
        let (plan, blend) = t.plan.get_or_insert_with(|| {
            let before = compose::parts(&t.from, &t.from_parts);
            let after = compose::parts(next, parts);
            (compose::plan(&before, &after), Blend::infer(&t.from, next))
        });
        let dir = match t.kind {
            Kind::Slide(d) => Some(d),
            Kind::Dissolve => None,
        };
        compose::enter_parts(&t.from, next, p, dir, plan, *blend);
        true
    }

    pub fn cancel(&mut self) {
        self.trans = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        settings::{Motion as Level, Theme as ThemePref, UiPrefs},
        tui::theme::Depth,
    };
    use ratatui::{layout::Rect, style::Style};

    fn settings(m: Level, depth: Depth) -> Settings {
        Settings::resolve(
            UiPrefs {
                motion: m,
                theme: ThemePref::Dark,
            },
            depth,
            None,
            true,
        )
    }

    fn buf(text: &str) -> Buffer {
        let a = Rect::new(0, 0, 8, 2);
        let mut b = Buffer::empty(a);
        for y in 0..2 {
            b.set_string(0, y, text, Style::new());
        }
        b
    }

    #[test]
    fn motion_levels_pick_the_kind_and_off_or_unfocused_never_animate() {
        let d = Dir::Left;
        assert_eq!(
            Motion::kind_for(&settings(Level::Full, Depth::True), d, true),
            Some(Kind::Slide(d))
        );
        assert_eq!(
            Motion::kind_for(&settings(Level::Reduced, Depth::True), d, true),
            Some(Kind::Dissolve)
        );
        assert_eq!(
            Motion::kind_for(&settings(Level::Full, Depth::Mono), d, true),
            Some(Kind::Dissolve)
        );
        assert_eq!(
            Motion::kind_for(&settings(Level::Off, Depth::True), d, true),
            None
        );
        assert_eq!(
            Motion::kind_for(&settings(Level::Full, Depth::True), d, false),
            None
        );
    }

    #[test]
    fn a_slide_runs_for_240ms_on_the_simulated_clock_then_asks_for_nothing() {
        let t0 = Instant::now();
        let mut m = Motion::default();
        assert_eq!(m.deadline(t0, true), None);
        m.begin(buf("aaaaaaaa"), Kind::Slide(Dir::Left), t0);
        assert_eq!(m.deadline(t0, true), Some(t0 + FRAME));
        assert_eq!(m.deadline(t0, false), None, "unfocused schedules nothing");
        let mut frames = 0;
        let mut now = t0;
        while let Some(next) = m.deadline(now, true) {
            now = next;
            let mut b = buf("bbbbbbbb");
            if m.apply(&mut b, now) {
                frames += 1;
            }
        }
        assert!(
            now >= t0 + SLIDE && now < t0 + SLIDE + FRAME * 2,
            "{:?}",
            now - t0
        );
        assert!((6..=9).contains(&frames), "{frames}");
        let mut b = buf("bbbbbbbb");
        assert!(!m.apply(&mut b, now + SLIDE));
        assert_eq!(b, buf("bbbbbbbb"));
        assert_eq!(m.deadline(now + SLIDE, true), None);
    }

    #[test]
    fn reported_parts_enter_one_after_another_and_a_dissolve_never_moves_them() {
        let t0 = Instant::now();
        let area = Rect::new(0, 0, 40, 2);
        let mut target = Buffer::empty(area);
        target.set_string(0, 0, "a".repeat(20), Style::new());
        target.set_string(20, 1, "b".repeat(20), Style::new());
        let parts = [Rect::new(0, 0, 20, 1), Rect::new(20, 1, 20, 1)];
        let mut m = Motion::default();
        m.begin_with(Buffer::empty(area), Vec::new(), Kind::Dissolve, t0);
        let mut b = target.clone();
        assert!(m.apply_parts(&mut b, &parts, t0 + TRANSITION / 5));
        let shown = |c: &str| {
            (0..40u16)
                .flat_map(|x| (0..2u16).map(move |y| (x, y)))
                .filter(|p| b[*p].symbol() == c)
                .collect::<Vec<_>>()
        };
        assert!(
            shown("a").len() > shown("b").len(),
            "the first part is further along: {} vs {}",
            shown("a").len(),
            shown("b").len()
        );
        assert!(
            shown("a").iter().all(|(_, y)| *y == 0)
                && shown("b").iter().all(|(x, y)| *y == 1 && *x >= 20),
            "a dissolve keeps every cell in place"
        );
        let mut end = target.clone();
        assert!(!m.apply_parts(&mut end, &parts, t0 + TRANSITION));
        assert_eq!(end, target, "the transition ends on the plain frame");
        assert_eq!(m.deadline(t0 + TRANSITION, true), None);
    }

    #[test]
    fn a_slide_moves_new_parts_toward_their_place() {
        let t0 = Instant::now();
        let area = Rect::new(0, 0, 30, 1);
        let mut target = Buffer::empty(area);
        target.set_string(0, 0, "x", Style::new());
        let mut m = Motion::default();
        m.begin_with(Buffer::empty(area), Vec::new(), Kind::Slide(Dir::Left), t0);
        let mut b = target.clone();
        m.apply_parts(&mut b, &[Rect::new(0, 0, 30, 1)], t0 + SLIDE / 10);
        assert_ne!(
            b[(0, 0)].symbol(),
            "x",
            "the part still travels in from the right"
        );
    }

    #[test]
    fn a_dissolve_blends_and_a_changed_size_drops_the_transition() {
        let t0 = Instant::now();
        let mut m = Motion::default();
        m.begin(buf("aaaaaaaa"), Kind::Dissolve, t0);
        let mut b = buf("bbbbbbbb");
        assert!(m.apply(&mut b, t0 + Duration::from_millis(10)));
        let mut other = Buffer::empty(Rect::new(0, 0, 4, 2));
        assert!(!m.apply(&mut other, t0 + Duration::from_millis(20)));
        assert!(m.trans.is_none());
    }
}
