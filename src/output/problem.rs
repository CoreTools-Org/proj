// the one shape every failure and notice takes: a headline, dim detail lines and a hint
use super::layout::{INDENT, rich, spaces, wrap_words};
use super::style::Line;
use super::{Mark, Out};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Problem {
    pub headline: String,
    pub detail: Vec<String>,
    pub hint: Option<String>,
}

const HINT_VERBS: [&str; 12] = [
    "run", "use", "pass", "fix", "install", "enable", "set", "give", "choose", "check", "try",
    "upgrade",
];

fn is_hint(s: &str) -> bool {
    s.split_whitespace()
        .next()
        .is_some_and(|w| HINT_VERBS.contains(&w.to_ascii_lowercase().as_str()))
}

impl Problem {
    // the first line is the headline, a trailing "; run ..." clause or a later imperative line is the hint
    pub fn parse(msg: &str) -> Self {
        let mut lines = msg.lines().map(str::trim).filter(|l| !l.is_empty());
        let first = lines.next().unwrap_or("");
        let (headline, mut hint) = match first.rsplit_once("; ") {
            Some((head, tail)) if is_hint(tail) => (head.to_owned(), Some(tail.to_owned())),
            _ => (first.to_owned(), None),
        };
        let mut detail = Vec::new();
        for l in lines {
            if hint.is_none() && is_hint(l) {
                hint = Some(l.to_owned());
            } else {
                detail.push(l.to_owned());
            }
        }
        Self {
            headline,
            detail,
            hint,
        }
    }
}

// the block as lines: glyph and headline, detail under the headline, the hint last
pub fn lines(out: &Out, mark: Mark, p: &Problem) -> Vec<Line> {
    let t = &out.theme;
    let body = out.width.saturating_sub(INDENT + 2).max(20);
    let hang = || Line::new().plain(spaces(INDENT + 2));
    let mut v = Vec::new();
    for (i, text) in wrap_words(&p.headline, body).into_iter().enumerate() {
        let l = if i == 0 {
            Line::new()
                .plain(spaces(INDENT))
                .segs([out.mark(mark)])
                .plain(" ")
        } else {
            hang()
        };
        v.push(l.segs(rich(&text, t.bold, t.accent)));
    }
    for d in &p.detail {
        for text in wrap_words(d, body) {
            v.push(hang().s(text, t.dim));
        }
    }
    if let Some(h) = &p.hint {
        for (i, text) in wrap_words(h, body.saturating_sub(2))
            .into_iter()
            .enumerate()
        {
            let lead = if i == 0 {
                out.glyphs.pointer.to_owned()
            } else {
                " ".to_owned()
            };
            v.push(
                hang()
                    .s(lead, t.dim)
                    .plain(" ")
                    .segs(rich(&text, t.text, t.accent)),
            );
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trailing_run_clause_becomes_the_hint() {
        let p = Problem::parse("not signed in; run `proj login`");
        assert_eq!(p.headline, "not signed in");
        assert_eq!(p.hint.as_deref(), Some("run `proj login`"));
        assert!(p.detail.is_empty());
    }

    #[test]
    fn extra_lines_are_detail_and_an_imperative_one_is_the_hint() {
        let p = Problem::parse(
            "bad value for ui.motion\nexpected one of full, reduced, off\nfix it with `proj config edit`",
        );
        assert_eq!(p.headline, "bad value for ui.motion");
        assert_eq!(p.detail, ["expected one of full, reduced, off"]);
        assert_eq!(p.hint.as_deref(), Some("fix it with `proj config edit`"));
    }

    #[test]
    fn a_message_without_a_hint_has_none() {
        let p = Problem::parse("cannot reach proj.sh: connection refused");
        assert_eq!(p.headline, "cannot reach proj.sh: connection refused");
        assert_eq!(p.hint, None);
        assert_eq!(Problem::parse(""), Problem::default());
    }

    #[test]
    fn only_an_imperative_clause_is_split_off() {
        let p = Problem::parse("a; b");
        assert_eq!((p.headline.as_str(), p.hint), ("a; b", None));
    }

    #[test]
    fn external_text_in_a_problem_carries_no_escapes() {
        let o = Out::fixed(
            80,
            crate::tui::theme::Depth::True,
            crate::tui::theme::Tone::Dark,
            true,
            crate::settings::Motion::Off,
        );
        let s =
            o.error_text("bad name \x1b[2J\u{202e}x\ndetail \x07here\nrun `proj \x1b[31mdoctor`");
        let plain = crate::output::style::strip_ansi(&s);
        assert!(
            !plain
                .chars()
                .any(|c| c != '\n' && crate::tui::view::is_hidden_char(c)),
            "{plain:?}"
        );
        assert!(
            plain.contains("bad name [2Jx") && plain.contains("detail here"),
            "{plain}"
        );
    }
}
