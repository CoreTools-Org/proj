// start-up: the splash, and the loading card every long first fetch shares
use crate::{
    settings::Motion,
    tui::{
        anim::{self, SPIN, SPINNER},
        ds::{appear, mark_only, mark_size, wordmark},
        theme::Theme,
        view::{fmt_bytes, fmt_count},
        widgets::{Fill, bar, card, ellipsize, put, str_width, sweep},
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use std::time::{Duration, Instant};

// the splash never outlives this, whatever is still loading
pub const SPLASH_MAX: Duration = Duration::from_millis(2500);
// the wordmark decodes over this, then the shine takes over
const DECODE: Duration = Duration::from_millis(700);
const MARK_FADE: Duration = Duration::from_millis(500);
const PERIOD: Duration = Duration::from_millis(1800);
const SCRAMBLE_STEP_MS: u128 = 60;
// how far ahead of its reveal a cell starts to flicker, and the shine band's half width, as shares of the art
const LEAD: f32 = 0.3;
const BAND: f32 = 0.18;
const ASCII_SPIN: [&str; 4] = ["|", "/", "-", "\\"];

// how long the splash plays at least
pub const fn intro(motion: Motion) -> Duration {
    match motion {
        Motion::Full => Duration::from_millis(900),
        Motion::Reduced => Duration::from_millis(300),
        Motion::Off => Duration::ZERO,
    }
}

pub struct Splash {
    pub start: Instant,
    pub version: &'static str,
    pub hint: Option<String>,
    pub status: Option<String>,
    pub motion: Motion,
    // picks which look of the wordmark this launch shows
    pub seed: u64,
}

impl Splash {
    pub fn new(start: Instant, hint: Option<String>, motion: Motion, seed: u64) -> Self {
        Self {
            start,
            version: env!("CARGO_PKG_VERSION"),
            hint,
            status: None,
            motion,
            seed,
        }
    }

    pub fn intro_over(&self, now: Instant) -> bool {
        now >= self.start + intro(self.motion)
    }

    // frames while the art moves, then only the spinner; none at all without motion
    pub fn deadline(&self, now: Instant, focused: bool) -> Option<Instant> {
        if !focused {
            return None;
        }
        match self.motion {
            Motion::Off => None,
            Motion::Full => Some(now + anim::FRAME),
            Motion::Reduced if !self.intro_over(now) => Some(now + anim::FRAME),
            Motion::Reduced => Some(anim::next_spin(self.start, now, SPIN)),
        }
    }

    fn fade(&self, now: Instant) -> f32 {
        let dur = match self.motion {
            Motion::Full => MARK_FADE,
            Motion::Reduced => intro(Motion::Reduced),
            Motion::Off => return 1.0,
        };
        anim::ease_out(anim::progress(self.start, now, dur))
    }

    fn spinner(&self, ascii: bool, now: Instant) -> &'static str {
        let i = match self.motion {
            Motion::Off => 0,
            _ => anim::spin_index(self.start, now, SPIN),
        };
        if ascii {
            ASCII_SPIN[i % ASCII_SPIN.len()]
        } else {
            SPINNER[i]
        }
    }

    // the mark beside the tiered wordmark, the pair centred with the version, update hint and status under it
    pub fn draw(&self, buf: &mut Buffer, area: Rect, t: &Theme, now: Instant) {
        let hint = u16::from(self.hint.is_some());
        let Some(art) = wordmark::pick(
            area.width,
            area.height.saturating_sub(hint),
            t.ascii,
            self.seed,
        ) else {
            let y = area.y + area.height / 2;
            centre(buf, area, y, &format!("proj {}", self.version), t.bold);
            return;
        };
        let right = area.right();
        let (bw, bh) = art.band(t.ascii);
        let (ww, wh) = art.size();
        let size = wordmark::mark(art.tier);
        let (mw, mh) = mark_size(size, t.ascii);
        let x0 = area.x + (area.width - bw) / 2;
        let y0 = area.y + (area.height - (bh + 1 + 2 + hint)) / 2;
        let p = self.fade(now);

        let my = y0 + (bh - mh) / 2;
        mark_only(buf, x0, my, right, size, t);
        appear(buf, Rect::new(x0, my, mw, mh), p, self.motion, t);

        let ly = y0 + bh + 1;
        self.lines(buf, area, ly, t, now);
        appear(
            buf,
            Rect::new(area.x, ly, area.width, 2 + hint),
            p,
            self.motion,
            t,
        );

        let look = Look {
            t,
            motion: self.motion,
            elapsed: now.saturating_duration_since(self.start),
            w: ww,
            h: wh,
            glyphs: art.glyphs(),
        };
        let wx = x0 + mw + wordmark::gap(art.tier);
        wordmark::draw(buf, wx, y0 + (bh - wh) / 2, right, art, |x, y, c| {
            look.cell(x, y, c)
        });
    }

    fn lines(&self, buf: &mut Buffer, area: Rect, y: u16, t: &Theme, now: Instant) {
        centre(buf, area, y, &format!("proj {}", self.version), t.dim);
        let mut y = y + 1;
        if let Some(h) = &self.hint {
            centre(buf, area, y, &format!("update available: {h}"), t.warn);
            y += 1;
        }
        let spin = self.spinner(t.ascii, now);
        let what = self.status.as_deref().unwrap_or("starting");
        let x = centre(buf, area, y, &format!("{spin} {what}"), t.dim);
        put(buf, x, y, spin, area.right(), t.accent);
    }
}

// draws `s` centred on the row, clipped to the area, and returns its first column
pub(super) fn centre(buf: &mut Buffer, area: Rect, y: u16, s: &str, st: Style) -> u16 {
    let s = ellipsize(s, usize::from(area.width));
    let x = area.x + area.width.saturating_sub(str_width(&s) as u16) / 2;
    put(buf, x, y, &s, area.right(), st);
    x
}

// what the wordmark looks like at one instant: a pure function of time, so nothing is stored between frames
struct Look<'a> {
    t: &'a Theme,
    motion: Motion,
    elapsed: Duration,
    w: u16,
    h: u16,
    glyphs: Vec<char>,
}

