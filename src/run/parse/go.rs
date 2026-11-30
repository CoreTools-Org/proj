use super::{Ev, Parser, Sev, Stream, colon_loc, diag};

#[derive(Default)]
pub struct Go {
    cached: u64,
    fresh: u64,
    passed: u64,
    failed: u64,
    skipped: u64,
}

impl Go {
    fn package(&mut self, rest: &str, out: &mut Vec<Ev>) {
        let mut cols = rest.split_whitespace();
        let Some(pkg) = cols.next() else { return };
        out.push(Ev::Phase("Testing".into()));
        out.push(Ev::Unit(pkg.to_owned()));
        if rest.contains("(cached)") {
            self.cached += 1;
        } else {
            self.fresh += 1;
        }
        out.push(Ev::Cache {
            tool: "go",
            hits: self.cached,
            misses: self.fresh,
        });
    }
}

impl Parser for Go {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        if let Some(pkg) = l.strip_prefix("# ") {
            out.push(Ev::Phase("Compiling".into()));
            out.push(Ev::Unit(
                pkg.split_whitespace().next().unwrap_or(pkg).to_owned(),
            ));
            return;
        }
        if let Some(rest) = l.strip_prefix("ok")
            && rest.starts_with(char::is_whitespace)
        {
            self.package(rest, out);
            return;
        }
        if l.starts_with("FAIL") && l.contains('\t') {
            if let Some(pkg) = l.split_whitespace().nth(1) {
                out.push(Ev::Unit(pkg.to_owned()));
            }
            return;
        }
        if l.starts_with("go: downloading ") {
            out.push(Ev::Phase("Downloading".into()));
            return;
        }
        for (prefix, which) in [("--- PASS: ", 0), ("--- FAIL: ", 1), ("--- SKIP: ", 2)] {
            if let Some(rest) = l.strip_prefix(prefix) {
                match which {
                    0 => self.passed += 1,
                    1 => {
                        self.failed += 1;
                        let name = rest.split_whitespace().next().unwrap_or(rest);
                        out.push(diag(
                            Sev::Error,
                            &format!("{name} failed"),
                            None,
                            None,
                            None,
                        ));
                    }
                    _ => self.skipped += 1,
                }
                out.push(Ev::Tests {
                    passed: self.passed,
                    failed: self.failed,
                    skipped: self.skipped,
                });
                return;
            }
        }
        // indented file:line output belongs to a running test, not to the build
        if !l.starts_with(char::is_whitespace)
            && let Some(loc) = colon_loc(l.trim_start_matches("vet: "))
            && loc.file.ends_with(".go")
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
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    const BUILD: &str = "\
go: downloading github.com/x/y v1.2.3
# example.com/app/cmd
cmd/main.go:12:5: undefined: foo
./util/util.go:7:2: \"os\" imported and not used
FAIL\texample.com/app/cmd [build failed]
";

    #[test]
    fn build_errors_have_locations() {
        let evs = run(&mut Go::default(), BUILD);
        assert!(evs.contains(&Ev::Unit("example.com/app/cmd".into())));
        assert!(evs.contains(&Ev::Phase("Downloading".into())));
        let d = diags(&evs);
        assert_eq!(
            d,
            vec![
                (
                    Sev::Error,
                    "undefined: foo".into(),
                    Some("cmd/main.go".into()),
                    Some(12),
                    Some(5)
                ),
                (
                    Sev::Error,
                    "\"os\" imported and not used".into(),
                    Some("./util/util.go".into()),
                    Some(7),
                    Some(2)
                ),
            ]
        );
    }

    const TEST: &str = "\
ok  \texample.com/app/a\t0.012s
ok  \texample.com/app/b\t(cached)
--- FAIL: TestBroken (0.00s)
    broken_test.go:23: expected 1, got 2
FAIL
FAIL\texample.com/app/c\t0.020s
";

    #[test]
    fn package_results_count_cache_hits() {
        let evs = run(&mut Go::default(), TEST);
        let caches: Vec<&Ev> = evs
            .iter()
            .filter(|e| matches!(e, Ev::Cache { .. }))
            .collect();
        assert_eq!(
            caches,
            vec![
                &Ev::Cache {
                    tool: "go",
                    hits: 0,
                    misses: 1
                },
                &Ev::Cache {
                    tool: "go",
                    hits: 1,
                    misses: 1
                }
            ]
        );
    }

    #[test]
    fn failed_tests_are_errors_and_indented_output_is_not() {
        let evs = run(&mut Go::default(), TEST);
        let d = diags(&evs);
        assert_eq!(
            d,
            vec![(Sev::Error, "TestBroken failed".into(), None, None, None)]
        );
        assert!(evs.contains(&Ev::Tests {
            passed: 0,
            failed: 1,
            skipped: 0
        }));
    }

    #[test]
    fn verbose_runs_count_passes_and_skips() {
        let evs = run(
            &mut Go::default(),
            "--- PASS: TestA (0.00s)\n--- PASS: TestB (0.00s)\n--- SKIP: TestC (0.00s)\n    --- PASS: TestB/sub (0.00s)\n",
        );
        assert_eq!(
            evs.last(),
            Some(&Ev::Tests {
                passed: 2,
                failed: 0,
                skipped: 1
            })
        );
    }
}
