// terminal output for the one-shot commands: a plain form that scripts parse, a styled form for people, JSON for data
pub mod account;
pub mod checks;
pub mod glyph;
pub mod layout;
pub mod live;
pub mod local;
pub mod problem;
pub mod remote;
pub mod sandbox;
pub mod status;
pub mod style;

use crate::settings::{self, Motion, Theme as ThemePref};
use crate::tui::{
    theme::{Depth, Theme, Tone},
    view::is_hidden_char,
};
use glyph::Glyphs;
use layout::{INDENT, fit_line, rich, spaces};
use live::{Look, Progress, Spinner};
use problem::Problem;
use std::{
    cell::Cell,
    io::{self, IsTerminal, Write as _},
    time::Duration,
};
use style::{Line, Seg, paint, seg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Ok,
    Warn,
    Fail,
    Info,
}

pub struct Out {
    styled: bool,
    json: bool,
    live: bool,
    pub theme: Theme,
    pub glyphs: Glyphs,
    pub width: usize,
    pub motion: Motion,
    began: Cell<bool>,
}

fn term_width() -> usize {
    ratatui::crossterm::terminal::size()
        .ok()
        .map(|(c, _)| usize::from(c))
        .filter(|w| *w > 0)
        .or_else(|| {
            std::env::var("COLUMNS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(80)
        .clamp(40, 240)
}

pub fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into())
}

// serde escapes only below 0x20, so DEL, C1 controls and bidi or zero-width marks in strings are escaped as \uXXXX here
pub fn json_for_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\n' | '\t' | '\r') || !is_hidden_char(c) {
            out.push(c);
            continue;
        }
        let mut units = [0u16; 2];
        for u in c.encode_utf16(&mut units) {
            out.push_str(&format!("\\u{u:04x}"));
        }
    }
    out
}

impl Out {
    // exactly today's lines: no colour, no glyphs, no animation
    pub fn plain(json: bool) -> Self {
        Self {
            styled: false,
            json,
            live: false,
            theme: Theme::new(Depth::Mono),
            glyphs: Glyphs::ASCII,
            width: 80,
            motion: Motion::Off,
            began: Cell::new(false),
        }
    }

    // a styled output with everything given; stderr is not a terminal here, so nothing animates
    pub fn fixed(width: usize, depth: Depth, tone: Tone, unicode: bool, motion: Motion) -> Self {
        Self {
            styled: true,
            json: false,
            live: false,
            theme: Theme::with_tone(depth, tone),
            glyphs: Glyphs::new(unicode),
            width,
            motion,
            began: Cell::new(false),
        }
    }

    pub fn with_live(mut self, live: bool) -> Self {
        self.live = live;
        self
    }

    // styled only for a person at a terminal: stdout is a tty, and neither --no-tui, --json, NO_COLOR nor TERM=dumb applies
    pub fn detect(no_tui: bool, json: bool) -> Self {
        let depth = Depth::detect();
        if json || no_tui || !io::stdout().is_terminal() || depth == Depth::Mono {
            return Self::plain(json);
        }
        let prefs = settings::ui_prefs();
        let tone = match prefs.theme {
            ThemePref::Dark => Tone::Dark,
            ThemePref::Light => Tone::Light,
            ThemePref::Auto => Tone::detect(),
        };
        Self::fixed(
            term_width(),
            depth,
            tone,
            Glyphs::detect().unicode,
            prefs.motion,
        )
        .with_live(io::stderr().is_terminal())
    }

    pub fn styled(&self) -> bool {
        self.styled
    }

    pub fn json(&self) -> bool {
        self.json
    }

    fn look(&self, tick: Duration) -> Look {
        Look {
            theme: self.theme,
            glyphs: self.glyphs,
            width: self.width,
            tick,
        }
    }

    pub fn mark(&self, m: Mark) -> Seg {
        let (g, st) = match m {
            Mark::Ok => (self.glyphs.ok, self.theme.ok),
            Mark::Warn => (self.glyphs.warn, self.theme.warn),
            Mark::Fail => (self.glyphs.fail, self.theme.err),
            Mark::Info => (self.glyphs.info, self.theme.info),
        };
        seg(g, st)
    }

    // glyph, space, then the text on the grid's first column
    pub fn status_line(&self, m: Mark, body: Vec<Seg>) -> Line {
        Line::new()
            .plain(spaces(INDENT))
            .segs([self.mark(m)])
            .plain(" ")
            .segs(body)
    }

    pub fn hint_line(&self, text: &str) -> Line {
        let t = &self.theme;
        Line::new()
            .plain(spaces(INDENT))
            .s(self.glyphs.pointer, t.dim)
            .plain(" ")
            .segs(rich(text, t.text, t.accent))
    }

    // lines cut to the terminal width, painted, one per row
    pub fn lines(&self, ls: &[Line]) -> String {
        let mut s = String::new();
        for l in ls {
            s.push_str(&paint(&layout::trim_end(fit_line(
                l,
                self.width,
                self.glyphs.ell,
            ))));
            s.push('\n');
        }
        s
    }

    // stdout: the styled form opens with one blank row so output never touches the command line above it
    pub fn block(&self, s: &str) {
        if self.styled && !self.began.replace(true) {
            println!();
        }
        if self.json && io::stdout().is_terminal() {
            print!("{}", json_for_terminal(s));
        } else if self.styled || self.json {
            print!("{s}");
        } else {
            print!("{}", style::safe_text(s));
        }
    }

    pub fn finish(&self) {
        if self.styled && self.began.get() {
            println!();
        }
    }

