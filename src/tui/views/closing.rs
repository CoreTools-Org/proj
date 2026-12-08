// the closing screen: the mark and small wordmark over a card that lists the cleanup steps as they run
use super::boot::{StepState, centre, spin_glyph, step_mark};
use crate::{
    settings::Motion,
    tui::{
        ds::{appear, mark_only, mark_size, wordmark},
        theme::Theme,
        widgets::{card, ellipsize, put, put_right, str_width},
    },
};
use ratatui::{Frame, layout::Rect, style::Style};
use std::time::Instant;

const CARD_W: u16 = 52;
const MIN_W: u16 = 24;
// the card's rows besides the steps: two borders, a blank row and the summary
const CHROME_ROWS: u16 = 4;

pub struct Line {
    pub name: &'static str,
    pub state: StepState,
    pub note: String,
}

pub struct Screen<'a> {
    pub title: &'a str,
    pub lines: &'a [Line],
    pub summary: &'a str,
    // 1 shows everything; below it the screen dissolves into the background
    pub fade: f32,
    pub motion: Motion,
    pub started: Instant,
    // the launch's wordmark look, so closing matches the splash
    pub seed: u64,
}

pub fn card_rows(steps: usize) -> u16 {
    steps.max(1) as u16 + CHROME_ROWS
}

pub fn draw(f: &mut Frame, area: Rect, s: &Screen, t: &Theme, now: Instant) {
    let card_h = card_rows(s.lines.len());
    if area.width < MIN_W || area.height < card_h {
        let msg = format!("{}…", s.title);
        let buf = f.buffer_mut();
        centre(buf, area, area.y + area.height / 2, &msg, t.dim);
        fade_out(f, area, s, t);
        return;
    }
    let art = wordmark::Art::new(wordmark::Tier::S, t.ascii, s.seed);
    let (bw, bh) = art.band(t.ascii);
    let band = bw <= area.width && bh + 1 + card_h <= area.height;
    let block_h = card_h + if band { bh + 1 } else { 0 };
    let top = area.y + (area.height - block_h) / 2;
    let mut card_y = top;
    if band {
        draw_band(f, Rect::new(area.x, top, area.width, bh), art, t);
        card_y = top + bh + 1;
    }
    let w = area.width.saturating_sub(4).min(CARD_W);
    let inner = card(
        f,
        Rect::new(area.x, card_y, area.width, card_h),
        w,
        card_h,
        s.title,
        t,
    );
    let buf = f.buffer_mut();
    let turning = s.motion != Motion::Off;
    for (i, l) in s.lines.iter().enumerate() {
        let y = inner.y + i as u16;
        let spin = spin_glyph(t.ascii, turning, s.started, now);
        let (glyph, style) = step_mark(l.state, spin, t);
        let x = put(buf, inner.x, y, glyph, inner.right(), style);
        let x = put(buf, x, y, " ", inner.right(), Style::new());
        let name_style = if l.state == StepState::Todo {
            t.dim
        } else {
            t.text
        };
        let room = usize::from(inner.right().saturating_sub(x));
        let note_w = str_width(&l.note);
        let keep_note = note_w > 0 && room > note_w + 8;
        let beside = if keep_note { note_w + 1 } else { 0 };
        let name = ellipsize(l.name, room.saturating_sub(beside));
        put(buf, x, y, &name, inner.right(), name_style);
        if keep_note {
            let note_style = if l.state == StepState::Failed {
                t.err
            } else {
                t.dim
            };
            let rest = Rect::new(x, y, inner.right() - x, 1);
            put_right(buf, rest, y, &l.note, note_style);
        }
    }
    let sum_y = inner.y + s.lines.len().max(1) as u16 + 1;
    let line = ellipsize(s.summary, usize::from(inner.width));
    put(buf, inner.x, sum_y, &line, inner.right(), t.dim);
    fade_out(f, area, s, t);
}

fn fade_out(f: &mut Frame, area: Rect, s: &Screen, t: &Theme) {
    if s.fade < 1.0 {
        appear(f.buffer_mut(), area, s.fade, s.motion, t);
    }
}

