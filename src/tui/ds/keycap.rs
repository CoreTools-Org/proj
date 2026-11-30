use super::tokens::{Level, reversed, surface};
use crate::tui::{
    theme::{self, Theme},
    widgets::{put, str_width},
};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEventKind},
    style::{Modifier, Style},
};
use std::time::Duration;

// rows a boxed cap takes
pub const CAP_ROWS: u16 = 3;
// columns between two caps of one binding
pub const CAP_GAP: u16 = 1;
// how long a pressed cap stays inverted
pub const PRESS: Duration = Duration::from_millis(250);

// the caps of one key table cell: "a / r" is two caps, a "/" that leads is the slash key, "ctrl-l" shows as "^l"
pub fn caps(keys: &str) -> Vec<String> {
    keys.split_whitespace()
        .enumerate()
        .filter(|(i, k)| !(*i > 0 && *k == "/"))
        .map(|(_, k)| match k.strip_prefix("ctrl-") {
            Some(rest) if !rest.is_empty() => format!("^{rest}"),
            _ => k.to_owned(),
        })
        .collect()
}

// "1-6": one cap for a run of keys
pub fn is_range(label: &str) -> bool {
    let mut chars = label.chars();
    matches!((chars.next(), chars.next(), chars.next(), chars.next()),
        (Some(first), Some('-'), Some(last), None) if first != '-' && first < last)
}

// the character a press typed, with shift folded into the letter
fn typed(k: &KeyEvent) -> Option<char> {
    match k.code {
        KeyCode::Char(c) if k.modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() => {
            Some(c.to_ascii_uppercase())
        }
        KeyCode::Char(c) => Some(c),
        _ => None,
    }
}

// whether a press is the key a cap shows
pub fn matches(label: &str, k: &KeyEvent) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    if let Some(rest) = label.strip_prefix('^')
        && !rest.is_empty()
    {
        let mut want = rest.chars();
        return ctrl
            && !alt
            && matches!((want.next(), want.next(), k.code), (Some(w), None, KeyCode::Char(c)) if c.eq_ignore_ascii_case(&w));
    }
    if ctrl || alt {
        return false;
    }
    let code = k.code;
    match label {
        "enter" => code == KeyCode::Enter,
        "esc" => code == KeyCode::Esc,
        "tab" => matches!(code, KeyCode::Tab | KeyCode::BackTab),
        "space" => code == KeyCode::Char(' '),
        "backspace" => code == KeyCode::Backspace,
        "pgup" => code == KeyCode::PageUp,
        "pgdn" => code == KeyCode::PageDown,
        "home" => code == KeyCode::Home,
        "end" => code == KeyCode::End,
        "up" => code == KeyCode::Up,
        "down" => code == KeyCode::Down,
        "left" => code == KeyCode::Left,
        "right" => code == KeyCode::Right,
        "arrows" => matches!(
            code,
            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
        ),
        _ => {
            let Some(c) = typed(k) else { return false };
            let mut chars = label.chars();
            match (chars.next(), chars.next(), chars.next(), chars.next()) {
                (Some(one), None, None, None) => one == c,
                (Some(first), Some('-'), Some(last), None) if first != '-' && first < last => {
                    (first..=last).contains(&c)
                }
                _ => false,
            }
        }
    }
}

// the cap a mouse event stands for
pub fn mouse_label(kind: MouseEventKind) -> Option<&'static str> {
    match kind {
        MouseEventKind::Down(_) => Some("click"),
        MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => Some("wheel"),
        _ => None,
    }
}

pub fn width(label: &str, boxed: bool) -> u16 {
    str_width(label) as u16 + if boxed { 4 } else { 2 }
}

// the caps of one binding side by side
pub fn row_width(caps: &[String], boxed: bool) -> u16 {
    let w: u16 = caps.iter().map(|c| width(c, boxed)).sum();
    w + CAP_GAP * caps.len().saturating_sub(1) as u16
}

// a pressed cap: text colour behind, background colour in front; reverse video where the depth has no exact colour
pub fn pressed_style(t: &Theme) -> Style {
    match t.wash(theme::TEXT, 1.0) {
        Some(bg) => Style::new()
            .fg(t.color_raw(t.bg_rgb()))
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        None => reversed(t.bold),
    }
}

