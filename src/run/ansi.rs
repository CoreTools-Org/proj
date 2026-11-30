// turns raw child output into display-safe lines: escapes stripped, a bare carriage return replaces the line

use crate::tui::{diff::LINE_CHARS_MAX, view::is_hidden_char};

// a line longer than this without a newline stops growing; the rest is dropped up to the next newline
const BUF_MAX: usize = 256 << 10;

pub fn strip(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.peek().copied() {
            Some('[') => {
                it.next();
                for n in it.by_ref() {
                    if ('\x40'..='\x7e').contains(&n) {
                        break;
                    }
                }
            }
            Some(']' | 'P' | '_' | '^' | 'X') => {
                it.next();
                while let Some(n) = it.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' {
                        if it.peek() == Some(&'\\') {
                            it.next();
                        }
                        break;
                    }
                }
            }
            Some('(' | ')' | '*' | '+') => {
                it.next();
                it.next();
            }
            Some(_) => {
                it.next();
            }
            None => {}
        }
    }
    out
}

// hidden characters dropped, tabs widened, cut at LINE_CHARS_MAX
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(LINE_CHARS_MAX + 4));
    let mut chars = 0usize;
    for c in s.chars() {
        let width = if c == '\t' {
            4
        } else if is_hidden_char(c) {
            continue;
        } else {
            1
        };
        if chars + width > LINE_CHARS_MAX {
            out.push('…');
            return out;
        }
        if c == '\t' {
            out.push_str("    ");
        } else {
            out.push(c);
        }
        chars += width;
    }
    out
}

pub fn sanitize(bytes: &[u8]) -> String {
    clean(&strip(&String::from_utf8_lossy(bytes)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Out {
    pub text: String,
    // true when a later carriage return replaced it: shown live, never kept
    pub transient: bool,
}

#[derive(Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
    cr: bool,
}

impl LineSplitter {
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Out>) {
        for &b in bytes {
            if self.cr {
                self.cr = false;
                if b == b'\n' {
                    self.emit(false, out);
                    continue;
                }
                if !self.buf.is_empty() {
                    self.emit(true, out);
                }
            }
            match b {
                b'\n' => self.emit(false, out),
                b'\r' => self.cr = true,
                _ => {
                    if self.buf.len() < BUF_MAX {
                        self.buf.push(b);
                    }
                }
            }
        }
    }

    pub fn finish(&mut self, out: &mut Vec<Out>) {
        if self.cr || !self.buf.is_empty() {
            self.cr = false;
            self.emit(false, out);
        }
    }

    fn emit(&mut self, transient: bool, out: &mut Vec<Out>) {
        out.push(Out {
            text: sanitize(&self.buf),
            transient,
        });
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(chunks: &[&[u8]]) -> Vec<Out> {
        let mut s = LineSplitter::default();
        let mut out = Vec::new();
        for c in chunks {
            s.push(c, &mut out);
        }
        s.finish(&mut out);
        out
    }

    fn texts(v: &[Out]) -> Vec<(&str, bool)> {
        v.iter().map(|o| (o.text.as_str(), o.transient)).collect()
    }

    #[test]
    fn colour_and_cursor_sequences_are_stripped() {
        assert_eq!(strip("\x1b[31;1mred\x1b[0m ok"), "red ok");
        assert_eq!(strip("a\x1b[2K\x1b[1Gb"), "ab");
        assert_eq!(strip("\x1b]0;title\x07text"), "text");
        assert_eq!(strip("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\"), "link");
        assert_eq!(strip("\x1b(Bplain"), "plain");
        assert_eq!(strip("tail\x1b"), "tail");
    }

    #[test]
    fn carriage_return_progress_collapses_to_the_last_state() {
        let out = split(&[b"10%\r50%\r100%\ndone\n"]);
        assert_eq!(
            texts(&out),
            vec![
                ("10%", true),
                ("50%", true),
                ("100%", false),
                ("done", false)
            ]
        );
    }

    #[test]
    fn crlf_is_a_plain_line_end_even_across_chunks() {
        let out = split(&[b"one\r", b"\ntwo\r\n", b"three"]);
        assert_eq!(
            texts(&out),
            vec![("one", false), ("two", false), ("three", false)]
        );
    }

    #[test]
    fn a_trailing_line_without_newline_is_flushed() {
        assert_eq!(texts(&split(&[b"no newline"])), vec![("no newline", false)]);
        assert!(split(&[b""]).is_empty());
    }

    #[test]
    fn multibyte_characters_split_across_chunks_survive() {
        let s = "héllo\n".as_bytes();
        let out = split(&[&s[..2], &s[2..]]);
        assert_eq!(texts(&out), vec![("héllo", false)]);
    }

    #[test]
    fn long_lines_are_capped_and_hidden_characters_dropped() {
        let long = "x".repeat(LINE_CHARS_MAX + 50);
        let c = clean(&long);
        assert_eq!(c.chars().count(), LINE_CHARS_MAX + 1);
        assert!(c.ends_with('…'));
        assert_eq!(clean("a\u{202e}b\u{7}c\td"), "abc    d");
    }

    #[test]
    fn a_line_with_no_newline_stops_growing() {
        let big = vec![b'a'; BUF_MAX + 1000];
        let out = split(&[&big, b"\nnext\n"]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].text, "next");
        assert_eq!(out[0].text.chars().count(), LINE_CHARS_MAX + 1);
    }
}
