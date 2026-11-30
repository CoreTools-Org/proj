use super::{Ev, Parser, Sev, Stream, diag, split_loc};

#[derive(Default)]
pub struct Tsc;

// `src/a.ts(12,5): error TS2322: msg` and the pretty-off `src/a.ts:12:5 - error TS2322: msg`
fn diagnostic(l: &str) -> Option<(String, u32, Option<u32>, &str)> {
    if let Some(p) = l.find("): error TS") {
        let (file, pos) = l[..p].rsplit_once('(')?;
        let (line, col) = pos.split_once(',')?;
        return Some((
            file.to_owned(),
            line.trim().parse().ok()?,
            col.trim().parse().ok(),
            l[p + 3..].trim_start_matches("error "),
        ));
    }
    let p = l.find(" - error TS")?;
    let (file, line, col) = split_loc(&l[..p]);
    Some((file, line?, col, l[p + 3..].trim_start_matches("error ")))
}

impl Parser for Tsc {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        if let Some((file, line, col, msg)) = diagnostic(l.trim_start()) {
            out.push(diag(Sev::Error, msg, Some(file.as_str()), Some(line), col));
            return;
        }
        if l.starts_with("Found ") && (l.contains(" error") || l.contains(" errors")) {
            out.push(Ev::Phase(l.trim_end_matches('.').to_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    #[test]
    fn plain_format_has_parenthesised_positions() {
        let d = diags(&run(
            &mut Tsc,
            "src/a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\n",
        ));
        assert_eq!(
            d,
            vec![(
                Sev::Error,
                "TS2322: Type 'string' is not assignable to type 'number'.".into(),
                Some("src/a.ts".into()),
                Some(12),
                Some(5)
            )]
        );
    }

    #[test]
    fn pretty_off_format_uses_colons() {
        let d = diags(&run(
            &mut Tsc,
            "src/b.tsx:3:9 - error TS2304: Cannot find name 'x'.\n",
        ));
        assert_eq!(
            d,
            vec![(
                Sev::Error,
                "TS2304: Cannot find name 'x'.".into(),
                Some("src/b.tsx".into()),
                Some(3),
                Some(9)
            )]
        );
    }

    #[test]
    fn the_found_line_is_a_phase() {
        let evs = run(&mut Tsc, "Found 3 errors in 2 files.\nFound 1 error.\n");
        assert_eq!(
            evs,
            vec![
                Ev::Phase("Found 3 errors in 2 files".into()),
                Ev::Phase("Found 1 error".into())
            ]
        );
    }

    #[test]
    fn unrelated_lines_are_ignored() {
        assert!(
            run(
                &mut Tsc,
                "Starting compilation in watch mode...\nsrc/a.ts(1,1): warning: x\n"
            )
            .is_empty()
        );
    }
}
