// spinners and progress bars: they redraw one line of stderr in place while a command waits and leave nothing behind
use super::glyph::Glyphs;
use super::layout::{BarFill, GAP, INDENT, bar_segs, cut, spaces};
use super::style::{Line, paint};
use crate::tui::{dash::human_bytes, theme::Theme, widgets::str_width};
use crossbeam_channel::{RecvTimeoutError, Sender, bounded};
use ratatui::style::Style;
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const HIDE_CURSOR: &str = "\x1b[?25l";
const CLEAR_AND_SHOW: &str = "\r\x1b[2K\x1b[?25h";
// the elapsed time appears once a step has been running this long
const SHOW_ELAPSED: Duration = Duration::from_secs(3);
const DRAW_EVERY: Duration = Duration::from_millis(80);
const RATE_WINDOW: Duration = Duration::from_secs(4);

static ACTIVE: AtomicBool = AtomicBool::new(false);

// a signal ends the process like the default action would, but first wipes the line and shows the cursor
pub(crate) fn watch_signals() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Ok(rx) = crate::sys::signals() else {
            return;
        };
        let _ = thread::Builder::new()
            .name("proj-output-signals".into())
            .spawn(move || {
                if let Ok(sig) = rx.recv() {
                    if ACTIVE.swap(false, Ordering::SeqCst) {
                        let mut e = io::stderr().lock();
                        let _ = e.write_all(CLEAR_AND_SHOW.as_bytes());
                        let _ = e.flush();
                    }
                    std::process::exit(128 + sig);
                }
            });
    });
}

#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub theme: Theme,
    pub glyphs: Glyphs,
    pub width: usize,
    pub tick: Duration,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn fmt_dur(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3_600, secs % 3_600 / 60),
    }
}

fn spin_line(look: &Look, frame: usize, label: &str, elapsed: Duration) -> String {
    let t = &look.theme;
    let mut tail = String::new();
    if elapsed >= SHOW_ELAPSED {
        tail = format!("  {}", fmt_dur(elapsed.as_secs()));
    }
    let max = look.width.saturating_sub(INDENT + 2 + str_width(&tail));
    let mut l = Line::new()
        .plain(spaces(INDENT))
        .s(look.glyphs.spin[frame % look.glyphs.spin.len()], t.accent)
        .plain(" ")
        .s(cut(label, max, look.glyphs.ell), t.text);
    if !tail.is_empty() {
        l = l.s(tail, t.dim);
    }
    format!("\r{}\x1b[K", paint(&l))
}

pub struct Spinner {
    stop: Option<Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
    label: Arc<Mutex<String>>,
}

impl Spinner {
    // draws nothing: used when stderr is not a terminal or the output is plain
    pub fn inert() -> Self {
        Self {
            stop: None,
            handle: None,
            label: Arc::new(Mutex::new(String::new())),
        }
    }

    // one static line and no redraws, for motion = off
    pub fn static_line(sink: &mut dyn Write, look: &Look, label: &str) -> Self {
        let t = &look.theme;
        let text = if label.is_empty() {
            "working...".to_owned()
        } else {
            format!("{label}...")
        };
        let max = look.width.saturating_sub(INDENT + 2);
        let l = Line::new()
            .plain(spaces(INDENT))
            .s(look.glyphs.pointer, t.dim)
            .plain(" ")
            .s(cut(&text, max, look.glyphs.ell), t.dim);
        let _ = writeln!(sink, "{}", paint(&l));
        let _ = sink.flush();
        Self::inert()
    }

    pub fn start(mut sink: Box<dyn Write + Send>, look: Look, label: &str) -> Self {
        let label = Arc::new(Mutex::new(label.to_owned()));
        let shared = Arc::clone(&label);
        let (tx, rx) = bounded::<()>(1);
        let spawned = thread::Builder::new()
            .name("proj-spinner".into())
            .spawn(move || {
                let begun = Instant::now();
                ACTIVE.store(true, Ordering::SeqCst);
                let _ = sink.write_all(HIDE_CURSOR.as_bytes());
                let mut frame = 0usize;
                loop {
                    let text = lock(&shared).clone();
                    let _ =
                        sink.write_all(spin_line(&look, frame, &text, begun.elapsed()).as_bytes());
                    let _ = sink.flush();
                    match rx.recv_timeout(look.tick) {
                        Err(RecvTimeoutError::Timeout) => frame = frame.wrapping_add(1),
                        _ => break,
                    }
                }
                let _ = sink.write_all(CLEAR_AND_SHOW.as_bytes());
                let _ = sink.flush();
                ACTIVE.store(false, Ordering::SeqCst);
            });
        match spawned {
            Ok(handle) => Self {
                stop: Some(tx),
                handle: Some(handle),
                label,
            },
            Err(_) => Self::inert(),
        }
    }

