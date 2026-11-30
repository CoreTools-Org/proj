// line parsers that turn a tool's output into structured events; unknown commands get none and only the generic highlight

use std::path::Path;

pub mod bazel;
pub mod cargo;
pub mod generic;
pub mod go;
pub mod gradle;
pub mod make;
pub mod node;
pub mod tests;
pub mod tsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sev {
    Error,
    Warning,
}

// Tests and Cache carry running totals, so a later event replaces an earlier one
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ev {
    Phase(String),
    Unit(String),
    Progress {
        done: u64,
        total: Option<u64>,
    },
    Diag {
        sev: Sev,
        msg: String,
        file: Option<String>,
        line: Option<u32>,
        col: Option<u32>,
    },
    Tests {
        passed: u64,
        failed: u64,
        skipped: u64,
    },
    Cache {
        tool: &'static str,
        hits: u64,
        misses: u64,
    },
}

pub trait Parser: Send {
    fn line(&mut self, stream: Stream, l: &str, out: &mut Vec<Ev>);
    fn finish(&mut self, _out: &mut Vec<Ev>) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Cargo,
    Node,
    Go,
    Gradle,
    Bazel,
    Make,
    Tsc,
    TestRunner,
    Other,
}

fn base(s: &str) -> &str {
    Path::new(s)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(s)
}

fn first_positional(args: &[String]) -> Option<&str> {
    args.iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('-'))
}

fn kind_of_name(name: &str) -> Option<Kind> {
    Some(match name {
        "cargo" | "fcargo" | "fclippy" => Kind::Cargo,
        "npm" | "pnpm" | "yarn" | "bun" | "npx" | "pnpx" | "bunx" => Kind::Node,
        "go" => Kind::Go,
        "gradle" | "gradlew" => Kind::Gradle,
        "bazel" | "bazelisk" => Kind::Bazel,
        "make" | "gmake" => Kind::Make,
        "tsc" => Kind::Tsc,
        "jest" | "vitest" | "pytest" | "py.test" => Kind::TestRunner,
        _ => return None,
    })
}

// the tool a command runs, looking through runners such as npx, pnpm exec, python -m and uv run
pub fn kind(argv: &[String]) -> Kind {
    let Some(first) = argv.first() else {
        return Kind::Other;
    };
    let name = base(first);
    let rest = &argv[1..];
    if let Some(k) = kind_of_name(name) {
        if k != Kind::Node {
            return k;
        }
        let runner = matches!(name, "npx" | "pnpx" | "bunx")
            || first_positional(rest).is_some_and(|a| matches!(a, "exec" | "dlx" | "x"));
        if runner {
            let skip = usize::from(!matches!(name, "npx" | "pnpx" | "bunx"));
            let inner = rest.iter().filter(|a| !a.starts_with('-')).nth(skip);
            if let Some(k) = inner.and_then(|a| kind_of_name(base(a)))
                && k != Kind::Node
            {
                return k;
            }
        }
        return Kind::Node;
    }
    if name.starts_with("python") {
        let m = rest
            .iter()
            .position(|a| a == "-m")
            .and_then(|i| rest.get(i + 1));
        if let Some(k) = m.and_then(|a| kind_of_name(a)) {
            return k;
        }
    }
    if matches!(name, "uv" | "poetry" | "pipenv" | "pdm")
        && let Some(i) = rest.iter().position(|a| a == "run")
        && let Some(k) = rest[i + 1..]
            .iter()
            .find(|a| !a.starts_with('-'))
            .and_then(|a| kind_of_name(base(a)))
    {
        return k;
    }
    Kind::Other
}

// true for subcommands that prompt, which must keep the terminal
pub fn prompts(argv: &[String]) -> bool {
    if kind(argv) != Kind::Node {
        return false;
    }
    let sub = argv.get(1..).and_then(first_positional);
    matches!(
        sub,
        Some("init" | "create" | "login" | "logout" | "adduser" | "publish" | "whoami" | "config")
    )
}

