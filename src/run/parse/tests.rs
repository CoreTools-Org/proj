// summary lines of jest, vitest and pytest; each pattern is anchored so ordinary output never matches

use super::{Ev, Parser, Sev, Stream, colon_loc, count_word, diag};
use std::collections::HashSet;

#[derive(Default)]
pub struct Tests {
    failed_files: HashSet<String>,
}

fn tally<'a>(parts: impl Iterator<Item = &'a str>) -> Option<(u64, u64, u64)> {
    let (mut passed, mut failed, mut skipped, mut any) = (0, 0, 0, false);
    for part in parts {
        let Some((n, word)) = count_word(part) else {
            continue;
        };
        match word {
            "passed" => passed += n,
            "failed" | "error" | "errors" => failed += n,
            "skipped" | "todo" | "xfailed" | "xpassed" | "deselected" => skipped += n,
            _ => continue,
        }
        any = true;
    }
    any.then_some((passed, failed, skipped))
}

impl Parser for Tests {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        let t = l.trim();
        let counted = if let Some(rest) = t.strip_prefix("Tests:") {
            tally(rest.split(','))
        } else if let Some(rest) = t.strip_prefix("Tests ") {
            tally(rest.split(['|', ',', '(', ')']))
        } else if t.starts_with('=') || t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            let inner = t.trim_matches(['=', ' ']);
            match inner.rsplit_once(" in ") {
                Some((counts, secs)) if secs.ends_with('s') || secs.contains("0:") => {
                    tally(counts.split(','))
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some((passed, failed, skipped)) = counted {
            out.push(Ev::Tests {
                passed,
                failed,
                skipped,
            });
            return;
        }
        if let Some(rest) = t.strip_prefix("FAIL ")
            && let Some(file) = rest.split_whitespace().next()
            && (file.contains('/') || file.contains('.'))
            && self.failed_files.insert(file.to_owned())
        {
            out.push(diag(
                Sev::Error,
                &format!("{file} failed"),
                Some(file),
                None,
                None,
            ));
            return;
        }
        if let Some(loc) = colon_loc(l)
            && loc.file.ends_with(".py")
            && (loc.rest.contains("Error")
                || loc.rest.contains("Exception")
                || loc.rest.starts_with("assert"))
        {
            out.push(diag(
                Sev::Error,
                loc.rest,
                Some(loc.file),
                Some(loc.line),
                loc.col,
            ));
        }
    }
}

#[cfg(test)]
mod cases {
    use super::super::fixture::{diags, run};
    use super::*;

    #[test]
    fn jest_summary_line() {
        let evs = run(
            &mut Tests::default(),
            "Tests:       1 failed, 2 skipped, 5 passed, 8 total\nTest Suites: 1 failed, 1 total\n",
        );
        assert_eq!(
            evs,
            vec![Ev::Tests {
                passed: 5,
                failed: 1,
                skipped: 2
            }]
        );
    }

    #[test]
    fn vitest_summary_line() {
        let evs = run(
            &mut Tests::default(),
            " Test Files  1 failed | 1 passed (2)\n      Tests  1 failed | 5 passed | 2 skipped (8)\n",
        );
        assert_eq!(
            evs,
            vec![Ev::Tests {
                passed: 5,
                failed: 1,
                skipped: 2
            }]
        );
    }

    #[test]
    fn pytest_summary_with_and_without_rules() {
        let evs = run(
            &mut Tests::default(),
            "=========== 1 failed, 5 passed, 2 skipped in 0.12s ===========\n3 passed in 0.02s\n",
        );
        assert_eq!(
            evs,
            vec![
                Ev::Tests {
                    passed: 5,
                    failed: 1,
                    skipped: 2
                },
                Ev::Tests {
                    passed: 3,
                    failed: 0,
                    skipped: 0
                }
            ]
        );
    }

    #[test]
    fn jest_and_vitest_failures_name_the_file_once() {
        let log = " FAIL  src/a.test.ts\n  ● suite > case\n\nSummary of all failing tests\n FAIL  src/a.test.ts\n FAIL  src/b.test.ts > suite > case\n";
        let d = diags(&run(&mut Tests::default(), log));
        assert_eq!(
            d,
            vec![
                (
                    Sev::Error,
                    "src/a.test.ts failed".into(),
                    Some("src/a.test.ts".into()),
                    None,
                    None
                ),
                (
                    Sev::Error,
                    "src/b.test.ts failed".into(),
                    Some("src/b.test.ts".into()),
                    None,
                    None
                ),
            ]
        );
    }

    #[test]
    fn pytest_tracebacks_give_a_location() {
        let d = diags(&run(
            &mut Tests::default(),
            "tests/test_x.py:12: AssertionError\ntests/test_x.py:3: in helper\n",
        ));
        assert_eq!(
            d,
            vec![(
                Sev::Error,
                "AssertionError".into(),
                Some("tests/test_x.py".into()),
                Some(12),
                None
            )]
        );
    }

    #[test]
    fn ordinary_output_is_ignored() {
        let log =
            "5 files changed\nTests are running\nFAIL\n2 errors in the config file\nbuilt in 3s\n";
        assert!(run(&mut Tests::default(), log).is_empty());
    }
}
