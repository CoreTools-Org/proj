// start-up: the splash, and the loading card every long first fetch shares
use crate::{
    settings::Motion,
    tui::{
        anim::{self, SPIN, SPINNER},
        ds::{LogoSize, appear, logo, logo_size},
        theme::Theme,
        view::{fmt_bytes, fmt_count},
        widgets::{Fill, bar, card, ellipsize, put, str_width, sweep},
    },
};
use ratatui::{Frame, buffer::Buffer, layout::Rect, style::Style};
use std::time::{Duration, Instant};

// the splash never outlives this, whatever is still loading
pub const SPLASH_MAX: Duration = Duration::from_millis(600);
// a target that is ready sooner than this never shows the splash
pub const SPLASH_AFTER: Duration = Duration::from_millis(150);
const SHINE: Duration = Duration::from_millis(520);

pub struct Splash {
    pub start: Instant,
    pub version: &'static str,
    pub hint: Option<String>,
}

impl Splash {
    pub fn new(start: Instant, hint: Option<String>) -> Self {
        Self {
            start,
            version: env!("CARGO_PKG_VERSION"),
            hint,
        }
    }

    pub fn over(&self, now: Instant) -> bool {
        now >= self.start + SPLASH_MAX
    }

    // frames while the shine sweeps, then nothing
    pub fn deadline(&self, now: Instant, focused: bool) -> Option<Instant> {
        (focused && now < self.start + SHINE).then_some(now + anim::FRAME)
    }

    // the large logo fades in over the first half second, the version and any update hint centred under it
    pub fn draw(&self, buf: &mut Buffer, area: Rect, t: &Theme, now: Instant) {
        let r = area.right();
        let ver = format!("proj {}", self.version);
        let (lw, lh) = logo_size(LogoSize::Large, t.ascii);
        let lines = 2 + u16::from(self.hint.is_some());
        let fits = area.width >= lw + 4 && area.height >= lh + 1 + lines;
        let hint_line = self.hint.as_ref().map(|h| format!("update available: {h}"));
        if !fits {
            let y = area.y + area.height / 2;
            let x = area.x + area.width.saturating_sub(str_width(&ver) as u16) / 2;
            put(
                buf,
                x,
                y,
                &ellipsize(&ver, usize::from(area.width)),
                r,
                t.bold,
            );
            return;
        }
        let total = lh + 1 + lines;
        let y0 = area.y + area.height.saturating_sub(total) / 2;
        let x0 = area.x + (area.width - lw) / 2;
        logo(buf, x0, y0, r, LogoSize::Large, t);
        let p = anim::ease_out(anim::progress(self.start, now, SHINE));
        appear(buf, Rect::new(x0, y0, lw, lh), p, Motion::Reduced, t);
        let centre = |buf: &mut Buffer, y: u16, s: &str, st: Style| {
            let s = ellipsize(s, usize::from(area.width));
            let x = area.x + area.width.saturating_sub(str_width(&s) as u16) / 2;
            put(buf, x, y, &s, r, st);
        };
        centre(buf, y0 + lh + 1, &ver, t.dim);
        if let Some(h) = hint_line {
            centre(buf, y0 + lh + 2, &h, t.warn);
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
            let (glyph, style) = match st {
                StepState::Done => ("✓", t.ok),
                StepState::Active => (spin, t.accent),
                StepState::Todo => ("○", t.faint),
                StepState::Failed => ("✗", t.err),
            };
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

    #[test]
    fn the_splash_shows_the_wordmark_version_and_update_hint_and_ends_by_itself() {
        let t0 = Instant::now();
        let s = Splash::new(t0, Some("0.9.0 (proj update)".into()));
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));
        s.draw(
            &mut buf,
            Rect::new(0, 0, 80, 24),
            &Theme::new(Depth::Mono),
            t0 + Duration::from_millis(200),
        );
        let text = rows(&buf).join("\n");
        assert!(
            text.contains(&format!("proj {}", env!("CARGO_PKG_VERSION"))),
            "{text}"
        );
        assert!(
            text.contains("update available: 0.9.0 (proj update)"),
            "{text}"
        );
        assert!(text.contains('█') || text.contains('▀'), "big letters");
        assert!(!s.over(t0 + Duration::from_millis(599)));
        assert!(s.over(t0 + SPLASH_MAX));
    }

    #[test]
    fn the_splash_asks_for_frames_only_while_the_shine_runs_and_focused() {
        let t0 = Instant::now();
        let s = Splash::new(t0, None);
        assert!(s.deadline(t0, true).is_some());
        assert!(s.deadline(t0, false).is_none());
        assert!(s.deadline(t0 + SHINE, true).is_none());
    }

    #[test]
    fn a_tiny_terminal_gets_a_one_line_splash() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 5));
        Splash::new(Instant::now(), None).draw(
            &mut buf,
            Rect::new(0, 0, 20, 5),
            &Theme::new(Depth::Mono),
            Instant::now(),
        );
        assert!(rows(&buf).iter().any(|r| r.contains("proj ")));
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
