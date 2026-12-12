// suggested changes from review comments: finding them and turning one into a patch for the working tree
use super::forge::model::Thread;
use std::path::{Component, Path};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub path: String,
    // 1-based inclusive range of the lines the suggestion replaces
    pub start: u32,
    pub end: u32,
    pub lines: Vec<String>,
    // the text those lines had when the review was written
    pub expect: Vec<String>,
    pub author: String,
}

// the contents of every ```suggestion fence in a comment
pub fn blocks(body: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut open: Option<usize> = None;
    let mut buf: Vec<String> = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        let ticks = t.chars().take_while(|c| *c == '`').count();
        match open {
            None => {
                if ticks >= 3 && t[ticks..].trim() == "suggestion" {
                    open = Some(ticks);
                    buf.clear();
                }
            }
            Some(n) => {
                if ticks >= n && ticks == t.chars().count() {
                    out.push(std::mem::take(&mut buf));
                    open = None;
                } else {
                    buf.push(line.to_owned());
                }
            }
        }
    }
    out
}

// the new-side text of lines start..=end, read from a review comment's diff hunk
pub fn expected_from_hunk(hunk: &str, start: u32, end: u32) -> Option<Vec<String>> {
    let mut lines = hunk.lines();
    let head = lines.next()?;
    let plus = head.split_whitespace().find(|w| w.starts_with('+'))?;
    let first: u32 = plus[1..].split(',').next()?.parse().ok()?;
    let mut at = first;
    let mut seen: Vec<(u32, String)> = Vec::new();
    for l in lines {
        match l.chars().next() {
            Some('+' | ' ') => {
                seen.push((at, l[1..].to_owned()));
                at += 1;
            }
            Some('-' | '\\') => {}
            None => {
                seen.push((at, String::new()));
                at += 1;
            }
            _ => {}
        }
    }
    (start..=end)
        .map(|n| seen.iter().find(|(i, _)| *i == n).map(|(_, t)| t.clone()))
        .collect()
}

// suggestions of a thread that can still be placed; outdated threads have none
pub fn of_thread(t: &Thread) -> Vec<Suggestion> {
    let (Some(end), false) = (t.line, t.outdated) else {
        return Vec::new();
    };
    let start = t.start_line.unwrap_or(end).min(end);
    let expect = expected_from_hunk(&t.hunk, start, end).unwrap_or_default();
    let mut out = Vec::new();
    for c in &t.comments {
        for b in blocks(&c.body) {
            out.push(Suggestion {
                path: t.path.clone(),
                start,
                end,
                lines: b,
                expect: expect.clone(),
                author: c.author.clone(),
            });
        }
    }
    out
}

// a repository-relative path that stays inside the repository
pub fn check_path(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    let bad = path.is_empty()
        || path.starts_with('-')
        || path.chars().any(char::is_control)
        || p.is_absolute()
        || p.components().any(|c| !matches!(c, Component::Normal(_)));
    // a newline would start a new header line in the patch, so the path is shown escaped, never raw
    if bad {
        Err(format!("unsafe path {path:?}"))
    } else {
        Ok(())
    }
}

