use crate::git::forge::MergeHow;
use crate::tui::widgets::str_width;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

// a text field with a byte cursor; multi-line fields keep their newlines
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextBuf {
    pub text: String,
    pub cur: usize,
    pub multi: bool,
    // first visible visual row, kept by the drawing code so the cursor stays in view
    pub scroll: usize,
}

pub struct Layout {
    pub rows: Vec<String>,
    // (visual row, display column) of the cursor
    pub cursor: (usize, usize),
}

fn cw(c: char) -> usize {
    let mut b = [0u8; 4];
    str_width(c.encode_utf8(&mut b))
}

impl TextBuf {
    pub fn new(multi: bool) -> Self {
        Self {
            multi,
            ..Self::default()
        }
    }

    pub fn with(text: &str, multi: bool) -> Self {
        let mut b = Self::new(multi);
        b.insert_str(text);
        b
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |i| at + i)
    }

    fn prev(&self) -> Option<usize> {
        self.text[..self.cur]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
    }

    fn next(&self) -> Option<usize> {
        self.text[self.cur..]
            .chars()
            .next()
            .map(|c| self.cur + c.len_utf8())
    }

    fn col(&self) -> usize {
        self.text[self.line_start(self.cur)..self.cur]
            .chars()
            .count()
    }

    // byte offset of the `col`-th char of the line starting at `start`, stopping at the line end
    fn at_col(&self, start: usize, col: usize) -> usize {
        let end = self.line_end(start);
        self.text[start..end]
            .char_indices()
            .nth(col)
            .map_or(end, |(i, _)| start + i)
    }

    pub fn insert(&mut self, c: char) {
        if c == '\r' || (c == '\n' && !self.multi) || (c.is_control() && c != '\n') {
            return;
        }
        self.text.insert(self.cur, c);
        self.cur += c.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        for c in s.replace("\r\n", "\n").chars() {
            self.insert(if c == '\t' { ' ' } else { c });
        }
    }

    pub fn backspace(&mut self) {
        if let Some(p) = self.prev() {
            self.text.replace_range(p..self.cur, "");
            self.cur = p;
        }
    }

    pub fn delete(&mut self) {
        if let Some(n) = self.next() {
            self.text.replace_range(self.cur..n, "");
        }
    }

    pub fn left(&mut self) {
        if let Some(p) = self.prev() {
            self.cur = p;
        }
    }

    pub fn right(&mut self) {
        if let Some(n) = self.next() {
            self.cur = n;
        }
    }

    pub fn home(&mut self) {
        self.cur = self.line_start(self.cur);
    }

    pub fn end(&mut self) {
        self.cur = self.line_end(self.cur);
    }

    pub fn up(&mut self) {
        let ls = self.line_start(self.cur);
        if ls == 0 {
            self.cur = 0;
            return;
        }
        let col = self.col();
        self.cur = self.at_col(self.line_start(ls - 1), col);
    }

    pub fn down(&mut self) {
        let le = self.line_end(self.cur);
        if le >= self.text.len() {
            self.cur = self.text.len();
            return;
        }
        let col = self.col();
        self.cur = self.at_col(le + 1, col);
    }

    pub fn kill_word(&mut self) {
        let head = self.text[..self.cur].trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
        if head.is_empty() || head.ends_with('\n') {
            self.backspace();
            return;
        }
        let start = head
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        self.text.replace_range(start..self.cur, "");
        self.cur = start;
    }

    pub fn kill_to_line_start(&mut self) {
        let s = self.line_start(self.cur);
        self.text.replace_range(s..self.cur, "");
        self.cur = s;
    }

    pub fn kill_to_line_end(&mut self) {
        let e = self.line_end(self.cur);
        if e == self.cur && e < self.text.len() {
            self.text.replace_range(e..e + 1, "");
        } else {
            self.text.replace_range(self.cur..e, "");
        }
    }

    // applies an editing key; false when the key means nothing to a text field
    pub fn key(&mut self, k: &KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Char('a') if ctrl => self.home(),
            KeyCode::Char('e') if ctrl => self.end(),
            KeyCode::Char('w') if ctrl => self.kill_word(),
            KeyCode::Char('u') if ctrl => self.kill_to_line_start(),
            KeyCode::Char('k') if ctrl => self.kill_to_line_end(),
            KeyCode::Char('d') if ctrl => self.delete(),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c),
            KeyCode::Enter if self.multi => self.insert('\n'),
            KeyCode::Backspace if alt => self.kill_word(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Up if self.multi => self.up(),
            KeyCode::Down if self.multi => self.down(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            _ => return false,
        }
        true
    }

    // chars in the first line, which is what a commit subject limit counts
    pub fn subject_len(&self) -> usize {
        self.text.lines().next().map_or(0, |l| l.chars().count())
    }

    // soft-wraps every line to `width` columns
    pub fn layout(&self, width: usize) -> Layout {
        let width = width.max(1);
        let mut rows: Vec<String> = Vec::new();
        let mut cursor = (0, 0);
        let mut start = 0;
        loop {
            let end = self.line_end(start);
            let line = &self.text[start..end];
            let first_row = rows.len();
            let mut row = String::new();
            let (mut w, mut row_start) = (0, start);
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (i, c) in line.char_indices() {
                let cwid = cw(c);
                if w + cwid > width && !row.is_empty() {
                    spans.push((row_start, start + i));
                    rows.push(std::mem::take(&mut row));
                    w = 0;
                    row_start = start + i;
                }
                row.push(c);
                w += cwid;
            }
            spans.push((row_start, end));
            rows.push(row);
            if (start..=end).contains(&self.cur) {
                let last = spans.len() - 1;
                for (n, (s, e)) in spans.iter().enumerate() {
                    // a cursor on a full row's edge belongs to the start of the next row
                    if self.cur < *e || n == last {
                        let col = str_width(&self.text[*s..self.cur.max(*s)]);
                        cursor = (first_row + n, col);
                        break;
                    }
                }
            }
            if end >= self.text.len() {
                break;
            }
            start = end + 1;
        }
        Layout { rows, cursor }
    }
}

