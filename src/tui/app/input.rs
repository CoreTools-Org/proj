// a text editor for one line or many: caret, word jumps, selection, paste and an exact terminal cursor position
use crate::tui::{
    theme::Theme,
    widgets::{put, str_width},
};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::Style,
};

const MAX_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    Idle,
    Changed,
    Submit,
    Cancel,
}

#[derive(Clone, Debug, Default)]
pub struct TextInput {
    text: String,
    // byte offset of the caret, always on a char boundary
    cur: usize,
    // the other end of the selection, when one exists
    anchor: Option<usize>,
    multi: bool,
    scroll_x: usize,
    scroll_y: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Other,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Other
    }
}

fn cw(c: char) -> usize {
    let mut b = [0u8; 4];
    str_width(c.encode_utf8(&mut b))
}

impl TextInput {
    pub fn single() -> Self {
        Self::default()
    }

    pub fn multi() -> Self {
        Self {
            multi: true,
            ..Self::default()
        }
    }

    pub fn with_text(mut self, s: &str) -> Self {
        self.set_text(s);
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_text(&mut self, s: &str) {
        self.text = self.clean(s);
        self.cur = self.text.len();
        self.anchor = None;
        self.scroll_x = 0;
        self.scroll_y = 0;
    }

    pub fn cursor(&self) -> usize {
        self.cur
    }

    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.cur).then(|| (a.min(self.cur), a.max(self.cur)))
    }

    fn clean(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '\n' if self.multi => out.push('\n'),
                '\r' => {}
                '\t' => out.push_str("    "),
                c if c.is_control() || crate::tui::view::is_hidden_char(c) => {
                    if c == '\n' {
                        out.push(' ');
                    }
                }
                c => out.push(c),
            }
        }
        out
    }

    fn prev(&self, from: usize) -> usize {
        let mut i = from;
        while i > 0 {
            i -= 1;
            while !self.text.is_char_boundary(i) {
                i -= 1;
            }
            let c = self.text[i..].chars().next().unwrap_or(' ');
            if cw(c) > 0 || c == '\n' {
                break;
            }
        }
        i
    }

    fn next(&self, from: usize) -> usize {
        let mut i = from;
        let mut first = true;
        for c in self.text[from..].chars() {
            if !first && cw(c) > 0 {
                break;
            }
            first = false;
            i += c.len_utf8();
        }
        i
    }

    fn word_left(&self, from: usize) -> usize {
        let mut i = from;
        while i > 0 {
            let p = self.prev(i);
            if class(self.text[p..].chars().next().unwrap_or(' ')) == Class::Space {
                i = p;
            } else {
                break;
            }
        }
        if i == 0 {
            return 0;
        }
        let k = class(self.text[self.prev(i)..].chars().next().unwrap_or(' '));
        while i > 0 {
            let p = self.prev(i);
            if class(self.text[p..].chars().next().unwrap_or(' ')) == k {
                i = p;
            } else {
                break;
            }
        }
        i
    }

    fn word_right(&self, from: usize) -> usize {
        let mut i = from;
        let Some(first) = self.text[i..].chars().next() else {
            return i;
        };
        let k = class(first);
        while let Some(c) = self.text[i..].chars().next() {
            if class(c) == k && k != Class::Space {
                i += c.len_utf8();
            } else {
                break;
            }
        }
        while let Some(c) = self.text[i..].chars().next() {
            if class(c) == Class::Space {
                i += c.len_utf8();
            } else {
                break;
            }
        }
        i
    }

    fn line_start(&self, from: usize) -> usize {
        self.text[..from].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self, from: usize) -> usize {
        self.text[from..]
            .find('\n')
            .map_or(self.text.len(), |i| from + i)
    }

    fn delete_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection() else {
            self.anchor = None;
            return false;
        };
        self.text.replace_range(a..b, "");
        self.cur = a;
        self.anchor = None;
        true
    }

    fn insert(&mut self, s: &str) -> bool {
        let s = self.clean(s);
        let had = self.delete_selection();
        if s.is_empty() {
            return had;
        }
        let room = MAX_BYTES.saturating_sub(self.text.len());
        let mut take = s.len().min(room);
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        if take == 0 {
            return had;
        }
        self.text.insert_str(self.cur, &s[..take]);
        self.cur += take;
        true
    }

    pub fn paste(&mut self, s: &str) -> Out {
        if self.insert(s) {
            Out::Changed
        } else {
            Out::Idle
        }
    }

    // moves the caret; with `extend` the selection grows from where it started
    fn go(&mut self, to: usize, extend: bool) -> Out {
        let before = (self.cur, self.anchor);
        if extend {
            self.anchor.get_or_insert(self.cur);
        } else {
            self.anchor = None;
        }
        self.cur = to;
        if (self.cur, self.anchor) == before {
            Out::Idle
        } else {
            Out::Changed
        }
    }

    fn vertical(&mut self, down: bool, extend: bool) -> Out {
        if !self.multi {
            return Out::Idle;
        }
        let ls = self.line_start(self.cur);
        let col = str_width(&self.text[ls..self.cur]);
        let target = if down {
            let le = self.line_end(self.cur);
            if le >= self.text.len() {
                return self.go(self.text.len(), extend);
            }
            le + 1
        } else {
            if ls == 0 {
                return self.go(0, extend);
            }
            self.line_start(ls - 1)
        };
        let end = self.line_end(target);
        let mut at = target;
        let mut w = 0;
        for c in self.text[target..end].chars() {
            if w + cw(c) > col {
                break;
            }
            w += cw(c);
            at += c.len_utf8();
        }
        self.go(at, extend)
    }

    pub fn key(&mut self, k: KeyEvent) -> Out {
        if k.kind == KeyEventKind::Release {
            return Out::Idle;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let edit = |changed: bool| if changed { Out::Changed } else { Out::Idle };
        match k.code {
            KeyCode::Esc if !repeat => Out::Cancel,
            KeyCode::Enter if !repeat && (!self.multi || alt) => Out::Submit,
            KeyCode::Enter if self.multi => edit(self.insert("\n")),
            KeyCode::Char('s') if ctrl && self.multi && !repeat => Out::Submit,
            KeyCode::Char('a') if ctrl => self.go(self.line_start(self.cur), shift),
            KeyCode::Char('e') if ctrl => self.go(self.line_end(self.cur), shift),
            KeyCode::Char('b') if ctrl => self.go(self.prev(self.cur), shift),
            KeyCode::Char('f') if ctrl => self.go(self.next(self.cur), shift),
            KeyCode::Char('b') if alt => self.go(self.word_left(self.cur), shift),
            KeyCode::Char('f') if alt => self.go(self.word_right(self.cur), shift),
            KeyCode::Char('w') if ctrl => {
                if self.selection().is_none() {
                    self.anchor = Some(self.word_left(self.cur));
                }
                edit(self.delete_selection())
            }
            KeyCode::Char('u') if ctrl => {
                if self.selection().is_none() {
                    self.anchor = Some(self.line_start(self.cur));
                }
                edit(self.delete_selection())
            }
            KeyCode::Char('k') if ctrl => {
                if self.selection().is_none() {
                    self.anchor = Some(self.line_end(self.cur));
                }
                edit(self.delete_selection())
            }
            KeyCode::Char('d') if alt => {
                if self.selection().is_none() {
                    self.anchor = Some(self.word_right(self.cur));
                }
                edit(self.delete_selection())
            }
            KeyCode::Char('d') if ctrl => {
                self.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE))
            }
            KeyCode::Char('c') if ctrl => Out::Idle,
            KeyCode::Char(c) if !ctrl && !alt => {
                let mut b = [0u8; 4];
                edit(self.insert(c.encode_utf8(&mut b)))
            }
            KeyCode::Backspace => {
                if self.selection().is_none() {
                    self.anchor = Some(if ctrl || alt {
                        self.word_left(self.cur)
                    } else {
                        self.prev(self.cur)
                    });
                }
                edit(self.delete_selection())
            }
            KeyCode::Delete => {
                if self.selection().is_none() {
                    self.anchor = Some(if ctrl || alt {
                        self.word_right(self.cur)
                    } else {
                        self.next(self.cur)
                    });
                }
                edit(self.delete_selection())
            }
            KeyCode::Left => {
                if let (Some((a, _)), false) = (self.selection(), shift) {
                    return self.go(if ctrl || alt { self.word_left(a) } else { a }, false);
                }
                let to = if ctrl || alt {
                    self.word_left(self.cur)
                } else {
                    self.prev(self.cur)
                };
                self.go(to, shift)
            }
            KeyCode::Right => {
                if let (Some((_, b)), false) = (self.selection(), shift) {
                    return self.go(if ctrl || alt { self.word_right(b) } else { b }, false);
                }
                let to = if ctrl || alt {
                    self.word_right(self.cur)
                } else {
                    self.next(self.cur)
                };
                self.go(to, shift)
            }
            KeyCode::Home => self.go(if ctrl { 0 } else { self.line_start(self.cur) }, shift),
            KeyCode::End => self.go(
                if ctrl {
                    self.text.len()
                } else {
                    self.line_end(self.cur)
                },
                shift,
            ),
            KeyCode::Up => self.vertical(false, shift),
            KeyCode::Down => self.vertical(true, shift),
            _ => Out::Idle,
        }
    }

    // line index and display column of the caret
    pub fn caret(&self) -> (usize, usize) {
        let ls = self.line_start(self.cur);
        (
            self.text[..ls].matches('\n').count(),
            str_width(&self.text[ls..self.cur]),
        )
    }

    fn fit(&mut self, w: usize, h: usize) {
        let (line, col) = self.caret();
        if line < self.scroll_y {
            self.scroll_y = line;
        } else if line >= self.scroll_y + h {
            self.scroll_y = line + 1 - h;
        }
        if col < self.scroll_x {
            self.scroll_x = col;
        } else if col >= self.scroll_x + w {
            self.scroll_x = col + 1 - w;
        }
        // a line that fits needs no scrolling
        let widest = self.text.split('\n').map(str_width).max().unwrap_or(0);
        if widest < w {
            self.scroll_x = 0;
        }
    }

    // draws into `area` (one row for a single line); returns the absolute cursor cell when `focused`
    pub fn draw(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        t: &Theme,
        focused: bool,
        placeholder: &str,
    ) -> Option<(u16, u16)> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let (w, h) = (
            usize::from(area.width),
            if self.multi {
                usize::from(area.height)
            } else {
                1
            },
        );
        self.fit(w, h);
        let right = area.right();
        let sel = self.selection();
        if self.text.is_empty() {
            put(buf, area.x, area.y, placeholder, right, t.faint);
        }
        let mut start = 0usize;
        for (n, line) in self.text.split('\n').enumerate() {
            let ls = start;
            start += line.len() + 1;
            if n < self.scroll_y {
                continue;
            }
            let k = n - self.scroll_y;
            if k >= h {
                break;
            }
            let y = area.y + k as u16;
            let mut col = 0usize;
            let mut at = ls;
            for c in line.chars() {
                let width = cw(c);
                let next = at + c.len_utf8();
                if col >= self.scroll_x && col + width <= self.scroll_x + w {
                    let style = if sel.is_some_and(|(a, b)| at >= a && next <= b) {
                        t.sel
                    } else {
                        t.text
                    };
                    let mut b = [0u8; 4];
                    put(
                        buf,
                        area.x + (col - self.scroll_x) as u16,
                        y,
                        c.encode_utf8(&mut b),
                        right,
                        style,
                    );
                }
                col += width;
                at = next;
            }
            // a selected line break shows as a selected cell past the end of its line
            if sel.is_some_and(|(a, b)| at >= a && at < b)
                && col >= self.scroll_x
                && col < self.scroll_x + w
            {
                put(
                    buf,
                    area.x + (col - self.scroll_x) as u16,
                    y,
                    " ",
                    right,
                    t.sel,
                );
            }
            let (cl, cc) = self.caret();
            if self.scroll_x > 0 {
                put(buf, area.x, y, "…", right, t.dim);
            }
            if col > self.scroll_x + w && !(focused && cl == n && cc + 1 >= self.scroll_x + w) {
                put(buf, right - 1, y, "…", right, t.dim);
            }
        }
        if !focused {
            return None;
        }
        let (line, col) = self.caret();
        let (x, y) = (
            area.x + (col - self.scroll_x) as u16,
            area.y + (line - self.scroll_y) as u16,
        );
        (x < right && y < area.bottom()).then_some((x, y))
    }
}