    pub fn set_label(&self, label: &str) {
        *lock(&self.label) = label.to_owned();
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tick {
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
    pub bytes_total: u64,
}

impl Tick {
    pub fn ratio(&self) -> f64 {
        let (a, b) = if self.bytes_total > 0 {
            (self.bytes, self.bytes_total)
        } else {
            (self.done, self.total)
        };
        if b == 0 {
            0.0
        } else {
            (a as f64 / b as f64).clamp(0.0, 1.0)
        }
    }
}

// one line: spinner, label, bar, then as many figures as the width allows (percent first, eta last)
pub fn progress_line(
    tick: &Tick,
    rate: Option<f64>,
    eta: Option<u64>,
    frame: usize,
    label: &str,
    look: &Look,
) -> Line {
    let (t, g) = (&look.theme, &look.glyphs);
    let pct = ((tick.ratio() * 100.0).floor() as u64).min(100);
    let mut pieces: Vec<(String, Style)> = vec![
        (format!("{pct:>3}%"), t.bold),
        (format!("{}/{} entries", tick.done, tick.total), t.text),
    ];
    if tick.bytes_total > 0 {
        pieces.push((
            format!(
                "{} / {}",
                human_bytes(tick.bytes),
                human_bytes(tick.bytes_total)
            ),
            t.text,
        ));
    }
    if let Some(r) = rate {
        pieces.push((format!("{}/s", human_bytes(r as u64)), t.dim));
    }
    if let Some(e) = eta {
        pieces.push((format!("eta {}", fmt_dur(e)), t.dim));
    }
    let lead_w = INDENT + 2 + str_width(label) + GAP;
    let (min_bar, max_bar) = (10usize, 28usize);
    let mut n = pieces.len();
    let bar_w = loop {
        let used = lead_w
            + pieces[..n]
                .iter()
                .map(|(s, _)| GAP + str_width(s))
                .sum::<usize>();
        if n == 0 || look.width >= used + min_bar {
            break look.width.saturating_sub(used).clamp(min_bar, max_bar);
        }
        n -= 1;
    };
    let mut l = Line::new()
        .plain(spaces(INDENT))
        .s(g.spin[frame % g.spin.len()], t.accent)
        .plain(" ")
        .s(label, t.bold)
        .plain(spaces(GAP))
        .segs(bar_segs(tick.ratio(), bar_w, BarFill::Gradient, t, g));
    for (text, style) in pieces.into_iter().take(n) {
        l = l.plain(spaces(GAP)).s(text, style);
    }
    l
}

pub struct Progress {
    sink: Option<Box<dyn Write>>,
    look: Look,
    label: String,
    samples: VecDeque<(Instant, u64)>,
    last_draw: Option<Instant>,
    frame: usize,
    drawn: bool,
}

impl Progress {
    // a None sink draws nothing
    pub fn new(sink: Option<Box<dyn Write>>, look: Look, label: &str) -> Self {
        Self {
            sink,
            look,
            label: label.to_owned(),
            samples: VecDeque::new(),
            last_draw: None,
            frame: 0,
            drawn: false,
        }
    }

    // bytes per second over the last few seconds, and the time left at that pace
    fn pace(&mut self, now: Instant, tick: &Tick) -> (Option<f64>, Option<u64>) {
        self.samples.push_back((now, tick.bytes));
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
        let (Some(&(t0, b0)), Some(&(t1, b1))) = (self.samples.front(), self.samples.back()) else {
            return (None, None);
        };
        let dt = t1.duration_since(t0).as_secs_f64();
        if dt < 0.3 || b1 <= b0 {
            return (None, None);
        }
        let rate = (b1 - b0) as f64 / dt;
        let left = tick.bytes_total.saturating_sub(tick.bytes);
        let eta = (tick.bytes_total > 0).then(|| (left as f64 / rate).ceil() as u64);
        (Some(rate), eta)
    }

    pub fn update(&mut self, tick: &Tick) {
        self.update_at(Instant::now(), tick);
    }

    pub(crate) fn update_at(&mut self, now: Instant, tick: &Tick) {
        if self.sink.is_none() {
            return;
        }
        let (rate, eta) = self.pace(now, tick);
        if self
            .last_draw
            .is_some_and(|t| now.duration_since(t) < DRAW_EVERY)
        {
            return;
        }
        self.last_draw = Some(now);
        let line = progress_line(tick, rate, eta, self.frame, &self.label, &self.look);
        self.frame = self.frame.wrapping_add(1);
        let first = !self.drawn;
        self.drawn = true;
        ACTIVE.store(true, Ordering::SeqCst);
        if let Some(s) = self.sink.as_mut() {
            let hide = if first { HIDE_CURSOR } else { "" };
            let _ = write!(s, "{hide}\r{}\x1b[K", paint(&line));
            let _ = s.flush();
        }
    }

    pub fn finish(&mut self) {
        if self.drawn {
            self.drawn = false;
            ACTIVE.store(false, Ordering::SeqCst);
            if let Some(s) = self.sink.as_mut() {
                let _ = s.write_all(CLEAR_AND_SHOW.as_bytes());
                let _ = s.flush();
            }
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::style::strip_ansi;
    use crate::tui::theme::Depth;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        fn text(&self) -> String {
            String::from_utf8_lossy(&lock(&self.0)).into_owned()
        }
    }

    fn look(width: usize, unicode: bool) -> Look {
        Look {
            theme: Theme::new(Depth::True),
            glyphs: Glyphs::new(unicode),
            width,
            tick: Duration::from_millis(10),
        }
    }

    #[test]
    fn durations_read_short() {
        assert_eq!(fmt_dur(4), "4s");
        assert_eq!(fmt_dur(72), "1m 12s");
        assert_eq!(fmt_dur(7_380), "2h 03m");
    }

    #[test]
    fn the_spinner_draws_in_place_and_leaves_the_line_clean() {
        let cap = Capture::default();
        let drawn = |label: &str| {
            let end = Instant::now() + Duration::from_secs(20);
            while !cap.text().contains(label) {
                assert!(Instant::now() < end, "never drew {label:?}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        let sp = Spinner::start(Box::new(cap.clone()), look(60, true), "creating project");
        drawn("creating project");
        sp.set_label("still creating");
        drawn("still creating");
        sp.stop();
        let out = cap.text();
        assert!(out.starts_with(HIDE_CURSOR), "{out:?}");
        assert!(out.ends_with(CLEAR_AND_SHOW), "{out:?}");
        assert!(
            !out.contains('\n'),
            "a spinner redraws one line and never scrolls"
        );
        let shown = strip_ansi(&out);
        assert!(shown.contains('\r') && shown.contains("⠋"));
    }

    #[test]
    fn an_inert_spinner_writes_nothing_and_stops_cleanly() {
        let sp = Spinner::inert();
        sp.set_label("x");
        sp.stop();
    }

    #[test]
    fn the_static_line_has_no_cursor_codes_and_no_redraw() {
        let mut cap = Capture::default();
        let sp = Spinner::static_line(&mut cap, &look(60, true), "");
        sp.stop();
        let out = cap.text();
        assert_eq!(strip_ansi(&out), "  › working...\n");
        assert!(!out.contains('\r') && !out.contains("\x1b[?25"));
        let mut cap = Capture::default();
        Spinner::static_line(&mut cap, &look(60, false), "uploading").stop();
        assert_eq!(strip_ansi(&cap.text()), "  > uploading...\n");
    }

    fn tick(done: u64, total: u64, bytes: u64, bytes_total: u64) -> Tick {
        Tick {
            done,
            total,
            bytes,
            bytes_total,
        }
    }

    #[test]
    fn the_progress_line_shows_every_figure_when_it_fits() {
        let l = progress_line(
            &tick(412, 664, 18 << 20, 29 << 20),
            Some(3.1 * 1048576.0),
            Some(4),
            0,
            "uploading",
            &look(110, true),
        );
        let text = l.text();
        assert!(text.starts_with("  ⠋ uploading  "), "{text}");
        assert!(
            text.contains(" 62%")
                && text.contains("412/664 entries")
                && text.contains("18.0 MiB / 29.0 MiB")
        );
        assert!(
            text.contains("3.1 MiB/s") && text.ends_with("eta 4s"),
            "{text}"
        );
        assert!(text.contains('█'));
    }

    #[test]
    fn a_narrow_progress_line_drops_the_later_figures_first_and_stays_inside_the_width() {
        for w in [40usize, 60, 80] {
            let l = progress_line(
                &tick(1, 4, 10, 40),
                Some(5.0),
                Some(9),
                3,
                "uploading",
                &look(w, false),
            );
            let text = l.text();
            assert!(str_width(&text) <= w, "{w}: {text}");
            assert!(text.contains("25%"), "{w}: {text}");
            assert!(text.is_ascii());
        }
        let wide = progress_line(
            &tick(1, 4, 10, 40),
            Some(5.0),
            Some(9),
            0,
            "uploading",
            &look(80, false),
        )
        .text();
        let narrow = progress_line(
            &tick(1, 4, 10, 40),
            Some(5.0),
            Some(9),
            0,
            "uploading",
            &look(40, false),
        )
        .text();
        assert!(wide.contains("eta 9s") && !narrow.contains("eta"));
    }

    #[test]
    fn entries_stand_in_for_bytes_when_the_tree_has_none() {
        assert_eq!(tick(2, 4, 0, 0).ratio(), 0.5);
        assert_eq!(tick(0, 0, 0, 0).ratio(), 0.0);
        assert_eq!(tick(9, 4, 0, 0).ratio(), 1.0);
    }

    #[test]
    fn progress_throttles_redraws_and_wipes_its_line() {
        let cap = Capture::default();
        let mut p = Progress::new(Some(Box::new(cap.clone())), look(100, true), "uploading");
        let t0 = Instant::now();
        p.update_at(t0, &tick(1, 10, 100, 1000));
        p.update_at(t0 + Duration::from_millis(10), &tick(2, 10, 200, 1000));
        p.update_at(t0 + Duration::from_millis(500), &tick(5, 10, 500, 1000));
        let mid = cap.text();
        assert_eq!(mid.matches("uploading").count(), 2, "{mid:?}");
        assert!(mid.starts_with(HIDE_CURSOR));
        p.finish();
        p.finish();
        let out = cap.text();
        assert!(
            out.ends_with(CLEAR_AND_SHOW) && out.matches(CLEAR_AND_SHOW).count() == 1,
            "{out:?}"
        );
        assert!(!out.contains('\n'));
    }

    #[test]
    fn progress_without_a_sink_draws_nothing() {
        let mut p = Progress::new(None, look(80, true), "uploading");
        p.update(&tick(1, 2, 1, 2));
        p.finish();
    }

    #[test]
    fn the_pace_comes_from_recent_samples() {
        let mut p = Progress::new(Some(Box::new(Capture::default())), look(80, true), "x");
        let t0 = Instant::now();
        assert_eq!(p.pace(t0, &tick(0, 1, 0, 1000)), (None, None));
        let (rate, eta) = p.pace(t0 + Duration::from_secs(2), &tick(0, 1, 200, 1000));
        assert_eq!(rate.map(|r| r.round() as u64), Some(100));
        assert_eq!(eta, Some(8));
    }

    #[test]
    fn spin_lines_are_one_line_and_show_elapsed_after_a_while() {
        let quick = spin_line(&look(50, true), 1, "waiting", Duration::from_secs(1));
        assert_eq!(strip_ansi(&quick), "\r  ⠙ waiting");
        let slow = spin_line(&look(50, true), 1, "waiting", Duration::from_secs(75));
        assert!(strip_ansi(&slow).ends_with("waiting  1m 15s"), "{slow:?}");
        let long = spin_line(&look(20, true), 0, &"w".repeat(60), Duration::ZERO);
        assert!(str_width(&strip_ansi(&long).replace('\r', "")) <= 20);
    }
}