pub enum Field {
    Text {
        label: String,
        buf: TextBuf,
    },
    Toggle {
        label: String,
        on: bool,
    },
    Choice {
        label: String,
        opts: Vec<String>,
        at: usize,
    },
}

impl Field {
    pub fn text(label: &str, text: &str, multi: bool) -> Self {
        Self::Text {
            label: label.to_owned(),
            buf: TextBuf::with(text, multi),
        }
    }

    pub fn toggle(label: &str, on: bool) -> Self {
        Self::Toggle {
            label: label.to_owned(),
            on,
        }
    }

    pub fn choice(label: &str, opts: &[&str], at: usize) -> Self {
        Self::Choice {
            label: label.to_owned(),
            opts: opts.iter().map(|s| (*s).to_owned()).collect(),
            at,
        }
    }
}

pub enum Purpose {
    Commit,
    NewBranch {
        from: Option<String>,
    },
    RenameBranch {
        from: String,
    },
    SetUpstream {
        branch: String,
    },
    StashPush,
    PrCreate {
        head: String,
    },
    PrReview(u64),
    PrMerge {
        n: u64,
        sha: String,
        methods: Vec<MergeHow>,
    },
    BranchFilter,
    IssueNew,
    IssueComment(u64),
    IssueLabels(u64),
    ReleaseNew {
        target: String,
    },
    ThreadReply {
        thread: String,
    },
    LogSearch,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FormOut {
    Pending,
    Close,
    Submit,
}

pub struct Form {
    pub title: String,
    pub fields: Vec<Field>,
    pub focus: usize,
    pub purpose: Purpose,
}

impl Form {
    pub fn new(title: &str, purpose: Purpose, fields: Vec<Field>) -> Self {
        Self {
            title: title.to_owned(),
            fields,
            focus: 0,
            purpose,
        }
    }

    fn has_multi(&self) -> bool {
        self.fields
            .iter()
            .any(|f| matches!(f, Field::Text { buf, .. } if buf.multi))
    }

    pub fn captures_text(&self) -> bool {
        matches!(self.fields.get(self.focus), Some(Field::Text { .. }))
    }

    pub fn text(&self, i: usize) -> &str {
        match self.fields.get(i) {
            Some(Field::Text { buf, .. }) => &buf.text,
            _ => "",
        }
    }

    pub fn on(&self, i: usize) -> bool {
        matches!(self.fields.get(i), Some(Field::Toggle { on: true, .. }))
    }

    pub fn chosen(&self, i: usize) -> usize {
        match self.fields.get(i) {
            Some(Field::Choice { at, .. }) => *at,
            _ => 0,
        }
    }

    pub fn paste(&mut self, s: &str) {
        if let Some(Field::Text { buf, .. }) = self.fields.get_mut(self.focus) {
            buf.insert_str(s);
        }
    }

