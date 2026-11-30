use crate::tui::theme::{self, Rgb, Theme};
use ratatui::style::{Color, Modifier, Style};

pub const PAD: u16 = 1;
pub const GUTTER: u16 = 3;
pub const ROW_GAP: u16 = 1;
pub const MARGIN: u16 = 2;
// grids are never capped
pub const MEASURE: u16 = 96;

// (at least this wide, columns)
pub const BREAKPOINTS: [(u16, usize); 3] = [(200, 4), (160, 3), (100, 2)];

pub fn columns_for(width: u16) -> usize {
    BREAKPOINTS
        .iter()
        .find(|(w, _)| width >= *w)
        .map_or(1, |(_, c)| *c)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Hero,
    Title,
    Label,
    Body,
    Mono,
    Dim,
    Faint,
    Accent,
    Key,
    Ok,
    Warn,
    Err,
    Info,
}

pub fn style(t: &Theme, r: Role) -> Style {
    match r {
        Role::Hero => t.bold,
        Role::Title => t.bold,
        Role::Label => t.dim,
        Role::Body | Role::Mono => t.text,
        Role::Dim => t.dim,
        Role::Faint => t.faint,
        Role::Accent => t.accent,
        Role::Key => t.key,
        Role::Ok => t.ok,
        Role::Warn => t.warn,
        Role::Err => t.err,
        Role::Info => t.info,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ok,
    Warn,
    Err,
    Info,
    Idle,
}

pub fn state_rgb(s: State) -> Rgb {
    match s {
        State::Ok => theme::OK,
        State::Warn => theme::WARN,
        State::Err => theme::ERR,
        State::Info => theme::INFO,
        State::Idle => theme::DIM,
    }
}

pub fn state_style(t: &Theme, s: State) -> Style {
    match s {
        State::Ok => t.ok,
        State::Warn => t.warn,
        State::Err => t.err,
        State::Info => t.info,
        State::Idle => t.dim,
    }
}

// elevation: how far a surface sits above the terminal background
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Base,
    Raised,
    Selected,
}

pub fn surface(t: &Theme, l: Level) -> Option<Color> {
    match l {
        Level::Base => None,
        Level::Raised => t.wash(theme::WHITE, 0.035),
        Level::Selected => t.wash(theme::TRACK, 1.0),
    }
}

// the accent gradient at x in 0..1; mono and ascii get plain bold
pub fn gradient(t: &Theme, x: f32) -> Style {
    if t.mono() { t.bold } else { t.grad(x) }
}

pub struct Glyphs {
    pub rule: &'static str,
    pub rule_focus: &'static str,
    pub on: &'static str,
    pub off: &'static str,
    pub sep: &'static str,
    pub arrow: &'static str,
    pub bar_lead: &'static str,
    pub ellipsis: &'static str,
}

const UNICODE: Glyphs = Glyphs {
    rule: "─",
    rule_focus: "━",
    on: "●",
    off: "○",
    sep: " · ",
    arrow: "›",
    bar_lead: "▌",
    ellipsis: "…",
};
const ASCII: Glyphs = Glyphs {
    rule: "-",
    rule_focus: "=",
    on: "*",
    off: "o",
    sep: " - ",
    arrow: ">",
    bar_lead: "|",
    ellipsis: "~",
};

pub fn glyphs(t: &Theme) -> &'static Glyphs {
    if t.ascii { &ASCII } else { &UNICODE }
}

// cuts to `w` columns with the theme's ellipsis
pub fn fit(t: &Theme, s: &str, w: usize) -> String {
    let out = crate::tui::widgets::ellipsize(s, w);
    match out.strip_suffix('…') {
        Some(head) if t.ascii => format!("{head}{}", ASCII.ellipsis),
        _ => out,
    }
}

pub fn bold_if(t: &Theme, on: bool) -> Style {
    if on { t.bold } else { t.text }
}

pub fn reversed(s: Style) -> Style {
    s.add_modifier(Modifier::REVERSED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;

    #[test]
    fn breakpoints_give_one_to_four_columns() {
        assert_eq!(columns_for(80), 1);
        assert_eq!(columns_for(99), 1);
        assert_eq!(columns_for(100), 2);
        assert_eq!(columns_for(120), 2);
        assert_eq!(columns_for(160), 3);
        assert_eq!(columns_for(199), 3);
        assert_eq!(columns_for(220), 4);
    }

    #[test]
    fn surfaces_need_colour_depth_and_glyphs_have_an_ascii_set() {
        assert!(surface(&Theme::new(Depth::True), Level::Raised).is_some());
        assert!(surface(&Theme::new(Depth::Ansi16), Level::Raised).is_none());
        assert!(surface(&Theme::new(Depth::Mono), Level::Selected).is_none());
        assert_eq!(surface(&Theme::new(Depth::True), Level::Base), None);
        assert_eq!(glyphs(&Theme::new(Depth::True)).on, "●");
        assert!(
            glyphs(&Theme::new(Depth::True).with_ascii(true))
                .on
                .is_ascii()
        );
    }
}
