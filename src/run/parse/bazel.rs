use super::{Ev, Parser, Sev, Stream, colon_loc, count_word, diag};

#[derive(Default)]
pub struct Bazel {
    passed: u64,
    failed: u64,
}

fn num(s: &str) -> Option<u64> {
    s.trim().replace(',', "").parse().ok()
}

// `[12 / 98] Compiling foo.cc; 3s linux-sandbox` into the counts and the action text
fn progress(l: &str) -> Option<(u64, u64, &str)> {
    let inner = l.strip_prefix('[')?;
    let (counts, rest) = inner.split_once(']')?;
    let (a, b) = counts.split_once(" / ")?;
    Some((
        num(a)?,
        num(b)?,
        rest.trim().split(';').next().unwrap_or("").trim(),
    ))
}

// `INFO: 100 processes: 40 remote cache hit, 3 internal, 57 linux-sandbox.`
fn processes(rest: &str) -> Option<(u64, u64)> {
    let (total, kinds) = rest.split_once(" process")?;
    let total = num(total)?;
    let kinds = kinds.split_once(": ")?.1.trim_end_matches('.');
    let (mut hits, mut internal) = (0, 0);
    for part in kinds.split(", ") {
        match count_word(part) {
            Some((n, "remote cache hit" | "disk cache hit")) => hits += n,
            Some((n, "internal")) => internal += n,
            _ => {}
        }
    }
    Some((hits, total.saturating_sub(hits + internal)))
}

impl Parser for Bazel {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        if let Some((done, total, what)) = progress(l) {
            out.push(Ev::Phase("Building".into()));
            if !what.is_empty() {
                out.push(Ev::Unit(what.to_owned()));
            }
            out.push(Ev::Progress {
                done,
                total: Some(total),
            });
            return;
        }
        if let Some(rest) = l.strip_prefix("INFO: ") {
            if let Some((hits, misses)) = processes(rest) {
                out.push(Ev::Cache {
                    tool: "bazel",
                    hits,
                    misses,
                });
            } else if rest.starts_with("Build completed")
                || rest.starts_with("Build did NOT complete")
            {
                out.push(Ev::Phase(rest.split(',').next().unwrap_or(rest).to_owned()));
            }
            return;
        }
        for (prefix, sev) in [("ERROR: ", Sev::Error), ("WARNING: ", Sev::Warning)] {
            if let Some(rest) = l.strip_prefix(prefix) {
                match colon_loc(rest) {
                    Some(loc) => {
                        out.push(diag(sev, loc.rest, Some(loc.file), Some(loc.line), loc.col))
                    }
                    None if sev == Sev::Error => out.push(diag(sev, rest, None, None, None)),
                    None => {}
                }
                return;
            }
        }
        let t = l.trim_start();
        if t.starts_with("//")
            && let Some((target, status)) = t.split_once(' ')
        {
            let status = status.trim_start();
            if status.starts_with("PASSED") || status.contains("(cached) PASSED") {
                self.passed += 1;
            } else if status.starts_with("FAILED") || status.starts_with("TIMEOUT") {
                self.failed += 1;
                out.push(diag(
                    Sev::Error,
                    &format!("{target} failed"),
                    None,
                    None,
                    None,
                ));
            } else {
                return;
            }
            out.push(Ev::Tests {
                passed: self.passed,
                failed: self.failed,
                skipped: 0,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    const LOG: &str = "\
[1 / 98] Compiling src/a.cc; 0s linux-sandbox
[1,234 / 5,678] 4 actions running
INFO: 100 processes: 40 remote cache hit, 3 internal, 57 linux-sandbox.
ERROR: /work/pkg/BUILD:12:5: Compiling pkg/b.cc failed: (Exit 1)
WARNING: /work/pkg/BUILD:3:1: target is deprecated
WARNING: Download from https://x failed
INFO: Build did NOT complete successfully
//pkg:a_test                                                    (cached) PASSED in 0.1s
//pkg:b_test                                                             FAILED in 0.3s
";

    #[test]
    fn progress_lines_carry_counts_and_action() {
        let evs = run(&mut Bazel::default(), LOG);
        assert!(evs.contains(&Ev::Progress {
            done: 1,
            total: Some(98)
        }));
        assert!(evs.contains(&Ev::Unit("Compiling src/a.cc".into())));
        assert!(evs.contains(&Ev::Progress {
            done: 1234,
            total: Some(5678)
        }));
    }

    #[test]
    fn process_summary_gives_cache_hits_and_misses() {
        let evs = run(&mut Bazel::default(), LOG);
        assert!(evs.contains(&Ev::Cache {
            tool: "bazel",
            hits: 40,
            misses: 57
        }));
    }

    #[test]
    fn errors_and_located_warnings_are_reported() {
        let d = diags(&run(&mut Bazel::default(), LOG));
        assert_eq!(
            d[0],
            (
                Sev::Error,
                "Compiling pkg/b.cc failed: (Exit 1)".into(),
                Some("/work/pkg/BUILD".into()),
                Some(12),
                Some(5)
            )
        );
        assert_eq!(d[1].0, Sev::Warning);
        assert_eq!(
            d[2],
            (Sev::Error, "//pkg:b_test failed".into(), None, None, None)
        );
        assert_eq!(d.len(), 3);
    }

    #[test]
    fn test_targets_are_counted() {
        let evs = run(&mut Bazel::default(), LOG);
        assert_eq!(
            evs.last(),
            Some(&Ev::Tests {
                passed: 1,
                failed: 1,
                skipped: 0
            })
        );
        assert!(evs.contains(&Ev::Phase("Build did NOT complete successfully".into())));
    }
}