// the style of a field's label row, shared by the forms
pub fn label_style(t: &Theme, focused: bool) -> Style {
    if focused { t.accent } else { t.dim }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState};

    fn press(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn typed(i: &mut TextInput, s: &str) {
        for c in s.chars() {
            i.key(press(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    fn k(i: &mut TextInput, code: KeyCode, m: KeyModifiers) -> Out {
        i.key(press(code, m))
    }

    #[test]
    fn typing_moves_the_caret_and_backspace_respects_char_boundaries() {
        let mut i = TextInput::single();
        typed(&mut i, "héllo");
        assert_eq!((i.text(), i.cursor()), ("héllo", 6));
        k(&mut i, KeyCode::Left, KeyModifiers::NONE);
        k(&mut i, KeyCode::Left, KeyModifiers::NONE);
        k(&mut i, KeyCode::Left, KeyModifiers::NONE);
        k(&mut i, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(i.text(), "hllo");
        k(&mut i, KeyCode::End, KeyModifiers::NONE);
        k(&mut i, KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(i.cursor(), 0);
        assert_eq!(k(&mut i, KeyCode::Backspace, KeyModifiers::NONE), Out::Idle);
    }

    #[test]
    fn word_jumps_and_word_deletes_follow_classes() {
        let mut i = TextInput::single().with_text("foo bar_baz  qux.rs");
        k(&mut i, KeyCode::Left, KeyModifiers::CONTROL);
        assert_eq!(&i.text()[i.cursor()..], "rs");
        k(&mut i, KeyCode::Left, KeyModifiers::CONTROL);
        assert_eq!(&i.text()[i.cursor()..], ".rs");
        k(&mut i, KeyCode::Left, KeyModifiers::CONTROL);
        assert_eq!(&i.text()[i.cursor()..], "qux.rs");
        k(&mut i, KeyCode::Left, KeyModifiers::CONTROL);
        assert_eq!(&i.text()[i.cursor()..], "bar_baz  qux.rs");
        k(&mut i, KeyCode::Right, KeyModifiers::CONTROL);
        assert_eq!(&i.text()[i.cursor()..], "qux.rs");
        k(&mut i, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(i.text(), "foo qux.rs");
    }

    #[test]
    fn shift_selects_and_typing_replaces_the_selection() {
        let mut i = TextInput::single().with_text("hello world");
        k(&mut i, KeyCode::Home, KeyModifiers::NONE);
        for _ in 0..5 {
            k(&mut i, KeyCode::Right, KeyModifiers::SHIFT);
        }
        assert_eq!(i.selection(), Some((0, 5)));
        typed(&mut i, "J");
        assert_eq!((i.text(), i.cursor(), i.selection()), ("J world", 1, None));
        k(&mut i, KeyCode::End, KeyModifiers::SHIFT);
        assert_eq!(i.selection(), Some((1, 7)));
        k(&mut i, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!((i.cursor(), i.selection()), (1, None));
    }

    #[test]
    fn enter_submits_a_single_line_and_breaks_a_multi_line_one() {
        let mut s = TextInput::single().with_text("a");
        assert_eq!(k(&mut s, KeyCode::Enter, KeyModifiers::NONE), Out::Submit);
        assert_eq!(k(&mut s, KeyCode::Esc, KeyModifiers::NONE), Out::Cancel);
        let mut m = TextInput::multi();
        typed(&mut m, "a");
        assert_eq!(k(&mut m, KeyCode::Enter, KeyModifiers::NONE), Out::Changed);
        typed(&mut m, "b");
        assert_eq!(m.text(), "a\nb");
        assert_eq!(
            k(&mut m, KeyCode::Char('s'), KeyModifiers::CONTROL),
            Out::Submit
        );
        let rep = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..press(KeyCode::Enter, KeyModifiers::NONE)
        };
        assert_eq!(
            TextInput::single().key(rep),
            Out::Idle,
            "a held Enter never submits"
        );
    }

    #[test]
    fn paste_keeps_newlines_only_in_multi_line_fields_and_strips_controls() {
        let mut s = TextInput::single();
        s.paste("one\ntwo\x1b[31m\r");
        assert_eq!(s.text(), "one two[31m");
        let mut m = TextInput::multi();
        m.paste("one\r\ntwo");
        assert_eq!(m.text(), "one\ntwo");
        assert_eq!(m.caret(), (1, 3));
    }

    #[test]
    fn vertical_moves_keep_the_display_column() {
        let mut m = TextInput::multi().with_text("abcdef\nxy\nklmnop");
        assert_eq!(m.caret(), (2, 6));
        k(&mut m, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(m.caret(), (1, 2), "a short line clamps the column");
        k(&mut m, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(m.caret(), (0, 2));
        k(&mut m, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(m.caret(), (1, 2));
        k(&mut m, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(m.caret(), (2, 2));
        assert_eq!(
            k(
                &mut TextInput::single().with_text("a"),
                KeyCode::Up,
                KeyModifiers::NONE
            ),
            Out::Idle
        );
    }

    fn row(buf: &Buffer, y: u16, w: u16) -> String {
        (0..w).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn the_cursor_cell_tracks_the_caret_including_wide_glyphs() {
        let t = Theme::new(Depth::True);
        let a = Rect::new(2, 1, 12, 1);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 3));
        let mut i = TextInput::single().with_text("日本a");
        assert_eq!(i.draw(&mut buf, a, &t, true, ""), Some((2 + 5, 1)));
        k(&mut i, KeyCode::Left, KeyModifiers::NONE);
        k(&mut i, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(i.draw(&mut buf, a, &t, true, ""), Some((2 + 2, 1)));
        assert_eq!(
            i.draw(&mut buf, a, &t, false, ""),
            None,
            "an unfocused field has no cursor"
        );
    }

    #[test]
    fn a_long_line_scrolls_so_the_caret_stays_inside_the_field() {
        let t = Theme::new(Depth::True);
        let a = Rect::new(0, 0, 10, 1);
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        let mut i = TextInput::single().with_text("0123456789abcdefghij");
        let (x, y) = i.draw(&mut buf, a, &t, true, "").unwrap();
        assert_eq!((x, y), (9, 0));
        assert!(row(&buf, 0, 10).starts_with('…'));
        k(&mut i, KeyCode::Home, KeyModifiers::NONE);
        let (x, _) = i.draw(&mut buf, a, &t, true, "").unwrap();
        assert_eq!(x, 0);
        assert!(row(&buf, 0, 10).starts_with("012345678"));
    }

    #[test]
    fn multi_line_fields_scroll_vertically_to_the_caret_line() {
        let t = Theme::new(Depth::True);
        let a = Rect::new(0, 0, 10, 2);
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        let mut m = TextInput::multi().with_text("a\nb\nc\nd");
        assert_eq!(m.draw(&mut buf, a, &t, true, ""), Some((1, 1)));
        assert_eq!(row(&buf, 0, 1), "c");
        k(&mut m, KeyCode::Home, KeyModifiers::CONTROL);
        assert_eq!(m.draw(&mut buf, a, &t, true, ""), Some((0, 0)));
    }

    #[test]
    fn the_placeholder_shows_only_while_empty() {
        let t = Theme::new(Depth::True);
        let a = Rect::new(0, 0, 10, 1);
        let mut buf = Buffer::empty(a);
        TextInput::single().draw(&mut buf, a, &t, true, "name");
        assert!(row(&buf, 0, 10).starts_with("name"));
    }
}
