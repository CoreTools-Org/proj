// reads a secret without echoing it: typed at a terminal with echo off, or piped on stdin

use ratatui::crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    terminal::{disable_raw_mode, enable_raw_mode},
};
use std::io::{self, IsTerminal, Read, Write};

const PIPED_MAX: u64 = 8 << 10;

#[derive(Debug, PartialEq, Eq)]
enum Step {
    More,
    Done,
    Abort,
}

// one key press applied to the line being typed
fn apply(buf: &mut String, key: KeyEvent) -> Step {
    if key.kind == KeyEventKind::Release {
        return Step::More;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter => Step::Done,
        KeyCode::Esc => Step::Abort,
        KeyCode::Char('c' | 'd') if ctrl => Step::Abort,
        KeyCode::Char('u') if ctrl => {
            buf.clear();
            Step::More
        }
        KeyCode::Char(c) if !ctrl => {
            buf.push(c);
            Step::More
        }
        KeyCode::Backspace => {
            buf.pop();
            Step::More
        }
        _ => Step::More,
    }
}

struct RawMode;

impl RawMode {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

fn typed(prompt: &str) -> io::Result<String> {
    let mut err = io::stderr();
    write!(err, "{prompt}")?;
    err.flush()?;
    let mut buf = String::new();
    let outcome = {
        let _raw = RawMode::enter()?;
        loop {
            match event::read()? {
                Event::Key(k) => match apply(&mut buf, k) {
                    Step::More => {}
                    s => break s,
                },
                Event::Paste(p) => buf.push_str(p.trim_end_matches(['\r', '\n'])),
                _ => {}
            }
        }
    };
    writeln!(err)?;
    match outcome {
        Step::Abort => Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
        _ => Ok(buf),
    }
}

// the first non-empty line of what is piped in
fn piped() -> io::Result<String> {
    let mut text = String::new();
    io::stdin()
        .lock()
        .take(PIPED_MAX)
        .read_to_string(&mut text)?;
    Ok(text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned())
}

// prompts on stderr only when stdin is a terminal, so a pipe never sees the prompt
pub fn read_secret(prompt: &str) -> io::Result<String> {
    if io::stdin().is_terminal() {
        typed(prompt)
    } else {
        piped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_all(keys: &[KeyEvent]) -> (String, Step) {
        let mut buf = String::new();
        for k in keys {
            match apply(&mut buf, *k) {
                Step::More => {}
                s => return (buf, s),
            }
        }
        (buf, Step::More)
    }

    #[test]
    fn typing_builds_the_line_until_enter() {
        let keys = [
            press(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            press(KeyCode::Char('x')),
            press(KeyCode::Backspace),
            press(KeyCode::Char('c')),
            press(KeyCode::Enter),
        ];
        assert_eq!(type_all(&keys), ("abc".to_owned(), Step::Done));
    }

    #[test]
    fn control_c_and_escape_abort_and_ctrl_u_clears() {
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(
            type_all(&[press(KeyCode::Char('a')), ctrl('c')]).1,
            Step::Abort
        );
        assert_eq!(type_all(&[press(KeyCode::Esc)]).1, Step::Abort);
        let cleared = type_all(&[press(KeyCode::Char('a')), ctrl('u'), press(KeyCode::Enter)]);
        assert_eq!(cleared, (String::new(), Step::Done));
    }

    #[test]
    fn key_releases_are_ignored() {
        let mut up = press(KeyCode::Char('a'));
        up.kind = KeyEventKind::Release;
        assert_eq!(type_all(&[up]), (String::new(), Step::More));
    }
}
