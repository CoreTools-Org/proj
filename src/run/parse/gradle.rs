use super::{Ev, Parser, Sev, Stream, colon_loc, count_word, diag};

#[derive(Default)]
pub struct Gradle {
    tasks: u64,
    executed: u64,
    cached: u64,
}

impl Parser for Gradle {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        if let Some(rest) = l.strip_prefix("> Task ") {
            let mut w = rest.split_whitespace();
            let Some(task) = w.next() else { return };
            self.tasks += 1;
            match w.next() {
                Some("FROM-CACHE") => self.cached += 1,
                Some("UP-TO-DATE" | "NO-SOURCE" | "SKIPPED") => {}
                _ => self.executed += 1,
            }
            out.push(Ev::Phase("Executing".into()));
            out.push(Ev::Unit(task.to_owned()));
            out.push(Ev::Progress {
                done: self.tasks,
                total: None,
            });
            out.push(Ev::Cache {
                tool: "gradle",
                hits: self.cached,
                misses: self.executed,
            });
            return;
        }
        if l.starts_with("BUILD SUCCESSFUL") || l.starts_with("BUILD FAILED") {
            out.push(Ev::Phase(l.to_owned()));
            return;
        }
        // `12 actionable tasks: 8 executed, 3 from cache, 1 up-to-date`
        if let Some((head, counts)) = l.split_once(" actionable task")
            && head.trim().parse::<u64>().is_ok()
            && let Some((_, counts)) = counts.split_once(':')
        {
            let (mut executed, mut cached) = (0, 0);
            for part in counts.split(',') {
                match count_word(part) {
                    Some((n, "executed")) => executed = n,
                    Some((n, "from cache")) => cached = n,
                    _ => {}
                }
            }
            out.push(Ev::Cache {
                tool: "gradle",
                hits: cached,
                misses: executed,
            });
            return;
        }
        for (prefix, sev) in [("e: ", Sev::Error), ("w: ", Sev::Warning)] {
            if let Some(rest) = l.strip_prefix(prefix) {
                match colon_loc(rest) {
                    Some(loc) => {
                        let file = loc.file.strip_prefix("file://").unwrap_or(loc.file);
                        out.push(diag(sev, loc.rest, Some(file), Some(loc.line), loc.col));
                    }
                    None => out.push(diag(sev, rest, None, None, None)),
                }
                return;
            }
        }
        if let Some(loc) = colon_loc(l)
            && let Some((sev, msg)) = javac(loc.rest)
        {
            out.push(diag(sev, msg, Some(loc.file), Some(loc.line), loc.col));
        }
    }
}

fn javac(rest: &str) -> Option<(Sev, &str)> {
    if let Some(m) = rest.strip_prefix("error: ") {
        return Some((Sev::Error, m));
    }
    rest.strip_prefix("warning: ").map(|m| (Sev::Warning, m))
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    const LOG: &str = "\
> Task :app:compileKotlin FROM-CACHE
> Task :app:compileJava
> Task :app:processResources UP-TO-DATE
e: file:///work/app/src/Foo.kt:12:5 Unresolved reference: bar
w: /work/app/src/Baz.kt:3:1: unused variable
/work/app/src/Main.java:9: error: cannot find symbol
> Task :app:test FAILED

BUILD FAILED in 4s
12 actionable tasks: 8 executed, 3 from cache, 1 up-to-date
";

    #[test]
    fn tasks_are_units_with_running_cache_counts() {
        let evs = run(&mut Gradle::default(), LOG);
        let units: Vec<&Ev> = evs.iter().filter(|e| matches!(e, Ev::Unit(_))).collect();
        assert_eq!(units.len(), 4);
        assert!(evs.contains(&Ev::Cache {
            tool: "gradle",
            hits: 1,
            misses: 0
        }));
        assert!(evs.contains(&Ev::Cache {
            tool: "gradle",
            hits: 1,
            misses: 1
        }));
        assert!(evs.contains(&Ev::Progress {
            done: 4,
            total: None
        }));
    }

    #[test]
    fn the_summary_line_replaces_the_running_counts() {
        let evs = run(&mut Gradle::default(), LOG);
        assert_eq!(
            evs.last(),
            Some(&Ev::Cache {
                tool: "gradle",
                hits: 3,
                misses: 8
            })
        );
        assert!(evs.contains(&Ev::Phase("BUILD FAILED in 4s".into())));
    }

    #[test]
    fn kotlin_and_java_diagnostics_have_locations() {
        let d = diags(&run(&mut Gradle::default(), LOG));
        assert_eq!(
            d,
            vec![
                (
                    Sev::Error,
                    "Unresolved reference: bar".into(),
                    Some("/work/app/src/Foo.kt".into()),
                    Some(12),
                    Some(5)
                ),
                (
                    Sev::Warning,
                    "unused variable".into(),
                    Some("/work/app/src/Baz.kt".into()),
                    Some(3),
                    Some(1)
                ),
                (
                    Sev::Error,
                    "cannot find symbol".into(),
                    Some("/work/app/src/Main.java".into()),
                    Some(9),
                    None
                ),
            ]
        );
    }
}