    pub fn spinner(&self, label: &str) -> Spinner {
        if !self.live {
            return Spinner::inert();
        }
        if self.motion == Motion::Off {
            return Spinner::static_line(&mut io::stderr(), &self.look(Duration::ZERO), label);
        }
        let tick = if self.motion == Motion::Reduced {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(80)
        };
        live::watch_signals();
        Spinner::start(Box::new(io::stderr()), self.look(tick), label)
    }

    // runs `f` with a spinner on stderr; the spinner is gone before this returns
    pub fn working<T>(&self, label: &str, f: impl FnOnce() -> T) -> T {
        let sp = self.spinner(label);
        let r = f();
        sp.stop();
        r
    }

    pub fn progress(&self, label: &str) -> Progress {
        let look = self.look(Duration::ZERO);
        if !self.live {
            return Progress::new(None, look, label);
        }
        if self.motion == Motion::Off {
            let _ = Spinner::static_line(&mut io::stderr(), &look, label);
            return Progress::new(None, look, label);
        }
        live::watch_signals();
        Progress::new(Some(Box::new(io::stderr())), look, label)
    }

    // a host outlives whoever read its stderr, so a failed write is dropped rather than a panic
    fn report(&self, m: Mark, msg: &str, lead: bool) {
        let mut to = io::stderr();
        let _ = if self.styled && self.live {
            let body = self.lines(&problem::lines(self, m, &Problem::parse(msg)));
            write!(to, "{}{body}", if lead { "\n" } else { "" })
        } else {
            writeln!(to, "proj: {}", style::safe_text(msg))
        };
    }

    pub fn error(&self, msg: &str) {
        self.report(Mark::Fail, msg, true);
    }

    pub fn warn(&self, msg: &str) {
        self.report(Mark::Warn, msg, false);
    }

    pub fn note(&self, msg: &str) {
        self.report(Mark::Info, msg, false);
    }

    // what error() prints on a terminal, for tests and previews
    pub fn error_text(&self, msg: &str) -> String {
        format!(
            "\n{}",
            self.lines(&problem::lines(self, Mark::Fail, &Problem::parse(msg)))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use style::strip_ansi;

    #[test]
    fn plain_output_is_never_styled_live_or_json_by_default() {
        let o = Out::plain(false);
        assert!(!o.styled() && !o.json() && !o.live);
        assert!(Out::plain(true).json());
    }

    #[test]
    fn json_and_no_tui_force_the_plain_form_whatever_the_terminal() {
        assert!(!Out::detect(true, false).styled());
        let j = Out::detect(false, true);
        assert!(!j.styled() && j.json());
    }

    #[test]
    fn a_spinner_without_a_live_stderr_draws_and_prints_nothing() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let r = o.working("x", || 7);
        assert_eq!(r, 7);
        o.spinner("y").stop();
        o.progress("z").finish();
    }

    #[test]
    fn marks_use_the_glyph_set_in_force() {
        let uni = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let asc = Out::fixed(80, Depth::Ansi16, Tone::Light, false, Motion::Off);
        assert_eq!(uni.mark(Mark::Ok).text, "✓");
        assert_eq!(asc.mark(Mark::Fail).text, "x");
        assert_eq!(
            strip_ansi(&paint(
                &uni.status_line(Mark::Warn, vec![seg("careful", uni.theme.text)])
            )),
            "  ▲ careful"
        );
    }

    #[test]
    fn an_error_block_has_a_headline_dim_detail_and_a_hint() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Off);
        let s = o.error_text("cannot reach proj.sh: connection refused\ntimed out after 10s\nrun `proj doctor` to check the network");
        let plain = strip_ansi(&s);
        assert_eq!(
            plain,
            "\n  ✗ cannot reach proj.sh: connection refused\n    timed out after 10s\n    › run proj doctor to check the network\n"
        );
        assert!(s.contains("\x1b["), "styled output carries colour codes");
        assert!(s.matches("\x1b[0m").count() >= 3);
    }

    #[test]
    fn json_for_a_terminal_escapes_hidden_characters_and_stays_the_same_json() {
        let v = serde_json::json!({
            "name": "a\u{7f}b\u{85}c\u{202e}d\u{200b}e\u{feff}",
            "plain": "tab\there, line\nthere, \u{1b}[31m",
            "ok": "caf\u{e9} \u{1f600}",
        });
        let raw = pretty(&v);
        assert!(
            raw.contains('\u{202e}') && raw.contains('\u{7f}'),
            "serde leaves these raw"
        );
        let safe = json_for_terminal(&raw);
        assert!(
            safe.chars()
                .all(|c| matches!(c, '\n' | '\t' | '\r') || !is_hidden_char(c)),
            "{safe:?}"
        );
        assert!(safe.contains("\\u202e") && safe.contains("\\u007f") && safe.contains("\\u0085"));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&safe).unwrap(), v);
        assert!(
            safe.contains("caf\u{e9} \u{1f600}"),
            "visible characters are left alone"
        );
        assert_eq!(json_for_terminal("{\"a\": 1}\n"), "{\"a\": 1}\n");
    }

    #[test]
    fn long_error_headlines_wrap_between_words() {
        let o = Out::fixed(50, Depth::True, Tone::Dark, true, Motion::Off);
        let msg =
            "the quick brown fox jumps over the lazy dog and keeps running far away from here";
        let plain = strip_ansi(&o.error_text(msg));
        assert!(
            plain.lines().all(|l| layout::cut(l, 50, "…") == l),
            "{plain}"
        );
        assert!(plain.lines().count() >= 3 && plain.contains("fox"));
    }
}