// when `expect` is given the lines must match it, here or at the one place it occurs
pub fn build_patch(
    path: &str,
    text: &str,
    start: u32,
    end: u32,
    repl: &[String],
    expect: &[String],
) -> Result<String, String> {
    if start == 0 || end < start {
        return Err("the suggestion has no line range".to_owned());
    }
    let crlf = text.contains("\r\n");
    let ends_nl = text.ends_with('\n');
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if ends_nl || text.is_empty() {
        lines.pop();
    }
    let total = lines.len();
    let mut s0 = (start - 1) as usize;
    let mut k = (end - start + 1) as usize;
    if !expect.is_empty() {
        let fits = |i: usize| {
            i + expect.len() <= total
                && lines[i..i + expect.len()]
                    .iter()
                    .zip(expect)
                    .all(|(a, b)| *a == b.as_str())
        };
        if !fits(s0) {
            let hits: Vec<usize> = (0..total).filter(|i| fits(*i)).collect();
            match hits.as_slice() {
                [one] => s0 = *one,
                _ => {
                    return Err(
                        "the file no longer matches the lines that were reviewed".to_owned()
                    );
                }
            }
        }
        k = expect.len();
    }
    if s0 + k > total {
        return Err("the reviewed lines are past the end of the file".to_owned());
    }
    if !ends_nl && s0 + k == total {
        return Err(
            "the file has no final newline, so this suggestion cannot be patched".to_owned(),
        );
    }
    if lines[s0..s0 + k]
        .iter()
        .zip(repl)
        .filter(|(a, b)| **a == b.as_str())
        .count()
        == k
        && repl.len() == k
    {
        return Err("the file already has this change".to_owned());
    }
    let before = s0.min(3);
    let mut after = (total - (s0 + k)).min(3);
    if !ends_nl && s0 + k + after == total {
        after -= 1;
    }
    let eol = if crlf { "\r\n" } else { "\n" };
    let old_start = s0 - before + 1;
    let (old_n, new_n) = (before + k + after, before + repl.len() + after);
    let new_start = if new_n == 0 { 0 } else { old_start };
    let mut p =
        format!("--- a/{path}\n+++ b/{path}\n@@ -{old_start},{old_n} +{new_start},{new_n} @@\n");
    let mut line = |sign: char, l: &str| {
        p.push(sign);
        p.push_str(l);
        p.push_str(eol);
    };
    for l in &lines[s0 - before..s0] {
        line(' ', l);
    }
    for l in &lines[s0..s0 + k] {
        line('-', l);
    }
    for l in repl {
        line('+', l);
    }
    for l in &lines[s0 + k..s0 + k + after] {
        line(' ', l);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::forge::model::ThreadComment;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn fences_are_found_in_order_and_longer_fences_close_on_their_own_length() {
        let body = "fix:\n```suggestion\nlet a = 1;\n```\ntext\n````suggestion\n```inner```\n````\n```rust\nnot one\n```\n```suggestion\n```";
        assert_eq!(
            blocks(body),
            vec![v(&["let a = 1;"]), v(&["```inner```"]), v(&[])]
        );
        assert!(blocks("no fences").is_empty());
    }

    const HUNK: &str = "@@ -8,4 +10,5 @@ fn dial\n ctx a\n-old gone\n+added b\n+added c\n ctx d";

    #[test]
    fn the_hunk_gives_the_new_side_text_of_a_range() {
        assert_eq!(
            expected_from_hunk(HUNK, 11, 12),
            Some(v(&["added b", "added c"]))
        );
        assert_eq!(expected_from_hunk(HUNK, 10, 10), Some(v(&["ctx a"])));
        assert_eq!(expected_from_hunk(HUNK, 20, 20), None);
        assert_eq!(expected_from_hunk("", 1, 1), None);
    }

    fn thread(line: Option<u32>, outdated: bool) -> Thread {
        Thread {
            id: "T".into(),
            path: "src/a.rs".into(),
            line,
            start_line: Some(11),
            resolved: false,
            outdated,
            hunk: HUNK.into(),
            comments: vec![
                ThreadComment {
                    author: "ana".into(),
                    body: "```suggestion\nx\n```".into(),
                    created: 0,
                    url: String::new(),
                },
                ThreadComment {
                    author: "bo".into(),
                    body: "thanks".into(),
                    created: 0,
                    url: String::new(),
                },
            ],
        }
    }

    #[test]
    fn a_thread_yields_placed_suggestions_unless_it_is_outdated() {
        let s = of_thread(&thread(Some(12), false));
        assert_eq!(s.len(), 1);
        assert_eq!(
            (s[0].start, s[0].end, s[0].author.as_str()),
            (11, 12, "ana")
        );
        assert_eq!(s[0].expect, v(&["added b", "added c"]));
        assert!(of_thread(&thread(Some(12), true)).is_empty());
        assert!(of_thread(&thread(None, false)).is_empty());
    }

    #[test]
    fn paths_must_stay_inside_the_repository() {
        for ok in ["a.rs", "src/a b.rs"] {
            assert!(check_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "-rf",
            "a\0b",
            "a\nb",
            "a\rb",
            "a\tb",
            "a\u{1b}[2Jb",
            "a\u{85}b",
        ] {
            assert!(check_path(bad).is_err(), "{bad:?}");
            assert!(
                !check_path(bad)
                    .unwrap_err()
                    .contains(['\n', '\r', '\u{1b}']),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_patch_replaces_the_range_with_three_lines_of_context() {
        let text = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let p = build_patch(
            "f.txt",
            text,
            4,
            5,
            &v(&["four", "five", "extra"]),
            &v(&["4", "5"]),
        )
        .unwrap();
        assert_eq!(
            p,
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,8 +1,9 @@\n 1\n 2\n 3\n-4\n-5\n+four\n+five\n+extra\n 6\n 7\n 8\n"
        );
    }

    #[test]
    fn a_range_at_the_file_start_has_no_leading_context_and_a_deletion_is_allowed() {
        let p = build_patch("f", "a\nb\nc\n", 1, 1, &[], &[]).unwrap();
        assert_eq!(p, "--- a/f\n+++ b/f\n@@ -1,3 +1,2 @@\n-a\n b\n c\n");
        let only = build_patch("f", "a\n", 1, 1, &[], &[]).unwrap();
        assert!(only.contains("@@ -1,1 +0,0 @@"), "{only}");
    }

    #[test]
    fn the_reviewed_text_is_searched_for_when_the_lines_moved() {
        let text = "x\nx\nneedle\nx\n";
        let p = build_patch("f", text, 1, 1, &v(&["pin"]), &v(&["needle"])).unwrap();
        assert!(p.contains("-needle\n+pin\n"), "{p}");
        let twice = "needle\nneedle\nz\n";
        assert!(build_patch("f", twice, 3, 3, &v(&["pin"]), &v(&["needle"])).is_err());
        assert!(build_patch("f", "a\n", 1, 1, &v(&["b"]), &v(&["zzz"])).is_err());
    }

    #[test]
    fn crlf_files_keep_their_line_endings_and_unchanged_or_unpatchable_input_is_refused() {
        let p = build_patch("f", "a\r\nb\r\nc\r\n", 2, 2, &v(&["B"]), &v(&["b"])).unwrap();
        assert!(p.contains(" a\r\n-b\r\n+B\r\n c\r\n"), "{p:?}");
        assert!(build_patch("f", "a\nb\n", 2, 2, &v(&["b"]), &v(&["b"])).is_err());
        assert!(build_patch("f", "a\nb", 2, 2, &v(&["c"]), &[]).is_err());
        assert!(build_patch("f", "a\n", 5, 5, &v(&["c"]), &[]).is_err());
        assert!(build_patch("f", "a\n", 0, 1, &v(&["c"]), &[]).is_err());
        let p = build_patch("f", "a\nb\nc", 1, 1, &v(&["A"]), &[]).unwrap();
        assert!(
            p.ends_with("-a\n+A\n b\n"),
            "the last line without a newline is left out of the context: {p}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_worker_applies_a_suggestion_to_the_working_tree() {
        use crate::git::{Git, GitReq, GitResp};
        if !std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("proj-suggest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(init.status.success());
        std::fs::write(dir.join("f.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let mut git = Git::new(dir.clone());
        let req = GitReq::ApplySuggestion {
            path: "f.txt".into(),
            start: 2,
            end: 3,
            lines: v(&["TWO"]),
            expect: v(&["two", "three"]),
        };
        assert!(matches!(
            git.handle(req),
            GitResp::Done {
                op: "suggestion",
                ..
            }
        ));
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "one\nTWO\nfour\n"
        );
        let bad = GitReq::ApplySuggestion {
            path: "../f.txt".into(),
            start: 1,
            end: 1,
            lines: v(&["x"]),
            expect: vec![],
        };
        assert!(matches!(
            git.handle(bad),
            GitResp::Failed {
                op: "suggestion",
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