fn hash(x: u16, y: u16, salt: u32) -> u32 {
    let mut h = u32::from(x).wrapping_mul(0x9E37_79B1)
        ^ u32::from(y).wrapping_mul(0x85EB_CA6B)
        ^ salt.wrapping_mul(0xC2B2_AE35);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^ (h >> 12)
}

impl Look<'_> {
    // where the cell lies on the diagonal from the top left to the bottom right, 0 to 1
    fn diag(&self, x: u16, y: u16) -> f32 {
        let span = u32::from(self.w.saturating_sub(1)) + 2 * u32::from(self.h.saturating_sub(1));
        (u32::from(x) + 2 * u32::from(y)) as f32 / span.max(1) as f32
    }

    // the share of the decode at which this cell shows its real glyph
    fn reveal(&self, x: u16, y: u16) -> f32 {
        let jitter = (hash(x, y, 0) % 1000) as f32 / 1000.0;
        self.diag(x, y) * 0.85 + jitter * 0.15
    }

    fn scramble(&self, x: u16, y: u16, fallback: char) -> char {
        let tick = (self.elapsed.as_millis() / SCRAMBLE_STEP_MS) as u32;
        let i = hash(x, y, tick + 1) as usize % self.glyphs.len().max(1);
        self.glyphs.get(i).copied().unwrap_or(fallback)
    }

    fn cell(&self, x: u16, y: u16, ch: char) -> Option<(char, Style)> {
        if self.motion == Motion::Full && self.elapsed < DECODE {
            let p = self.elapsed.as_secs_f32() / DECODE.as_secs_f32();
            let at = self.reveal(x, y);
            if p < at {
                return (p >= at - LEAD).then(|| (self.scramble(x, y, ch), self.t.dim));
            }
        }
        Some((ch, self.style(self.diag(x, y))))
    }

    // a soft band sweeping down the diagonal once the decode is done
    fn shine(&self, d: f32) -> f32 {
        if self.motion != Motion::Full || self.elapsed < DECODE {
            return 0.0;
        }
        let period = PERIOD.as_secs_f32();
        let phase = ((self.elapsed - DECODE).as_secs_f32() % period) / period;
        let pos = phase * (1.0 + 2.0 * BAND) - BAND;
        anim::smooth(1.0 - (d - pos).abs() / BAND)
    }

    fn style(&self, d: f32) -> Style {
        let k = self.shine(d);
        if self.t.mono() {
            return if k > 0.5 { self.t.bold } else { self.t.text };
        }
        let st = self.t.grad(d * 0.5 + k * 0.5);
        if k > 0.5 {
            st.add_modifier(Modifier::BOLD)
        } else {
            st
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Done,
    Active,
    Todo,
    Failed,
}

// the glyph and style of a step in every step list; `spin` is what an active step shows
pub fn step_mark(st: StepState, spin: &'static str, t: &Theme) -> (&'static str, Style) {
    match st {
        StepState::Done => (if t.ascii { "+" } else { "✓" }, t.ok),
        StepState::Active => (spin, t.accent),
        StepState::Todo => (if t.ascii { "o" } else { "○" }, t.faint),
        StepState::Failed => (if t.ascii { "x" } else { "✗" }, t.err),
    }
}

// the spinner frame for `now`: braille, or a plain ascii turn; still on the first frame when `turning` is off
pub fn spin_glyph(ascii: bool, turning: bool, epoch: Instant, now: Instant) -> &'static str {
    let i = if turning {
        anim::spin_index(epoch, now, SPIN)
    } else {
        0
    };
    if ascii {
        ASCII_SPIN[i % ASCII_SPIN.len()]
    } else {
        SPINNER[i]
    }
}