    fn step(&mut self, back: bool) {
        let n = self.fields.len().max(1);
        self.focus = if back {
            (self.focus + n - 1) % n
        } else {
            (self.focus + 1) % n
        };
    }

    pub fn key(&mut self, k: &KeyEvent) -> FormOut {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => return FormOut::Close,
            KeyCode::Char('s') if ctrl => return FormOut::Submit,
            KeyCode::Tab => {
                self.step(false);
                return FormOut::Pending;
            }
            KeyCode::BackTab => {
                self.step(true);
                return FormOut::Pending;
            }
            _ => {}
        }
        let multi_form = self.has_multi();
        let last = self.fields.len().saturating_sub(1);
        let enter = k.code == KeyCode::Enter;
        let focus = self.focus;
        match self.fields.get_mut(focus) {
            Some(Field::Text { buf, .. }) => {
                if enter && !buf.multi {
                    if multi_form && focus != last {
                        self.step(false);
                        return FormOut::Pending;
                    }
                    return FormOut::Submit;
                }
                buf.key(k);
            }
            Some(Field::Toggle { on, .. }) => match k.code {
                KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right => *on = !*on,
                KeyCode::Enter if multi_form && focus != last => self.step(false),
                KeyCode::Enter => return FormOut::Submit,
                _ => {}
            },
            Some(Field::Choice { opts, at, .. }) => {
                let n = opts.len().max(1);
                match k.code {
                    KeyCode::Char(' ') | KeyCode::Right => *at = (*at + 1) % n,
                    KeyCode::Left => *at = (*at + n - 1) % n,
                    KeyCode::Enter if multi_form && focus != last => self.step(false),
                    KeyCode::Enter => return FormOut::Submit,
                    _ => {}
                }
            }
            None => {}
        }
        FormOut::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn type_str(b: &mut TextBuf, s: &str) {
        for c in s.chars() {
            b.key(&ch(c));
        }
    }

