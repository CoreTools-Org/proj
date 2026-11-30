use super::{Ev, Parser, Sev, Stream, count_word, diag, split_loc};

#[derive(Default)]
pub struct Cargo {
    pending: Option<(Sev, String)>,
    units: u64,
    passed: u64,
    failed: u64,
    ignored: u64,
}

// `error[E0308]: msg` and `warning: msg`, minus the summary lines cargo prints after them
fn header(l: &str) -> Option<(Sev, String)> {
    let (sev, rest) = match (l.strip_prefix("error"), l.strip_prefix("warning")) {
        (Some(r), _) => (Sev::Error, r),
        (_, Some(r)) => (Sev::Warning, r),
        _ => return None,
    };
    let msg = match rest.strip_prefix(": ") {
        Some(m) => m,
        None if rest.starts_with('[') => rest.split_once("]: ")?.1,
        None => return None,
    };
    const SKIP: [&str; 5] = [
        "could not compile",
        "aborting due to",
        "build failed",
        "test failed",
        "failed to run",
    ];
    if SKIP.iter().any(|p| msg.starts_with(p))
        || msg.ends_with("emitted")
        || (msg.contains(" generated ") && msg.contains("warning"))
    {
        return None;
    }
    Some((sev, msg.to_owned()))
}

impl Cargo {
    fn flush(&mut self, out: &mut Vec<Ev>) {
        if let Some((sev, msg)) = self.pending.take() {
            out.push(diag(sev, &msg, None, None, None));
        }
    }

    fn unit(&mut self, phase: &str, what: &str, out: &mut Vec<Ev>) {
        self.units += 1;
        out.push(Ev::Phase(phase.to_owned()));
        out.push(Ev::Unit(what.to_owned()));
        out.push(Ev::Progress {
            done: self.units,
            total: None,
        });
    }
}