// draws one cap at (x, y), CAP_ROWS tall when boxed; returns the column after it
#[allow(clippy::too_many_arguments)]
pub fn keycap(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    label: &str,
    boxed: bool,
    pressed: bool,
    right: u16,
    t: &Theme,
) -> u16 {
    let w = width(label, boxed);
    let lit = pressed_style(t);
    let face = t.text.patch(t.bold);
    if !boxed {
        match (pressed, surface(t, Level::Raised)) {
            (true, _) => {
                put(buf, x, y, &format!(" {label} "), right, lit);
            }
            (false, Some(bg)) => {
                put(buf, x, y, &format!(" {label} "), right, face.bg(bg));
            }
            (false, None) => {
                let cx = put(buf, x, y, "[", right, t.faint);
                let cx = put(buf, cx, y, label, right, face);
                put(buf, cx, y, "]", right, t.faint);
            }
        }
        return x + w;
    }
    let (tl, tr, bl, br, h, v) = if t.ascii {
        ("+", "+", "+", "+", "-", "|")
    } else {
        ("╭", "╮", "╰", "╯", "─", "│")
    };
    let run = h.repeat(usize::from(w - 2));
    let (edge, text) = if pressed { (lit, lit) } else { (t.faint, face) };
    put(buf, x, y, &format!("{tl}{run}{tr}"), right, edge);
    let cx = put(buf, x, y + 1, v, right, edge);
    let cx = put(buf, cx, y + 1, &format!(" {label} "), right, text);
    put(buf, cx, y + 1, v, right, edge);
    put(buf, x, y + 2, &format!("{bl}{run}{br}"), right, edge);
    x + w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::{crossterm::event::KeyEventKind, layout::Rect};

    fn press(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: m,
            kind: KeyEventKind::Press,
            state: ratatui::crossterm::event::KeyEventState::NONE,
        }
    }

    fn row(b: &Buffer, y: u16) -> String {
        (b.area.left()..b.area.right())
            .map(|x| b[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn table_notation_becomes_caps() {
        assert_eq!(caps("a / r"), ["a", "r"]);
        assert_eq!(caps("/ l f"), ["/", "l", "f"]);
        assert_eq!(caps("/"), ["/"]);
        assert_eq!(caps("ctrl-l"), ["^l"]);
        assert_eq!(caps("S L B T #"), ["S", "L", "B", "T", "#"]);
        assert_eq!(caps("1-6"), ["1-6"]);
        assert_eq!(caps("tab / arrows"), ["tab", "arrows"]);
        assert!(is_range("1-6") && !is_range("-") && !is_range("a-a"));
    }

    #[test]
    fn presses_match_their_caps_with_shift_and_ctrl() {
        let none = KeyModifiers::NONE;
        assert!(matches(
            "P",
            &press(KeyCode::Char('P'), KeyModifiers::SHIFT)
        ));
        assert!(
            matches("P", &press(KeyCode::Char('p'), KeyModifiers::SHIFT)),
            "shift folds into the letter"
        );
        assert!(!matches(
            "p",
            &press(KeyCode::Char('P'), KeyModifiers::SHIFT)
        ));
        assert!(matches(
            "^l",
            &press(KeyCode::Char('l'), KeyModifiers::CONTROL)
        ));
        assert!(
            !matches("l", &press(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            "a plain cap is not its ctrl combo"
        );
        assert!(!matches("^l", &press(KeyCode::Char('l'), none)));
        assert!(
            matches("1-6", &press(KeyCode::Char('4'), none))
                && !matches("1-6", &press(KeyCode::Char('7'), none))
        );
        assert!(matches(
            "?",
            &press(KeyCode::Char('?'), KeyModifiers::SHIFT)
        ));
        assert!(matches("space", &press(KeyCode::Char(' '), none)));
        assert!(matches(
            "tab",
            &press(KeyCode::BackTab, KeyModifiers::SHIFT)
        ));
        assert!(matches("arrows", &press(KeyCode::Left, none)));
        assert!(matches("pgdn", &press(KeyCode::PageDown, none)));
        assert!(!matches("click", &press(KeyCode::Char('c'), none)));
        assert_eq!(mouse_label(MouseEventKind::ScrollDown), Some("wheel"));
        assert_eq!(
            mouse_label(MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left
            )),
            Some("click")
        );
    }

    #[test]
    fn a_boxed_cap_is_three_rounded_rows_and_a_flat_one_is_one() {
        let t = Theme::new(Depth::True);
        let mut b = Buffer::empty(Rect::new(0, 0, 12, 3));
        let end = keycap(&mut b, 0, 0, "space", true, false, 12, &t);
        assert_eq!(end, 9);
        assert_eq!(row(&b, 0).trim_end(), "╭───────╮");
        assert_eq!(row(&b, 1).trim_end(), "│ space │");
        assert_eq!(row(&b, 2).trim_end(), "╰───────╯");
        let ascii = Theme::new(Depth::Mono).with_ascii(true);
        let mut a = Buffer::empty(Rect::new(0, 0, 8, 3));
        keycap(&mut a, 0, 0, "x", true, false, 8, &ascii);
        assert_eq!(row(&a, 0).trim_end(), "+---+");
        let mut f = Buffer::empty(Rect::new(0, 0, 8, 1));
        assert_eq!(keycap(&mut f, 0, 0, "x", false, false, 8, &ascii), 3);
        assert_eq!(row(&f, 0).trim_end(), "[x]");
        assert_eq!(row_width(&caps("p P F"), true), 17);
    }

    #[test]
    fn a_pressed_cap_inverts_text_and_background_and_mono_reverses() {
        let t = Theme::new(Depth::True);
        let mut b = Buffer::empty(Rect::new(0, 0, 6, 3));
        keycap(&mut b, 0, 0, "R", true, true, 6, &t);
        let cell = &b[(2, 1)];
        assert_eq!(cell.symbol(), "R");
        assert_eq!(cell.bg, t.color_raw(theme::TEXT));
        assert_eq!(cell.fg, t.color_raw(t.bg_rgb()));
        assert_eq!(
            b[(0, 0)].bg,
            t.color_raw(theme::TEXT),
            "the border inverts with the face"
        );
        let mono = Theme::new(Depth::Mono);
        let mut m = Buffer::empty(Rect::new(0, 0, 6, 3));
        keycap(&mut m, 0, 0, "R", true, true, 6, &mono);
        assert!(m[(2, 1)].modifier.contains(Modifier::REVERSED));
        let mut idle = Buffer::empty(Rect::new(0, 0, 6, 3));
        keycap(&mut idle, 0, 0, "R", true, false, 6, &mono);
        assert!(!idle[(2, 1)].modifier.contains(Modifier::REVERSED));
    }
}
