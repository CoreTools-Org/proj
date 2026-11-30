// commands proj has no parser for get no structure, only a keyword highlight on the lines it shows

use super::Sev;

pub fn severity(line: &str) -> Option<Sev> {
    let mut warn = false;
    for word in line.split(|c: char| !c.is_alphanumeric()) {
        let w = word.to_ascii_lowercase();
        if w == "error"
            || w == "fatal"
            || w == "panic"
            || w == "panicked"
            || w == "failed"
            || w == "failure"
        {
            return Some(Sev::Error);
        }
        if w == "warning" || w == "warn" || w == "deprecated" {
            warn = true;
        }
    }
    warn.then_some(Sev::Warning)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_set_the_severity() {
        assert_eq!(severity("src/a.c:1: Error: boom"), Some(Sev::Error));
        assert_eq!(severity("thread main panicked at x"), Some(Sev::Error));
        assert_eq!(severity("WARNING: disk almost full"), Some(Sev::Warning));
        assert_eq!(severity("2 tests failed, 1 warning"), Some(Sev::Error));
    }

    #[test]
    fn plain_lines_have_none_and_substrings_do_not_count() {
        assert_eq!(severity("compiling things"), None);
        assert_eq!(severity("terrorism warnings_off"), None);
        assert_eq!(severity(""), None);
    }
}