impl Parser for Cargo {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        let t = l.trim_start();
        if let Some((sev, msg)) = self.pending.take() {
            if let Some(loc) = t.strip_prefix("--> ") {
                let (file, line, col) = split_loc(loc);
                out.push(diag(sev, &msg, Some(file.as_str()), line, col));
                return;
            }
            out.push(diag(sev, &msg, None, None, None));
        }
        if let Some(h) = header(l) {
            self.pending = Some(h);
            return;
        }
        if let Some(i) = l.find("panicked at ") {
            let loc = l[i + "panicked at ".len()..].trim_end_matches(':');
            // older toolchains print the message first: panicked at 'msg', file:line:col
            let loc = loc.rsplit_once("', ").map_or(loc, |x| x.1);
            let name = l
                .strip_prefix("thread '")
                .and_then(|r| r.split_once('\''))
                .map_or("test", |(n, _)| n);
            let (file, line, col) = split_loc(loc);
            out.push(diag(
                Sev::Error,
                &format!("{name} panicked"),
                Some(file.as_str()),
                line,
                col,
            ));
            return;
        }
        if let Some(rest) = t.strip_prefix("test result: ") {
            let counts = rest.split_once(". ").map_or(rest, |x| x.1);
            for part in counts.split(';') {
                match count_word(part) {
                    Some((n, "passed")) => self.passed += n,
                    Some((n, "failed")) => self.failed += n,
                    Some((n, "ignored")) => self.ignored += n,
                    _ => {}
                }
            }
            out.push(Ev::Tests {
                passed: self.passed,
                failed: self.failed,
                skipped: self.ignored,
            });
            return;
        }
        let Some((verb, rest)) = t.split_once(' ') else {
            return;
        };
        let rest = rest.trim();
        match verb {
            "Compiling" | "Checking" | "Documenting" => {
                let what = rest
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ");
                self.unit(verb, &what, out);
            }
            "Running" => self.unit("Testing", rest.trim_matches('`'), out),
            "Doc-tests" => self.unit("Doc-tests", rest, out),
            "Finished" => out.push(Ev::Phase("Finished".into())),
            "Updating" | "Downloading" | "Downloaded" | "Locking" | "Packaging" | "Installing" => {
                out.push(Ev::Phase(verb.to_owned()));
            }
            "Building" => {
                if let Some((_, after)) = rest.split_once("] ")
                    && let Some((counts, _)) = after.split_once(':')
                    && let Some((a, b)) = counts.split_once('/')
                    && let (Ok(done), Ok(total)) = (a.trim().parse(), b.trim().parse())
                {
                    out.push(Ev::Phase("Building".into()));
                    out.push(Ev::Progress {
                        done,
                        total: Some(total),
                    });
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<Ev>) {
        self.flush(out);
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    const BUILD: &str = "\
   Compiling serde v1.0.200
   Compiling proj v0.1.0 (/work/proj)
warning: unused variable: `x`
   --> src/cli.rs:120:5
    |
120 |     let x = 1;
    |         ^ help: if this is intentional, prefix it with an underscore: `_x`
    |
    = note: `#[warn(unused_variables)]` on by default

error[E0308]: mismatched types
  --> src/net/quic.rs:44:9
   |
44 |     foo(1u8)
   |         ^^^ expected `u32`, found `u8`

warning: `proj` (bin \"proj\") generated 1 warning
error: could not compile `proj` (bin \"proj\") due to 1 previous error; 1 warning emitted
";

    #[test]
    fn compile_units_count_and_progress_follows() {
        let evs = run(&mut Cargo::default(), BUILD);
        let units: Vec<&Ev> = evs.iter().filter(|e| matches!(e, Ev::Unit(_))).collect();
        assert_eq!(
            units,
            vec![
                &Ev::Unit("serde v1.0.200".into()),
                &Ev::Unit("proj v0.1.0".into())
            ]
        );
        assert!(evs.contains(&Ev::Progress {
            done: 2,
            total: None
        }));
        assert!(evs.contains(&Ev::Phase("Compiling".into())));
    }

    #[test]
    fn diagnostics_carry_the_location_from_the_arrow_line() {
        let d = diags(&run(&mut Cargo::default(), BUILD));
        assert_eq!(
            d,
            vec![
                (
                    Sev::Warning,
                    "unused variable: `x`".into(),
                    Some("src/cli.rs".into()),
                    Some(120),
                    Some(5)
                ),
                (
                    Sev::Error,
                    "mismatched types".into(),
                    Some("src/net/quic.rs".into()),
                    Some(44),
                    Some(9)
                ),
            ]
        );
    }

    #[test]
    fn summary_lines_are_not_diagnostics() {
        let evs = run(
            &mut Cargo::default(),
            "warning: `p` (lib) generated 3 warnings\nerror: aborting due to 2 previous errors\nwarning: 3 warnings emitted\n",
        );
        assert!(diags(&evs).is_empty());
    }

    #[test]
    fn a_header_without_an_arrow_is_still_reported() {
        let d = diags(&run(
            &mut Cargo::default(),
            "error: linker `cc` not found\n   Compiling x v1\n",
        ));
        assert_eq!(
            d,
            vec![(Sev::Error, "linker `cc` not found".into(), None, None, None)]
        );
        let d = diags(&run(&mut Cargo::default(), "warning: something odd\n"));
        assert_eq!(d.len(), 1);
    }

    const TEST: &str = "\
    Finished `test` profile [unoptimized + debuginfo] target(s) in 2.31s
     Running unittests src/lib.rs (target/debug/deps/proj-1a2b)

running 3 tests
test a ... ok
test b ... FAILED

failures:

---- b stdout ----
thread 'b' panicked at src/lib.rs:12:5:
assertion failed: false

test result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s

   Doc-tests proj
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
";

    #[test]
    fn test_results_accumulate_across_binaries() {
        let evs = run(&mut Cargo::default(), TEST);
        let totals: Vec<&Ev> = evs
            .iter()
            .filter(|e| matches!(e, Ev::Tests { .. }))
            .collect();
        assert_eq!(
            totals,
            vec![
                &Ev::Tests {
                    passed: 2,
                    failed: 1,
                    skipped: 1
                },
                &Ev::Tests {
                    passed: 7,
                    failed: 1,
                    skipped: 1
                },
            ]
        );
    }

    #[test]
    fn a_panic_becomes_an_error_with_its_location() {
        let d = diags(&run(&mut Cargo::default(), TEST));
        assert_eq!(
            d,
            vec![(
                Sev::Error,
                "b panicked".into(),
                Some("src/lib.rs".into()),
                Some(12),
                Some(5)
            )]
        );
    }

    #[test]
    fn running_and_doc_tests_are_units() {
        let evs = run(&mut Cargo::default(), TEST);
        assert!(evs.contains(&Ev::Unit(
            "unittests src/lib.rs (target/debug/deps/proj-1a2b)".into()
        )));
        assert!(evs.contains(&Ev::Unit("proj".into())));
        assert!(evs.contains(&Ev::Phase("Finished".into())));
    }

    #[test]
    fn cargo_own_progress_bar_is_read_when_present() {
        let evs = run(
            &mut Cargo::default(),
            "    Building [=====>       ] 12/98: quinn, rustls\n",
        );
        assert!(evs.contains(&Ev::Progress {
            done: 12,
            total: Some(98)
        }));
    }
}
