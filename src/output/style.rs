use crate::tui::{view::is_hidden_char, widgets::str_width};
use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seg {
    pub text: String,
    pub style: Style,
    // never cut by truncation: tokens the reader has to copy whole
    pub keep: bool,
}

// drops control, escape, bidi and zero-width characters; every segment is built through here so no string reaches a terminal raw
pub fn safe(s: &str) -> String {
    s.chars().filter(|&c| !is_hidden_char(c)).collect()
}

// the plain form keeps line breaks and tabs, which the commands format themselves
pub fn safe_text(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\n' || c == '\t' || !is_hidden_char(c))
        .collect()
}

pub fn seg(text: impl Into<String>, style: Style) -> Seg {
    Seg {
        text: safe(&text.into()),
        style,
        keep: false,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line(pub Vec<Seg>);

impl Line {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn s(mut self, text: impl Into<String>, style: Style) -> Self {
        self.0.push(seg(text, style));
        self
    }

    pub fn plain(self, text: impl Into<String>) -> Self {
        self.s(text, Style::new())
    }

    pub fn keep(mut self, text: impl Into<String>, style: Style) -> Self {
        self.0.push(Seg {
            text: safe(&text.into()),
            style,
            keep: true,
        });
        self
    }

    pub fn segs(mut self, segs: impl IntoIterator<Item = Seg>) -> Self {
        self.0.extend(segs);
        self
    }

    pub fn width(&self) -> usize {
        self.0.iter().map(|s| str_width(&s.text)).sum()
    }

    pub fn has_keep(&self) -> bool {
        self.0.iter().any(|s| s.keep)
    }

    pub fn text(&self) -> String {
        self.0.iter().map(|s| s.text.as_str()).collect()
    }
}

const NAMED: [(Color, u8); 16] = [
    (Color::Black, 30),
    (Color::Red, 31),
    (Color::Green, 32),
    (Color::Yellow, 33),
    (Color::Blue, 34),
    (Color::Magenta, 35),
    (Color::Cyan, 36),
    (Color::Gray, 37),
    (Color::DarkGray, 90),
    (Color::LightRed, 91),
    (Color::LightGreen, 92),
    (Color::LightYellow, 93),
    (Color::LightBlue, 94),
    (Color::LightMagenta, 95),
    (Color::LightCyan, 96),
    (Color::White, 97),
];

fn color_code(c: Color, bg: bool) -> Option<String> {
    let lead = if bg { 48 } else { 38 };
    match c {
        Color::Rgb(r, g, b) => Some(format!("{lead};2;{r};{g};{b}")),
        Color::Indexed(i) => Some(format!("{lead};5;{i}")),
        other => NAMED
            .iter()
            .find(|(n, _)| *n == other)
            .map(|(_, code)| (u32::from(*code) + if bg { 10 } else { 0 }).to_string()),
    }
}

// the escape that switches a style on, or nothing for the default style
pub fn sgr(style: Style) -> String {
    const MODS: [(Modifier, &str); 4] = [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
    ];
    let mut codes: Vec<String> = MODS
        .iter()
        .filter(|(m, _)| style.add_modifier.contains(*m))
        .map(|(_, c)| (*c).to_owned())
        .collect();
    codes.extend(style.fg.and_then(|c| color_code(c, false)));
    codes.extend(style.bg.and_then(|c| color_code(c, true)));
    if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    }
}

// every styled run is closed again, so a cut line never leaves a style on
pub fn paint(line: &Line) -> String {
    let mut out = String::new();
    for s in &line.0 {
        let code = sgr(s.style);
        if code.is_empty() || s.text.is_empty() {
            out.push_str(&s.text);
        } else {
            out.push_str(&code);
            out.push_str(&s.text);
            out.push_str("\x1b[0m");
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if it.peek() == Some(&'[') {
            it.next();
            for n in it.by_ref() {
                if ('@'..='~').contains(&n) {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_open_and_close_and_plain_text_stays_bare() {
        let l = Line::new()
            .plain("a")
            .s(
                "b",
                Style::new()
                    .fg(Color::Rgb(1, 2, 3))
                    .add_modifier(Modifier::BOLD),
            )
            .s("c", Style::new().fg(Color::Cyan));
        assert_eq!(paint(&l), "a\x1b[1;38;2;1;2;3mb\x1b[0m\x1b[36mc\x1b[0m");
        assert_eq!(strip_ansi(&paint(&l)), "abc");
        assert_eq!(sgr(Style::new()), "");
        assert_eq!(sgr(Style::new().bg(Color::Indexed(7))), "\x1b[48;5;7m");
        assert_eq!(
            sgr(Style::new().fg(Color::LightRed).bg(Color::Blue)),
            "\x1b[91;44m"
        );
    }

    #[test]
    fn strip_removes_private_mode_sequences_too() {
        assert_eq!(strip_ansi("\x1b[?25lx\x1b[2K\r\x1b[?25h"), "x\r");
    }

    #[test]
    fn width_counts_display_columns() {
        assert_eq!(Line::new().plain("ab").s("cd", Style::new()).width(), 4);
        assert!(Line::new().keep("x", Style::new()).has_keep());
    }

    #[test]
    fn segments_drop_escapes_controls_and_bidi_marks() {
        let evil = "x\x1b[2J\u{202e}\u{2066}\x07\u{85}\x7fy";
        assert_eq!(seg(evil, Style::new()).text, "x[2Jy");
        assert_eq!(Line::new().keep(evil, Style::new()).text(), "x[2Jy");
        assert_eq!(
            Line::new().plain(evil).s(evil, Style::new()).text(),
            "x[2Jyx[2Jy"
        );
        assert_eq!(
            safe("caf\u{e9} \u{4e2d}\u{6587}"),
            "caf\u{e9} \u{4e2d}\u{6587}"
        );
        assert_eq!(safe_text("a\x1b]0;t\x07\r\nb\tc\u{202a}"), "a]0;t\nb\tc");
    }
}