pub struct LoadCard {
    pub title: String,
    pub steps: Vec<(&'static str, StepState)>,
    pub done: u64,
    // 0 while the size of the work is not known: the bar sweeps instead of filling
    pub total: u64,
    pub unit: &'static str,
    pub bytes: u64,
    pub started: Instant,
}

impl LoadCard {
    pub fn new(title: impl Into<String>, started: Instant) -> Self {
        Self {
            title: title.into(),
            steps: Vec::new(),
            done: 0,
            total: 0,
            unit: "items",
            bytes: 0,
            started,
        }
    }

    pub fn ratio(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
        }
    }

    // a spinner turns while a step is active
    pub fn deadline(&self, now: Instant, focused: bool) -> Option<Instant> {
        let busy = self.steps.iter().any(|(_, s)| *s == StepState::Active);
        (focused && busy).then(|| anim::next_spin(self.started, now, SPIN))
    }

    pub fn draw(&self, f: &mut Frame, area: Rect, t: &Theme, now: Instant) {
        if area.width < 24 || area.height < 7 {
            let msg = format!("{}…", self.title);
            let buf = f.buffer_mut();
            let x = area.x + area.width.saturating_sub(str_width(&msg) as u16) / 2;
            put(
                buf,
                x,
                area.y + area.height / 2,
                &ellipsize(&msg, usize::from(area.width)),
                area.right(),
                t.dim,
            );
            return;
        }
        let w = area.width.saturating_sub(4).min(58);
        let inner = card(f, area, w, 8, &self.title, t);
        let buf = f.buffer_mut();
        let spin = SPINNER[anim::spin_index(self.started, now, SPIN)];
        let mut x = inner.x;
        for (i, (name, st)) in self.steps.iter().enumerate() {
            let (glyph, style) = step_mark(*st, spin, t);
            if i > 0 {
                x += 3;
            }
            x = put(buf, x, inner.y, glyph, inner.right(), style);
            x = put(buf, x, inner.y, " ", inner.right(), Style::new());
            let ns = if *st == StepState::Todo {
                t.dim
            } else {
                t.text
            };
            x = put(buf, x, inner.y, name, inner.right(), ns);
        }
        let bar_y = inner.y + 2;
        let pct = if self.total > 0 {
            format!("{:>3.0}%", self.ratio() * 100.0)
        } else {
            "    ".to_owned()
        };
        let bw = inner.width.saturating_sub(6);
        let track = Rect::new(inner.x, bar_y, bw, 1);
        if self.total > 0 {
            bar(buf, track, self.ratio(), t, &Fill::Gradient);
        } else {
            let phase = now.saturating_duration_since(self.started).as_secs_f32() / 1.8;
            sweep(buf, track, phase, t);
        }
        put(buf, inner.x + bw + 2, bar_y, &pct, inner.right(), t.text);
        let secs = now.saturating_duration_since(self.started).as_secs_f32();
        let count = if self.total > 0 {
            format!(
                "{} of {} {}",
                fmt_count(self.done),
                fmt_count(self.total),
                self.unit
            )
        } else {
            format!("{} {}", fmt_count(self.done), self.unit)
        };
        let mut line = count;
        if self.bytes > 0 {
            line.push_str(&format!(" · {}", fmt_bytes(self.bytes)));
        }
        line.push_str(&format!(" · {secs:.1} s"));
        put(
            buf,
            inner.x,
            bar_y + 1,
            &ellipsize(&line, usize::from(inner.width)),
            inner.right(),
            t.dim,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::{Terminal, backend::TestBackend};

    fn rows(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn paint(s: &Splash, w: u16, h: u16, t: &Theme, now: Instant) -> Vec<String> {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
        s.draw(&mut buf, Rect::new(0, 0, w, h), t, now);
        rows(&buf)
    }

    // every row of the art sits in a screen row, one under the other, with the same cells between
    fn has_art(screen: &[String], art: &[&str]) -> bool {
        let Some(first) = screen.iter().position(|r| r.contains(art[0])) else {
            return false;
        };
        art.iter()
            .enumerate()
            .all(|(i, row)| screen.get(first + i).is_some_and(|r| r.contains(row)))
    }

    #[test]
    fn the_splash_shows_the_mark_wordmark_version_hint_and_status_once_decoded() {
        let t0 = Instant::now();
        let mut s = Splash::new(t0, Some("0.9.0 (proj update)".into()), Motion::Full, 0);
        let t = Theme::new(Depth::Mono);
        let at = t0 + intro(Motion::Full);
        let screen = paint(&s, 120, 40, &t, at);
        let text = screen.join("\n");
        assert!(
            text.contains(&format!("proj {}", env!("CARGO_PKG_VERSION"))),
            "{text}"
        );
        assert!(
            text.contains("update available: 0.9.0 (proj update)"),
            "{text}"
        );
        assert!(text.contains("starting"), "{text}");
        assert!(has_art(
            &screen,
            wordmark::Art::new(wordmark::Tier::Xl, false, 0).rows
        ));
        assert!(text.contains('█') && text.contains('┌'), "the mark: {text}");
        s.status = Some("loading overview".into());
        let text = paint(&s, 120, 40, &t, at).join("\n");
        assert!(text.contains("loading overview"), "{text}");
        assert!(!text.contains("starting"));
    }

    #[test]
    fn each_launch_seed_shows_its_own_orientation_of_the_large_art() {
        let t0 = Instant::now();
        let t = Theme::new(Depth::True);
        let looks = wordmark::variants(wordmark::Tier::Xl, false);
        for (seed, art) in looks.iter().enumerate() {
            let s = Splash::new(t0, None, Motion::Off, seed as u64);
            let screen = paint(&s, 120, 40, &t, t0);
            assert!(has_art(&screen, art), "seed {seed}");
            for other in looks.iter().filter(|o| *o != art) {
                assert!(!has_art(&screen, other), "seed {seed} drew another look");
            }
        }
    }

    #[test]
    fn the_wordmark_decodes_from_scrambled_glyphs_into_the_exact_art() {
        let t0 = Instant::now();
        let s = Splash::new(t0, None, Motion::Full, 0);
        let t = Theme::new(Depth::True);
        let art = wordmark::Art::new(wordmark::Tier::Xl, false, 0).rows;
        let early = paint(&s, 120, 40, &t, t0 + Duration::from_millis(200));
        assert!(!has_art(&early, art), "mid-decode is not the art yet");
        assert!(
            early.iter().any(|r| r.contains(['/', '\\', ':', '_', '|'])),
            "scrambled glyphs are already showing: {early:?}"
        );
        let done = paint(&s, 120, 40, &t, t0 + DECODE);
        assert!(has_art(&done, art), "{done:?}");
        let later = paint(&s, 120, 40, &t, t0 + DECODE + Duration::from_millis(777));
        assert!(has_art(&later, art), "the shine never changes a glyph");
    }

    #[test]
    fn motion_off_draws_the_final_frame_at_once_and_reduced_never_scrambles() {
        let t0 = Instant::now();
        let t = Theme::new(Depth::True);
        let art = wordmark::Art::new(wordmark::Tier::Xl, false, 0).rows;
        for motion in [Motion::Off, Motion::Reduced] {
            let s = Splash::new(t0, None, motion, 0);
            assert!(has_art(&paint(&s, 120, 40, &t, t0), art), "{motion:?}");
        }
        assert_eq!(intro(Motion::Off), Duration::ZERO);
        assert!(intro(Motion::Reduced) < intro(Motion::Full));
    }

    #[test]
    fn the_ascii_splash_draws_only_ascii_down_to_the_plain_word() {
        let t0 = Instant::now();
        let t = Theme::new(Depth::True).with_ascii(true);
        let s = Splash::new(t0, None, Motion::Full, 0);
        for (w, h) in [(120, 40), (60, 16), (30, 9), (12, 7)] {
            for ms in [0, 300, 900, 1500] {
                let screen = paint(&s, w, h, &t, t0 + Duration::from_millis(ms));
                assert!(
                    screen.iter().all(|r| r.is_ascii()),
                    "{w}x{h} at {ms} ms: {screen:?}"
                );
            }
        }
        let small = paint(&s, 30, 9, &t, t0 + intro(Motion::Full)).join("\n");
        assert!(small.contains("proj"), "{small}");
    }

    #[test]
    fn the_splash_asks_for_frames_only_while_something_moves_and_focused() {
        let t0 = Instant::now();
        let full = Splash::new(t0, None, Motion::Full, 0);
        assert_eq!(full.deadline(t0, true), Some(t0 + anim::FRAME));
        assert!(full.deadline(t0, false).is_none());
        let shine = t0 + DECODE + Duration::from_millis(100);
        assert!(
            full.deadline(shine, true).is_some(),
            "the shine keeps moving"
        );
        let off = Splash::new(t0, None, Motion::Off, 0);
        assert!(off.deadline(t0, true).is_none());
        let reduced = Splash::new(t0, None, Motion::Reduced, 0);
        assert_eq!(reduced.deadline(t0, true), Some(t0 + anim::FRAME));
        let after = t0 + intro(Motion::Reduced);
        assert_eq!(
            reduced.deadline(after, true),
            Some(anim::next_spin(t0, after, SPIN)),
            "only the spinner turns"
        );
        assert!(reduced.deadline(after, false).is_none());
    }

    #[test]
    fn the_intro_ends_on_its_own_clock_and_the_splash_has_a_hard_cap() {
        let t0 = Instant::now();
        let s = Splash::new(t0, None, Motion::Full, 0);
        assert!(!s.intro_over(t0 + Duration::from_millis(899)));
        assert!(s.intro_over(t0 + Duration::from_millis(900)));
        assert!(Splash::new(t0, None, Motion::Off, 0).intro_over(t0));
        assert!(SPLASH_MAX > intro(Motion::Full));
    }

    #[test]
    fn the_shine_sweeps_after_the_decode_and_only_with_full_motion() {
        let t = Theme::new(Depth::True);
        let look = |motion, ms| Look {
            t: &t,
            motion,
            elapsed: Duration::from_millis(ms),
            w: 55,
            h: 11,
            glyphs: Vec::new(),
        };
        let lit = |l: &Look| {
            (0..=20)
                .map(|i| l.shine(i as f32 / 20.0))
                .collect::<Vec<_>>()
        };
        assert!(lit(&look(Motion::Full, 100)).iter().all(|k| *k == 0.0));
        let mid = lit(&look(Motion::Full, 700 + 900));
        assert!(
            mid.iter().any(|k| *k > 0.5) && mid.contains(&0.0),
            "{mid:?}"
        );
        let a = lit(&look(Motion::Full, 700 + 300));
        let b = lit(&look(Motion::Full, 700 + 1100));
        assert_ne!(a, b, "the band moves");
        assert!(lit(&look(Motion::Reduced, 2000)).iter().all(|k| *k == 0.0));
        assert!(lit(&look(Motion::Off, 2000)).iter().all(|k| *k == 0.0));
    }

    #[test]
    fn a_tiny_terminal_gets_a_one_line_splash() {
        let t0 = Instant::now();
        let s = Splash::new(t0, None, Motion::Full, 0);
        let screen = paint(&s, 20, 5, &Theme::new(Depth::Mono), t0);
        assert!(screen.iter().any(|r| r.contains("proj ")));
    }

    #[test]
    fn a_smaller_terminal_gets_a_smaller_wordmark_that_still_fits() {
        let t0 = Instant::now();
        let s = Splash::new(t0, Some("2.0.0".into()), Motion::Off, 0);
        let t = Theme::new(Depth::Mono);
        for (w, h, tier) in [
            (120, 40, wordmark::Tier::Xl),
            (60, 15, wordmark::Tier::L),
            (30, 9, wordmark::Tier::M),
            (14, 8, wordmark::Tier::S),
        ] {
            let screen = paint(&s, w, h, &t, t0);
            assert!(
                has_art(&screen, wordmark::Art::new(tier, false, 0).rows),
                "{w}x{h} {tier:?}: {screen:?}"
            );
            assert!(screen.iter().any(|r| r.contains("update")), "{w}x{h}");
        }
    }

    fn card_text(c: &LoadCard, w: u16, h: u16, now: Instant) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| c.draw(f, f.area(), &Theme::new(Depth::Mono), now))
            .unwrap();
        rows(term.backend().buffer())
    }

    #[test]
    fn the_load_card_shows_steps_a_real_percentage_and_counts() {
        let t0 = Instant::now();
        let mut c = LoadCard::new("Loading myapp", t0);
        c.steps = vec![
            ("account", StepState::Done),
            ("projects", StepState::Done),
            ("sessions", StepState::Active),
        ];
        c.done = 3;
        c.total = 5;
        c.unit = "requests";
        c.bytes = 1_258_291;
        let text = card_text(&c, 80, 24, t0 + Duration::from_millis(400)).join("\n");
        assert!(text.contains("Loading myapp"), "{text}");
        assert!(
            text.contains("✓ account") && text.contains("✓ projects"),
            "{text}"
        );
        assert!(text.contains("60%"), "{text}");
        assert!(text.contains("3 of 5 requests · 1.2 MiB · 0.4 s"), "{text}");
    }

    #[test]
    fn an_unknown_total_sweeps_and_counts_without_a_percentage() {
        let t0 = Instant::now();
        let mut c = LoadCard::new("Indexing", t0);
        c.steps = vec![("indexing", StepState::Active)];
        c.done = 1204;
        c.unit = "files";
        let text = card_text(&c, 80, 24, t0 + Duration::from_millis(100)).join("\n");
        assert!(text.contains("1,204 files"), "{text}");
        assert!(!text.contains('%'));
        assert_eq!(c.ratio(), 0.0);
    }

    #[test]
    fn the_spinner_deadline_exists_only_for_an_active_step_while_focused() {
        let t0 = Instant::now();
        let mut c = LoadCard::new("x", t0);
        assert_eq!(c.deadline(t0, true), None);
        c.steps = vec![("a", StepState::Active)];
        assert_eq!(c.deadline(t0, true), Some(t0 + SPIN));
        assert_eq!(c.deadline(t0, false), None);
        c.steps = vec![("a", StepState::Done)];
        assert_eq!(c.deadline(t0, true), None);
    }

    #[test]
    fn a_card_below_the_size_floor_degrades_to_a_line() {
        let c = LoadCard::new("Loading", Instant::now());
        let text = card_text(&c, 20, 5, Instant::now()).join("\n");
        assert!(text.contains("Loading…"), "{text}");
    }
}