pub fn pick(argv: &[String]) -> Vec<Box<dyn Parser>> {
    match kind(argv) {
        Kind::Cargo => vec![Box::new(cargo::Cargo::default())],
        Kind::Node => vec![
            Box::new(node::Node),
            Box::new(tsc::Tsc),
            Box::new(tests::Tests::default()),
        ],
        Kind::Go => vec![Box::new(go::Go::default())],
        Kind::Gradle => vec![Box::new(gradle::Gradle::default())],
        Kind::Bazel => vec![Box::new(bazel::Bazel::default())],
        Kind::Make => vec![Box::new(make::Make)],
        Kind::Tsc => vec![Box::new(tsc::Tsc)],
        Kind::TestRunner => vec![Box::new(tests::Tests::default())],
        Kind::Other => Vec::new(),
    }
}

// a `file:line:col: rest` location at the start of a line
#[derive(Debug, PartialEq, Eq)]
pub struct Loc<'a> {
    pub file: &'a str,
    pub line: u32,
    pub col: Option<u32>,
    pub rest: &'a str,
}

fn take_num(s: &str) -> Option<(u32, &str)> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    Some((s[..n].parse().ok()?, &s[n..]))
}

pub fn colon_loc(s: &str) -> Option<Loc<'_>> {
    let b = s.as_bytes();
    let mut from = 0;
    let colon = loop {
        let p = s[from..].find(':')? + from;
        if b.get(p + 1).is_some_and(|c| c.is_ascii_digit()) {
            break p;
        }
        from = p + 1;
    };
    let file = &s[..colon];
    if file.is_empty() || file.contains(char::is_whitespace) {
        return None;
    }
    let (line, rest) = take_num(&s[colon + 1..])?;
    let (col, rest) = match rest.strip_prefix(':') {
        Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => {
            let (c, r2) = take_num(r)?;
            (Some(c), r2)
        }
        _ => (None, rest),
    };
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    Some(Loc {
        file,
        line,
        col,
        rest,
    })
}

// `file`, `file:line` or `file:line:col` with nothing after
pub fn split_loc(s: &str) -> (String, Option<u32>, Option<u32>) {
    let s = s.trim();
    if let Some((rest, last)) = s.rsplit_once(':')
        && let Ok(n2) = last.parse::<u32>()
    {
        if let Some((rest2, mid)) = rest.rsplit_once(':')
            && let Ok(n1) = mid.parse::<u32>()
        {
            return (rest2.to_owned(), Some(n1), Some(n2));
        }
        return (rest.to_owned(), Some(n2), None);
    }
    (s.to_owned(), None, None)
}

pub fn diag(sev: Sev, msg: &str, file: Option<&str>, line: Option<u32>, col: Option<u32>) -> Ev {
    Ev::Diag {
        sev,
        msg: msg.to_owned(),
        file: file.map(str::to_owned),
        line,
        col,
    }
}

