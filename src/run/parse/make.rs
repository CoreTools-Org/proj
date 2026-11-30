use super::{Ev, Parser, Sev, Stream, colon_loc, diag};

#[derive(Default)]
pub struct Make;

// `make[1]: *** [Makefile:12: all] Error 2` into the message and the makefile position
fn failure(rest: &str) -> (String, Option<String>, Option<u32>) {
    if let Some(inner) = rest.strip_prefix('[')
        && let Some((target, tail)) = inner.split_once(']')
        && let Some(loc) = colon_loc(target)
    {
        let name = loc.rest.trim();
        let msg = format!("{name} failed{}", tail.trim_end_matches('.'));
        return (msg, Some(loc.file.to_owned()), Some(loc.line));
    }
    (rest.trim().to_owned(), None, None)
}

impl Parser for Make {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        if let Some(i) = l.find(": Entering directory ") {
            if l.starts_with("make") || l.starts_with("gmake") {
                let dir = l[i + ": Entering directory ".len()..]
                    .trim()
                    .trim_matches(['\'', '`', '"']);
                out.push(Ev::Phase("Building".into()));
                out.push(Ev::Unit(dir.to_owned()));
            }
            return;
        }
        if let Some(i) = l.find("*** ") {
            let (msg, file, line) = failure(&l[i + 4..]);
            out.push(diag(Sev::Error, &msg, file.as_deref(), line, None));
            return;
        }
        // cmake generators: `[ 45%] Building C object x.o`
        if let Some(rest) = l.strip_prefix('[')
            && let Some((pct, what)) = rest.split_once("%] ")
            && let Ok(done) = pct.trim().parse::<u64>()
        {
            out.push(Ev::Phase("Building".into()));
            out.push(Ev::Unit(what.trim().to_owned()));
            out.push(Ev::Progress {
                done,
                total: Some(100),
            });
            return;
        }
        if let Some(loc) = colon_loc(l.trim_start()) {
            let found = [
                ("fatal error: ", Sev::Error),
                ("error: ", Sev::Error),
                ("warning: ", Sev::Warning),
            ]
            .into_iter()
            .find_map(|(p, sev)| loc.rest.strip_prefix(p).map(|m| (sev, m)));
            if let Some((sev, msg)) = found {
                out.push(diag(sev, msg, Some(loc.file), Some(loc.line), loc.col));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    const LOG: &str = "\
make[1]: Entering directory '/work/lib'
[ 45%] Building C object x.o
src/a.c:12:5: warning: unused variable 'x' [-Wunused-variable]
src/b.c:7:1: error: expected ';' before '}' token
make[1]: *** [Makefile:12: b.o] Error 1
make: *** No rule to make target 'zzz'.  Stop.
";

    #[test]
    fn directories_and_cmake_percentages_are_progress() {
        let evs = run(&mut Make, LOG);
        assert!(evs.contains(&Ev::Unit("/work/lib".into())));
        assert!(evs.contains(&Ev::Progress {
            done: 45,
            total: Some(100)
        }));
        assert!(evs.contains(&Ev::Unit("Building C object x.o".into())));
    }

    #[test]
    fn compiler_and_make_errors_are_reported_with_positions() {
        let d = diags(&run(&mut Make, LOG));
        assert_eq!(
            d,
            vec![
                (
                    Sev::Warning,
                    "unused variable 'x' [-Wunused-variable]".into(),
                    Some("src/a.c".into()),
                    Some(12),
                    Some(5)
                ),
                (
                    Sev::Error,
                    "expected ';' before '}' token".into(),
                    Some("src/b.c".into()),
                    Some(7),
                    Some(1)
                ),
                (
                    Sev::Error,
                    "b.o failed Error 1".into(),
                    Some("Makefile".into()),
                    Some(12),
                    None
                ),
                (
                    Sev::Error,
                    "No rule to make target 'zzz'.  Stop.".into(),
                    None,
                    None,
                    None
                ),
            ]
        );
    }
}