    #[test]
    fn typing_and_editing_keep_the_cursor_on_char_boundaries() {
        let mut b = TextBuf::new(false);
        type_str(&mut b, "héllo ☃");
        assert_eq!(b.text, "héllo ☃");
        b.key(&key(KeyCode::Backspace, KeyModifiers::NONE));
        for _ in 0..3 {
            b.key(&key(KeyCode::Left, KeyModifiers::NONE));
        }
        b.key(&key(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(b.text, "hélo ");
        b.key(&key(KeyCode::Home, KeyModifiers::NONE));
        b.insert('>');
        assert_eq!(b.text, ">hélo ");
        b.key(&key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(b.cur, b.text.len());
    }

    #[test]
    fn a_single_line_field_refuses_newlines_and_control_characters() {
        let mut b = TextBuf::new(false);
        b.insert_str("a\nb\tc\u{1b}[31m");
        assert_eq!(b.text, "ab c[31m");
        assert!(!b.key(&key(KeyCode::Enter, KeyModifiers::NONE)));
    }

    #[test]
    fn a_multi_line_field_keeps_newlines_and_moves_by_line() {
        let mut b = TextBuf::new(true);
        type_str(&mut b, "subject");
        b.key(&key(KeyCode::Enter, KeyModifiers::NONE));
        b.key(&key(KeyCode::Enter, KeyModifiers::NONE));
        type_str(&mut b, "body text");
        assert_eq!(b.text, "subject\n\nbody text");
        assert_eq!(b.subject_len(), 7);
        b.key(&key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(&b.text[b.cur..], "\nbody text");
        b.key(&key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(b.cur, 0);
        b.key(&key(KeyCode::End, KeyModifiers::NONE));
        b.key(&key(KeyCode::Down, KeyModifiers::NONE));
        b.key(&key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            b.cur, 9,
            "the empty line resets the column, so the body line is entered at its start"
        );
    }

    #[test]
    fn up_and_down_keep_the_column_clamped_to_the_line() {
        let mut b = TextBuf::with("abcdef\nab\nabcdef", true);
        b.cur = 5;
        b.down();
        assert_eq!(b.cur, "abcdef\nab".len());
        b.down();
        assert_eq!(b.cur, "abcdef\nab\nab".len());
        b.up();
        assert_eq!(b.cur, "abcdef\nab".len());
    }

    #[test]
    fn word_and_line_kills() {
        let mut b = TextBuf::with("one two  three", false);
        b.kill_word();
        assert_eq!(b.text, "one two  ");
        b.kill_word();
        assert_eq!(b.text, "one ");
        b.kill_to_line_start();
        assert_eq!(b.text, "");
        let mut m = TextBuf::with("a\nbcd", true);
        m.cur = 3;
        m.kill_to_line_end();
        assert_eq!(m.text, "a\nb");
        m.cur = 1;
        m.kill_to_line_end();
        assert_eq!(m.text, "ab");
    }

    #[test]
    fn layout_wraps_at_the_width_and_places_the_cursor() {
        let b = TextBuf::with("abcdefgh\nij", true);
        let l = b.layout(5);
        assert_eq!(l.rows, vec!["abcde", "fgh", "ij"]);
        assert_eq!(l.cursor, (2, 2));
        let mut b2 = TextBuf::with("abcdefgh", true);
        b2.cur = 5;
        let l = b2.layout(5);
        assert_eq!(
            l.cursor,
            (1, 0),
            "the cursor at a wrap point starts the next row"
        );
        b2.cur = 0;
        assert_eq!(b2.layout(5).cursor, (0, 0));
        let empty = TextBuf::new(true).layout(10);
        assert_eq!(empty.rows, vec![""]);
        assert_eq!(empty.cursor, (0, 0));
    }

    #[test]
    fn layout_counts_wide_glyphs_by_display_width() {
        let b = TextBuf::with("日本語ab", false);
        let l = b.layout(4);
        assert_eq!(l.rows, vec!["日本", "語ab"]);
        assert_eq!(l.cursor, (1, 4));
    }

    #[test]
    fn a_form_submits_with_ctrl_s_and_closes_with_escape() {
        let mut f = Form::new(
            "t",
            Purpose::Commit,
            vec![Field::text("m", "", true), Field::toggle("amend", false)],
        );
        assert!(f.captures_text());
        assert_eq!(f.key(&ch('x')), FormOut::Pending);
        assert_eq!(f.text(0), "x");
        assert_eq!(
            f.key(&key(KeyCode::Enter, KeyModifiers::NONE)),
            FormOut::Pending
        );
        assert_eq!(f.text(0), "x\n");
        assert_eq!(
            f.key(&key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            FormOut::Submit
        );
        assert_eq!(
            f.key(&key(KeyCode::Esc, KeyModifiers::NONE)),
            FormOut::Close
        );
    }

    #[test]
    fn tab_cycles_fields_and_toggles_flip_with_space() {
        let mut f = Form::new(
            "t",
            Purpose::Commit,
            vec![
                Field::text("m", "", true),
                Field::toggle("amend", false),
                Field::toggle("sign", true),
            ],
        );
        f.key(&key(KeyCode::Tab, KeyModifiers::NONE));
        assert!(!f.captures_text());
        f.key(&ch(' '));
        assert!(f.on(1));
        f.key(&key(KeyCode::Tab, KeyModifiers::NONE));
        f.key(&key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(f.focus, 0);
        f.key(&key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(f.focus, 2);
        assert!(f.on(2));
    }

    #[test]
    fn enter_submits_a_single_line_form_and_advances_in_a_mixed_one() {
        let mut one = Form::new("t", Purpose::StashPush, vec![Field::text("m", "hi", false)]);
        assert_eq!(
            one.key(&key(KeyCode::Enter, KeyModifiers::NONE)),
            FormOut::Submit
        );
        let mut mixed = Form::new(
            "t",
            Purpose::PrReview(1),
            vec![
                Field::choice("kind", &["approve", "comment"], 0),
                Field::text("body", "", true),
            ],
        );
        assert_eq!(
            mixed.key(&key(KeyCode::Enter, KeyModifiers::NONE)),
            FormOut::Pending
        );
        assert_eq!(mixed.focus, 1);
        mixed.focus = 0;
        mixed.key(&key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(mixed.chosen(0), 1);
        mixed.key(&key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(mixed.chosen(0), 0);
    }

    #[test]
    fn paste_goes_to_the_focused_text_field_only() {
        let mut f = Form::new(
            "t",
            Purpose::Commit,
            vec![Field::text("m", "", true), Field::toggle("a", false)],
        );
        f.paste("line one\r\nline two");
        assert_eq!(f.text(0), "line one\nline two");
        f.focus = 1;
        f.paste("ignored");
        assert_eq!(f.text(0), "line one\nline two");
    }
}