// "12 passed" style pair: the leading number and the word after it
pub fn count_word(s: &str) -> Option<(u64, &str)> {
    let s = s.trim();
    let (n, w) = s.split_once(' ')?;
    Some((n.replace(',', "").parse().ok()?, w.trim()))
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;

    // runs every line of a captured log through one parser and returns all events in order
    pub fn run(p: &mut dyn Parser, log: &str) -> Vec<Ev> {
        let mut out = Vec::new();
        for l in log.lines() {
            p.line(Stream::Out, l, &mut out);
        }
        p.finish(&mut out);
        out
    }

    pub type DiagRow = (Sev, String, Option<String>, Option<u32>, Option<u32>);

    pub fn diags(evs: &[Ev]) -> Vec<DiagRow> {
        evs.iter()
            .filter_map(|e| match e {
                Ev::Diag {
                    sev,
                    msg,
                    file,
                    line,
                    col,
                } => Some((*sev, msg.clone(), file.clone(), *line, *col)),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn tools_are_recognised_through_their_runners() {
        assert_eq!(kind(&v(&["cargo", "test"])), Kind::Cargo);
        assert_eq!(kind(&v(&["fcargo", "build"])), Kind::Cargo);
        assert_eq!(kind(&v(&["fclippy", "--all-targets"])), Kind::Cargo);
        assert_eq!(pick(&v(&["fcargo", "test"])).len(), 1);
        assert_eq!(kind(&v(&["/usr/bin/go", "build"])), Kind::Go);
        assert_eq!(kind(&v(&["./gradlew", "build"])), Kind::Gradle);
        assert_eq!(kind(&v(&["npm", "run", "build"])), Kind::Node);
        assert_eq!(kind(&v(&["npx", "tsc", "--noEmit"])), Kind::Tsc);
        assert_eq!(kind(&v(&["npx", "-y", "vitest", "run"])), Kind::TestRunner);
        assert_eq!(kind(&v(&["pnpm", "exec", "jest"])), Kind::TestRunner);
        assert_eq!(kind(&v(&["bunx", "tsc"])), Kind::Tsc);
        assert_eq!(
            kind(&v(&["python3", "-m", "pytest", "-q"])),
            Kind::TestRunner
        );
        assert_eq!(kind(&v(&["uv", "run", "pytest"])), Kind::TestRunner);
        assert_eq!(kind(&v(&["bazelisk", "test", "//..."])), Kind::Bazel);
        assert_eq!(kind(&v(&["gmake", "all"])), Kind::Make);
        assert_eq!(kind(&v(&["ls", "-l"])), Kind::Other);
        assert_eq!(kind(&[]), Kind::Other);
    }

    #[test]
    fn unknown_commands_get_no_parsers() {
        assert!(pick(&v(&["ls"])).is_empty());
        assert_eq!(pick(&v(&["cargo", "build"])).len(), 1);
        assert_eq!(pick(&v(&["pnpm", "install"])).len(), 3);
    }

    #[test]
    fn prompting_subcommands_are_flagged() {
        assert!(prompts(&v(&["npm", "init"])));
        assert!(prompts(&v(&["pnpm", "-w", "create", "vite"])));
        assert!(!prompts(&v(&["npm", "run", "build"])));
        assert!(!prompts(&v(&["cargo", "init"])));
    }

    #[test]
    fn colon_locations_parse() {
        let l = colon_loc("src/a.rs:12:5: error: boom").unwrap();
        assert_eq!(
            (l.file, l.line, l.col, l.rest),
            ("src/a.rs", 12, Some(5), "error: boom")
        );
        let l = colon_loc("tests/t.py:7: AssertionError").unwrap();
        assert_eq!(
            (l.file, l.line, l.col, l.rest),
            ("tests/t.py", 7, None, "AssertionError")
        );
        let l = colon_loc("file:///p/Foo.kt:3:9 Unresolved").unwrap();
        assert_eq!(
            (l.file, l.line, l.col, l.rest),
            ("file:///p/Foo.kt", 3, Some(9), "Unresolved")
        );
        assert!(colon_loc("no location here").is_none());
        assert!(colon_loc("warning: 12:5 not a path").is_none());
        assert!(colon_loc("a b.rs:1:2: x").is_none());
    }

    #[test]
    fn split_loc_takes_what_is_there() {
        assert_eq!(
            split_loc("src/a.rs:4:9"),
            ("src/a.rs".into(), Some(4), Some(9))
        );
        assert_eq!(split_loc("src/a.rs:4"), ("src/a.rs".into(), Some(4), None));
        assert_eq!(split_loc("src/a.rs"), ("src/a.rs".into(), None, None));
    }

    #[test]
    fn count_words_ignore_thousands_separators() {
        assert_eq!(count_word(" 1,234 passed"), Some((1234, "passed")));
        assert_eq!(count_word("passed"), None);
    }
}