// the mark beside the small wordmark, centred on the rows given
fn draw_band(f: &mut Frame, at: Rect, art: wordmark::Art, t: &Theme) {
    let (bw, bh) = art.band(t.ascii);
    let (_, wh) = art.size();
    let size = wordmark::mark(art.tier);
    let (mw, mh) = mark_size(size, t.ascii);
    let x0 = at.x + (at.width - bw) / 2;
    let buf = f.buffer_mut();
    mark_only(buf, x0, at.y + (bh - mh) / 2, at.right(), size, t);
    let style = if t.mono() {
        t.bold
    } else {
        t.accent.patch(t.bold)
    };
    let wx = x0 + mw + wordmark::gap(art.tier);
    wordmark::draw(buf, wx, at.y + (bh - wh) / 2, at.right(), art, |_, _, c| {
        Some((c, style))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{anim, theme::Depth};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use std::time::Duration;

    fn text(buf: &Buffer) -> Vec<String> {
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

    fn lines() -> Vec<Line> {
        vec![
            Line {
                name: "stop tasks",
                state: StepState::Done,
                note: "3 stopped".into(),
            },
            Line {
                name: "unmount",
                state: StepState::Active,
                note: String::new(),
            },
            Line {
                name: "prune build cache",
                state: StepState::Todo,
                note: String::new(),
            },
            Line {
                name: "clear stale files",
                state: StepState::Failed,
                note: "not finished".into(),
            },
        ]
    }

    fn paint(l: &[Line], summary: &str, fade: f32, t: &Theme, w: u16, h: u16) -> Vec<String> {
        let t0 = Instant::now();
        let s = Screen {
            title: "Closing proj",
            lines: l,
            summary,
            fade,
            motion: Motion::Full,
            started: t0,
            seed: 0,
        };
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, f.area(), &s, t, t0 + Duration::from_millis(250)))
            .unwrap();
        text(term.backend().buffer())
    }

    #[test]
    fn the_card_lists_every_step_with_its_state_and_the_summary_at_80x24() {
        let t = Theme::new(Depth::Mono);
        let screen = paint(&lines(), "freed 182 MiB · 3 tasks stopped", 1.0, &t, 80, 24);
        let all = screen.join("\n");
        assert!(all.contains("Closing proj"), "{all}");
        assert!(
            all.contains("✓ stop tasks") && all.contains("3 stopped"),
            "{all}"
        );
        assert!(all.contains("unmount"), "{all}");
        assert!(all.contains("○ prune build cache"), "{all}");
        assert!(
            all.contains("✗ clear stale files") && all.contains("not finished"),
            "{all}"
        );
        assert!(all.contains("freed 182 MiB · 3 tasks stopped"), "{all}");
        let art = wordmark::Art::new(wordmark::Tier::S, false, 0).rows[1];
        assert!(all.contains(art), "the small wordmark is drawn: {all}");
        let spun = anim::SPINNER.iter().any(|g| all.contains(g));
        assert!(spun, "the active step shows a spinner frame: {all}");
    }

    #[test]
    fn the_ascii_card_draws_only_ascii_marks() {
        let t = Theme::new(Depth::Mono).with_ascii(true);
        let all = paint(&lines(), "freed 1.0 KiB", 1.0, &t, 80, 24).join("\n");
        for mark in ["+ stop tasks", "o prune build cache", "x clear stale files"] {
            assert!(all.contains(mark), "{mark}: {all}");
        }
        let unicode = ['✓', '○', '✗'];
        assert!(!all.contains(unicode));
        assert!(!anim::SPINNER.iter().any(|g| all.contains(g)));
    }

    #[test]
    fn a_small_terminal_loses_the_wordmark_then_the_card_and_never_overflows() {
        let t = Theme::new(Depth::Mono);
        let l = lines();
        let no_band = paint(&l, "", 1.0, &t, 60, card_rows(l.len()));
        let text = no_band.join("\n");
        assert!(
            text.contains("Closing proj") && text.contains("stop tasks"),
            "{text}"
        );
        let tiny = paint(&l, "freed 3 B", 1.0, &t, 20, 5).join("\n");
        assert!(tiny.contains("Closing proj…"), "{tiny}");
        assert!(!tiny.contains("stop tasks"), "{tiny}");
        for (w, h) in [(1, 1), (24, 3), (10, 30), (200, 6)] {
            let _ = paint(&l, "freed 3 B", 1.0, &t, w, h);
        }
    }

    #[test]
    fn a_long_step_name_is_cut_before_it_reaches_its_note() {
        let t = Theme::new(Depth::Mono);
        let l = vec![Line {
            name: "a step with a name far too long for the card it sits in",
            state: StepState::Done,
            note: "182 MiB freed".into(),
        }];
        let screen = paint(&l, "", 1.0, &t, 40, 12).join("\n");
        assert!(
            screen.contains("182 MiB freed") && screen.contains('…'),
            "{screen}"
        );
    }

    #[test]
    fn fading_out_dissolves_the_card_and_zero_shows_nothing() {
        let t = Theme::new(Depth::True);
        let l = lines();
        let full = paint(&l, "freed 1.0 MiB", 1.0, &t, 80, 24);
        let gone = paint(&l, "freed 1.0 MiB", 0.0, &t, 80, 24);
        assert!(gone.iter().all(|r| r.is_empty()), "{gone:?}");
        let half = paint(&l, "freed 1.0 MiB", 0.5, &t, 80, 24);
        assert_ne!(half, full);
        assert_ne!(half, gone);
    }
}
