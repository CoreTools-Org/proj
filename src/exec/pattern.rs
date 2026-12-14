//! argv-aware allow and deny patterns for remote exec.
//!
//! a pattern is split with posix quote rules only: no expansion, no variables. each token matches
//! exactly one argv element; unquoted `*` and `?` glob inside that element only, and a standalone
//! `**` token matches zero or more whole elements.
//!
//! the program token: a bare name matches only an argv[0] that named no directory and that the target
//! found through its own `PATH`. a token that spells out a path is matched against the program's
//! canonical path, symlinks resolved, and there `*` and `?` never cross a `/`: `./x` and `x/y` against
//! the part below the project root, `/x` against the whole path. a program inside the project is only
//! ever matched by a path spelled out from the root.
//!
//! pitfall: a tool that reads project files runs project content. allowing `cargo`, `npm`, `pip`,
//! `make`, `python`, `node` or `git` (whose `.git` the project may carry), or anything else that reads
//! project config, equals allow-all for anyone who can edit the project, and on a cloud project for the
//! server, which can change the synced files. the allow-list and the deny rules are defence in depth,
//! not a sandbox.
use crate::sys;
use std::{fmt, path::Path};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Piece {
    Lit(char),
    One,
    Any,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Token {
    Elems,
    Elem(Vec<Piece>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    // a bare name, matched against the name a PATH lookup found
    Bare,
    // a path relative to the project root, such as `./scripts/x`
    Rooted,
    Absolute,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Program {
    place: Place,
    pieces: Vec<Piece>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Pattern {
    source: String,
    program: Program,
    args: Vec<Token>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PatternError {
    Empty,
    UnbalancedQuote { quote: char, at: usize },
    TrailingBackslash,
    Nul,
    DoubleStarMixed { token: String },
    ProgramWildcard,
    ProgramPath { token: String },
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty pattern"),
            Self::UnbalancedQuote { quote, at } => {
                write!(f, "unbalanced {quote} quote opened at byte {at}")
            }
            Self::TrailingBackslash => f.write_str("a backslash ends the pattern"),
            Self::Nul => f.write_str("patterns cannot contain NUL"),
            Self::DoubleStarMixed { token } => write!(
                f,
                "'**' must be a token of its own, not part of '{token}' (quote it to match it literally)"
            ),
            Self::ProgramWildcard => f.write_str("the program token cannot be '**'"),
            Self::ProgramPath { token } => write!(
                f,
                "program path '{token}' must name a file without '..' or empty components"
            ),
        }
    }
}

impl std::error::Error for PatternError {}

// one token from the quote splitter: the characters with whether each was quoted
struct Raw {
    chars: Vec<(char, bool)>,
}

fn split(src: &str) -> Result<Vec<Raw>, PatternError> {
    if src.contains('\0') {
        return Err(PatternError::Nul);
    }
    let mut out: Vec<Raw> = Vec::new();
    let mut cur: Option<Raw> = None;
    let mut it = src.char_indices().peekable();
    while let Some((at, c)) = it.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if let Some(t) = cur.take() {
                    out.push(t);
                }
            }
            '\'' => {
                let t = cur.get_or_insert_with(|| Raw { chars: Vec::new() });
                loop {
                    match it.next() {
                        Some((_, '\'')) => break,
                        Some((_, x)) => t.chars.push((x, true)),
                        None => return Err(PatternError::UnbalancedQuote { quote: '\'', at }),
                    }
                }
            }
            '"' => {
                let t = cur.get_or_insert_with(|| Raw { chars: Vec::new() });
                loop {
                    match it.next() {
                        Some((_, '"')) => break,
                        Some((_, '\\')) => match it.peek().map(|&(_, n)| n) {
                            Some('\n') => {
                                it.next();
                            }
                            Some(n @ ('$' | '`' | '"' | '\\')) => {
                                it.next();
                                t.chars.push((n, true));
                            }
                            _ => t.chars.push(('\\', true)),
                        },
                        Some((_, x)) => t.chars.push((x, true)),
                        None => return Err(PatternError::UnbalancedQuote { quote: '"', at }),
                    }
                }
            }
            '\\' => match it.next() {
                Some((_, '\n')) => {}
                Some((_, x)) => cur
                    .get_or_insert_with(|| Raw { chars: Vec::new() })
                    .chars
                    .push((x, true)),
                None => return Err(PatternError::TrailingBackslash),
            },
            _ => cur
                .get_or_insert_with(|| Raw { chars: Vec::new() })
                .chars
                .push((c, false)),
        }
    }
    if let Some(t) = cur {
        out.push(t);
    }
    Ok(out)
}

fn text(raw: &Raw) -> String {
    raw.chars.iter().map(|&(c, _)| c).collect()
}

fn token(raw: &Raw) -> Result<Token, PatternError> {
    let bare_star = |i: usize| raw.chars.get(i).is_some_and(|&(c, q)| c == '*' && !q);
    if raw.chars.len() == 2 && bare_star(0) && bare_star(1) {
        return Ok(Token::Elems);
    }
    if (1..raw.chars.len()).any(|i| bare_star(i - 1) && bare_star(i)) {
        return Err(PatternError::DoubleStarMixed { token: text(raw) });
    }
    Ok(Token::Elem(
        raw.chars
            .iter()
            .map(|&(c, quoted)| match (c, quoted) {
                ('*', false) => Piece::Any,
                ('?', false) => Piece::One,
                _ => Piece::Lit(c),
            })
            .collect(),
    ))
}

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

fn program(raw: &Raw) -> Result<Program, PatternError> {
    let pieces = match token(raw)? {
        Token::Elems => return Err(PatternError::ProgramWildcard),
        Token::Elem(p) => p,
    };
    let s = text(raw);
    if !s.chars().any(is_sep) {
        return Ok(Program {
            place: Place::Bare,
            pieces,
        });
    }
    let b = s.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && is_sep(b[2] as char);
    let absolute = drive || s.starts_with(is_sep);
    let mut pieces = pieces;
    let mut body = s.as_str();
    if absolute {
        body = body[if drive { 2 } else { 0 }..].trim_start_matches(is_sep);
    } else {
        while let Some(rest) = body.strip_prefix("./").or_else(|| body.strip_prefix(".\\")) {
            body = rest;
            pieces.drain(..2);
        }
    }
    if body.is_empty()
        || body
            .split(is_sep)
            .any(|c| c.is_empty() || c == ".." || c == ".")
    {
        return Err(PatternError::ProgramPath { token: s.clone() });
    }
    Ok(Program {
        place: if absolute {
            Place::Absolute
        } else {
            Place::Rooted
        },
        pieces,
    })
}

// the program as the target resolved it with its own PATH; the caller never influences the lookup
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResolvedProgram {
    // the canonical path, symlinks resolved: what a path pattern is matched against and what runs
    full: String,
    // the name the lookup found
    base: String,
    canon_base: String,
    rooted: Option<String>,
    // argv[0] named no directory and was found through PATH
    bare: bool,
    windows: bool,
}

// where file names compare without case, a deny rule must too
const FOLDING_FS: bool = cfg!(any(windows, target_os = "macos"));

fn fold(s: &str, windows: bool) -> String {
    if !windows {
        return s.to_owned();
    }
    let s: String = s
        .chars()
        .map(|c| if c == '\\' { '/' } else { c })
        .flat_map(char::to_lowercase)
        .collect();
    match s.strip_suffix(".exe") {
        Some(t) if !t.is_empty() && !t.ends_with('/') => t.to_owned(),
        _ => s,
    }
}

// a program name as deny and wrapper rules compare it
fn norm(name: &str, windows: bool) -> String {
    if !(windows || FOLDING_FS) {
        return name.to_owned();
    }
    let l = name.to_lowercase();
    match l.strip_suffix(".exe") {
        Some(t) if !t.is_empty() => t.to_owned(),
        _ => l,
    }
}

fn path_text(p: &Path, windows: bool) -> String {
    let s = p.to_string_lossy();
    if windows {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

fn basename(s: &str, windows: bool) -> String {
    let last = s
        .rsplit(|c| c == '/' || (windows && c == '\\'))
        .next()
        .unwrap_or(s);
    fold(last, windows)
}

pub fn names_dir(argv0: &str, windows: bool) -> bool {
    argv0.contains('/') || (windows && argv0.contains('\\'))
}

// a program path as a caller may write it: no `..`, and no `.` past a leading `./`
pub fn plain_program_path(argv0: &str, windows: bool) -> bool {
    argv0
        .split(|c| c == '/' || (windows && c == '\\'))
        .enumerate()
        .all(|(i, c)| c != ".." && (c != "." || i == 0))
}

fn parts(s: &str) -> Vec<&str> {
    s.split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect()
}

// the part of `p` below `root`, component by component, never a string prefix
fn below_text(p: &str, root: &str, windows: bool) -> Option<String> {
    let (p, root) = if windows {
        (p.to_lowercase(), root.to_lowercase())
    } else {
        (p.to_owned(), root.to_owned())
    };
    let (pp, rp) = (parts(&p), parts(&root));
    (pp.len() > rp.len() && pp[..rp.len()] == rp[..]).then(|| pp[rp.len()..].join("/"))
}

// the same by file identity: an alias of the tree (a firmlink, a bind mount, a subst drive) is still inside it
fn below_identity(p: &Path, root: &Path, windows: bool) -> Option<String> {
    let want = sys::stat_key_path(root, true).ok()?;
    p.ancestors().skip(1).find_map(|a| {
        let k = sys::stat_key_path(a, true).ok()?;
        if (k.dev, k.ino) != (want.dev, want.ino) {
            return None;
        }
        let rest = path_text(p.strip_prefix(a).ok()?, windows);
        (!rest.is_empty()).then_some(rest)
    })
}

impl ResolvedProgram {
    // `argv0` as sent, `found` the file it named or the PATH hit, `canonical` its resolved target, `root` the canonical project root
    pub fn resolve(argv0: &str, found: &Path, canonical: &Path, root: Option<&Path>) -> Self {
        Self::for_os(argv0, found, canonical, root, cfg!(windows))
    }

    // a program found by its bare name through PATH
    pub fn new(found: &Path, canonical: &Path, root: Option<&Path>) -> Self {
        let name = found
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self::resolve(&name, found, canonical, root)
    }

    // the same with the windows rules chosen explicitly: case-insensitive, `.exe` stripped
    pub fn for_os(
        argv0: &str,
        found: &Path,
        canonical: &Path,
        root: Option<&Path>,
        windows: bool,
    ) -> Self {
        let c = path_text(canonical, windows);
        // inside the project when either the target or the path that led to it is: a project symlink to
        // a system program is still a project file
        let rooted = root.and_then(|r| {
            let rt = path_text(r, windows);
            below_text(&c, &rt, windows)
                .or_else(|| below_identity(canonical, r, windows))
                .or_else(|| below_text(&path_text(found, windows), &rt, windows))
                .or_else(|| below_identity(found, r, windows))
        });
        Self {
            base: basename(&path_text(found, windows), windows),
            canon_base: basename(&c, windows),
            full: fold(&c, windows),
            rooted: rooted.map(|r| fold(&r, windows)),
            bare: !names_dir(argv0, windows),
            windows,
        }
    }

    // argv[0] taken as written, for a program the target could not resolve
    pub fn unresolved(argv0: &str, windows: bool) -> Self {
        let f = if windows {
            argv0.replace('\\', "/")
        } else {
            argv0.to_owned()
        };
        let base = basename(&f, windows);
        Self {
            canon_base: base.clone(),
            base,
            full: fold(&f, windows),
            rooted: None,
            bare: !names_dir(argv0, windows),
            windows,
        }
    }

    pub fn basename(&self) -> &str {
        &self.base
    }

    pub fn under_root(&self) -> bool {
        self.rooted.is_some()
    }

    // the path below the project root, with `/` separators
    pub fn rooted(&self) -> Option<&str> {
        self.rooted.as_deref()
    }

    pub fn bare(&self) -> bool {
        self.bare
    }

    pub fn windows(&self) -> bool {
        self.windows
    }

    // every name it goes by, as deny and wrapper rules compare them
    fn names(&self, argv0: &str) -> Vec<String> {
        let mut v: Vec<String> = Vec::with_capacity(3);
        for n in [&self.base, &self.canon_base, &basename(argv0, self.windows)] {
            let n = norm(n, self.windows);
            if !v.contains(&n) {
                v.push(n);
            }
        }
        v
    }
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

const EXE: [Piece; 4] = [
    Piece::Lit('.'),
    Piece::Lit('e'),
    Piece::Lit('x'),
    Piece::Lit('e'),
];

fn strip_exe(mut out: Vec<Piece>) -> Vec<Piece> {
    if out.len() > EXE.len() && out.ends_with(&EXE) {
        out.truncate(out.len() - EXE.len());
    }
    out
}

fn fold_pieces(pieces: &[Piece], windows: bool) -> Vec<Piece> {
    if !windows {
        return pieces.to_vec();
    }
    strip_exe(
        pieces
            .iter()
            .map(|p| match p {
                Piece::Lit('\\') => Piece::Lit('/'),
                Piece::Lit(c) => Piece::Lit(lower(*c)),
                other => *other,
            })
            .collect(),
    )
}

fn norm_pieces(pieces: &[Piece], windows: bool) -> Vec<Piece> {
    let p = fold_pieces(pieces, windows);
    if !FOLDING_FS {
        return p;
    }
    strip_exe(
        p.into_iter()
            .map(|x| match x {
                Piece::Lit(c) => Piece::Lit(lower(c)),
                other => other,
            })
            .collect(),
    )
}

// two-pointer wildcard match: `*` over any run of characters, `?` over exactly one
fn glob(p: &[Piece], s: &[char]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        match p.get(pi) {
            Some(Piece::Any) => {
                star = Some((pi, si));
                pi += 1;
                continue;
            }
            Some(Piece::One) => {
                pi += 1;
                si += 1;
                continue;
            }
            Some(Piece::Lit(c)) if *c == s[si] => {
                pi += 1;
                si += 1;
                continue;
            }
            _ => {}
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|x| *x == Piece::Any)
}

// an empty element is matched only by an empty token, never by a wildcard
fn elem_matches(p: &[Piece], s: &str) -> bool {
    if s.is_empty() || p.is_empty() {
        return s.is_empty() && p.is_empty();
    }
    let chars: Vec<char> = s.chars().collect();
    glob(p, &chars)
}

// a path pattern, one `/`-separated component against one
fn path_matches(p: &[Piece], s: &str) -> bool {
    let pp: Vec<&[Piece]> = p.split(|x| *x == Piece::Lit('/')).collect();
    let sp: Vec<&str> = s.split('/').collect();
    pp.len() == sp.len() && pp.iter().zip(&sp).all(|(p, s)| elem_matches(p, s))
}

// the same two-pointer walk over elements: `**` is the star, every other token takes one element
fn args_match(tokens: &[Token], args: &[String]) -> bool {
    let (mut ti, mut ai) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ai < args.len() {
        match tokens.get(ti) {
            Some(Token::Elems) => {
                star = Some((ti, ai));
                ti += 1;
                continue;
            }
            Some(Token::Elem(p)) if elem_matches(p, &args[ai]) => {
                ti += 1;
                ai += 1;
                continue;
            }
            _ => {}
        }
        match star {
            Some((st, sa)) => {
                ti = st + 1;
                ai = sa + 1;
                star = Some((st, sa + 1));
            }
            None => return false,
        }
    }
    tokens[ti..].iter().all(|t| *t == Token::Elems)
}

impl Pattern {
    pub fn parse(src: &str) -> Result<Self, PatternError> {
        let raws = split(src)?;
        let (first, rest) = raws.split_first().ok_or(PatternError::Empty)?;
        if first.chars.is_empty() {
            return Err(PatternError::Empty);
        }
        Ok(Self {
            source: src.to_owned(),
            program: program(first)?,
            args: rest.iter().map(token).collect::<Result<_, _>>()?,
        })
    }

    // the exact literal pattern for one command, as the `A` prompt key records it: a program named by
    // a path is recorded by its canonical path, never by its name alone
    pub fn literal(argv: &[String], program: &ResolvedProgram) -> Result<Self, PatternError> {
        let (_, args) = argv.split_first().ok_or(PatternError::Empty)?;
        let head = match program.rooted() {
            Some(r) => format!("./{r}"),
            None if program.bare => program.basename().to_owned(),
            None => program.full.clone(),
        };
        let src: Vec<String> = std::iter::once(head.as_str())
            .chain(args.iter().map(String::as_str))
            .map(quote)
            .collect();
        Self::parse(&src.join(" "))
    }

    pub fn as_str(&self) -> &str {
        &self.source
    }

    // no wildcard and no `**`: the only kind a wrapper program can match
    pub fn is_literal(&self) -> bool {
        let lit = |p: &[Piece]| p.iter().all(|x| matches!(x, Piece::Lit(_)));
        lit(&self.program.pieces)
            && self.args.iter().all(|t| match t {
                Token::Elems => false,
                Token::Elem(p) => lit(p),
            })
    }

    pub fn matches(&self, argv: &[String], resolved: &ResolvedProgram) -> bool {
        let Some((_, args)) = argv.split_first() else {
            return false;
        };
        if !self.program_matches(resolved) {
            return false;
        }
        if is_wrapper(argv, resolved) && !self.is_literal() {
            return false;
        }
        args_match(&self.args, args)
    }

    fn program_matches(&self, r: &ResolvedProgram) -> bool {
        let pieces = fold_pieces(&self.program.pieces, r.windows);
        match self.program.place {
            Place::Bare => r.bare && r.rooted.is_none() && elem_matches(&pieces, &r.base),
            Place::Rooted => r
                .rooted
                .as_deref()
                .is_some_and(|rel| path_matches(&pieces, rel)),
            Place::Absolute => r.rooted.is_none() && path_matches(&pieces, &r.full),
        }
    }

    // as a deny rule: a bare name hits any name the program goes by, and the command is also looked
    // for inside wrappers and shell strings they carry
    pub fn denies(&self, argv: &[String], resolved: &ResolvedProgram) -> bool {
        Analysis::of(argv, resolved).denied_by(self)
    }

    fn program_denied(&self, r: &ResolvedProgram, argv0: &str) -> bool {
        match self.program.place {
            Place::Bare => {
                let p = norm_pieces(&self.program.pieces, r.windows);
                r.names(argv0).iter().any(|n| elem_matches(&p, n))
            }
            Place::Rooted => r.rooted.as_deref().is_some_and(|rel| {
                path_matches(&fold_pieces(&self.program.pieces, r.windows), rel)
            }),
            Place::Absolute => path_matches(&fold_pieces(&self.program.pieces, r.windows), &r.full),
        }
    }
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

// one argv element as a single literal token
pub fn quote(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-.,/:=@%+".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

// programs that run their arguments, or code given in them: only literal patterns match them
const WRAPPERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "pwsh",
    "powershell",
    "cmd",
    "env",
    "sudo",
    "doas",
    "su",
    "nohup",
    "nice",
    "ionice",
    "timeout",
    "time",
    "xargs",
    "script",
    "ssh",
    "chroot",
    "setsid",
    "stdbuf",
    "command",
    "exec",
    "busybox",
    "watch",
    "awk",
    "gawk",
    "mawk",
    "nawk",
];

fn short_cluster(a: &str) -> Option<&str> {
    let rest = a.strip_prefix('-')?;
    (!rest.is_empty() && !rest.starts_with('-')).then_some(rest)
}

fn short_has(a: &str, letters: &str) -> bool {
    short_cluster(a).is_some_and(|c| c.chars().any(|x| letters.contains(x)))
}

// a short option cluster naming one of `deny` before any letter that takes the rest as its value
fn short_value_hit(a: &str, deny: &str, takes_value: &str) -> bool {
    let Some(c) = short_cluster(a) else {
        return false;
    };
    for x in c.chars() {
        if deny.contains(x) {
            return true;
        }
        if takes_value.contains(x) {
            return false;
        }
    }
    false
}

// how many elements a short option cluster takes: two when its last letter wants a separate value
fn short_width(c: &str, takes_value: &str) -> usize {
    match c.char_indices().find(|(_, x)| takes_value.contains(*x)) {
        Some((at, x)) if at + x.len_utf8() == c.len() => 2,
        _ => 1,
    }
}

// a long option naming one of `names`, also by an abbreviation getopt-style parsers accept
fn long_named(a: &str, names: &[&str], exact_ok: &[&str]) -> bool {
    let Some(rest) = a.strip_prefix("--") else {
        return false;
    };
    let name = rest.split('=').next().unwrap_or(rest);
    !name.is_empty() && !exact_ok.contains(&name) && names.iter().any(|n| n.starts_with(name))
}

// interpreters that run code given on the command line or on stdin
fn evaluates_code(base: &str, args: &[String]) -> bool {
    let python = base
        .strip_prefix("python")
        .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'));
    let (short, long): (&str, &[&str]) = match base {
        _ if python => ("c", &[]),
        "node" | "nodejs" => (
            "cepr",
            &[
                "eval",
                "print",
                "require",
                "import",
                "loader",
                "experimental-loader",
            ],
        ),
        "perl" => ("eEmM", &[]),
        "ruby" => ("er", &[]),
        _ => return false,
    };
    let reads_stdin = !args.iter().any(|a| !a.starts_with('-')) || args.iter().any(|a| a == "-");
    reads_stdin
        || args
            .iter()
            .any(|a| short_has(a, short) || long_named(a, long, &[]))
}

// shells, privilege and process wrappers, and interpreters given code: only literal patterns match them
pub fn is_wrapper(argv: &[String], resolved: &ResolvedProgram) -> bool {
    let Some((first, args)) = argv.split_first() else {
        return false;
    };
    resolved
        .names(first)
        .iter()
        .any(|b| WRAPPERS.contains(&b.as_str()) || evaluates_code(b, args))
}

fn is_assignment(a: &str) -> bool {
    a.split_once('=').is_some_and(|(n, _)| {
        n.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

const RESERVED: &[&str] = &[
    "!", "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "case", "esac", "{",
    "}", "[[", "]]", "coproc",
];

#[derive(Default)]
struct Lex {
    cmds: Vec<Vec<String>>,
    cur: Vec<String>,
    word: String,
    open: bool,
    redirect: bool,
}

impl Lex {
    fn word(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        let w = std::mem::take(&mut self.word);
        if std::mem::take(&mut self.redirect) {
            return;
        }
        self.cur.push(w);
    }

    fn command(&mut self) {
        self.word();
        self.redirect = false;
        let c = std::mem::take(&mut self.cur);
        let lead = c
            .iter()
            .take_while(|w| is_assignment(w) || RESERVED.contains(&w.as_str()))
            .count();
        if c.len() > lead {
            self.cmds.push(c[lead..].to_vec());
        }
    }
}

// the text of a `$(...)` or backtick substitution, the opening already read
fn substitution(it: &mut std::iter::Peekable<std::str::Chars<'_>>, close: char) -> String {
    let mut depth = 0usize;
    let mut out = String::new();
    while let Some(c) = it.next() {
        match c {
            '\\' => {
                out.push(c);
                if let Some(n) = it.next() {
                    out.push(n);
                }
            }
            '(' if close == ')' => {
                depth += 1;
                out.push(c);
            }
            c if c == close && depth == 0 => break,
            ')' if close == ')' => {
                depth -= 1;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

// substitutions nested deeper than this are not lexed: the string cannot be checked
const SHELL_NESTING_MAX: usize = 8;

// a shell string whose substitutions nest past SHELL_NESTING_MAX
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooDeep;

// the simple commands in a shell string as a conservative lexer sees them: quotes are honoured,
// operators and substitutions start new commands, assignments and reserved words in front are dropped.
// variables, aliases, functions, eval and here-documents are not followed
pub fn shell_commands(s: &str) -> Result<Vec<Vec<String>>, TooDeep> {
    lex(s, 0)
}

fn lex(s: &str, depth: usize) -> Result<Vec<Vec<String>>, TooDeep> {
    if depth > SHELL_NESTING_MAX {
        return Err(TooDeep);
    }
    let mut l = Lex::default();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => {
                if let Some(n) = it.next()
                    && n != '\n'
                {
                    l.open = true;
                    l.word.push(n);
                }
            }
            '\'' => {
                l.open = true;
                for x in it.by_ref() {
                    if x == '\'' {
                        break;
                    }
                    l.word.push(x);
                }
            }
            '"' => {
                l.open = true;
                while let Some(x) = it.next() {
                    match x {
                        '"' => break,
                        '\\' => match it.next() {
                            Some('\n') | None => {}
                            Some(n @ ('$' | '`' | '"' | '\\')) => l.word.push(n),
                            Some(n) => {
                                l.word.push('\\');
                                l.word.push(n);
                            }
                        },
                        '`' => {
                            let inner = substitution(&mut it, '`');
                            l.cmds.extend(lex(&inner, depth + 1)?);
                        }
                        '$' if it.peek() == Some(&'(') => {
                            it.next();
                            let inner = substitution(&mut it, ')');
                            l.cmds.extend(lex(&inner, depth + 1)?);
                        }
                        _ => l.word.push(x),
                    }
                }
            }
            ' ' | '\t' => l.word(),
            ';' | '&' | '|' | '\n' | '(' | ')' | '`' => l.command(),
            '$' if it.peek() == Some(&'(') => {
                it.next();
                l.command();
            }
            '<' | '>' => {
                l.word();
                l.redirect = true;
            }
            '#' if !l.open => {
                for x in it.by_ref() {
                    if x == '\n' {
                        break;
                    }
                }
                l.command();
            }
            _ => {
                l.open = true;
                l.word.push(c);
            }
        }
    }
    l.command();
    Ok(l.cmds)
}

// the first element after a wrapper's own options: `short` and `long` name the options that take a value
fn after_options(args: &[String], short: &str, long: &[&str]) -> usize {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "--" {
            return i + 1;
        }
        if let Some(l) = a.strip_prefix("--") {
            i += if !l.contains('=') && long.contains(&l) {
                2
            } else {
                1
            };
            continue;
        }
        match short_cluster(a) {
            Some(c) => i += short_width(c, short),
            None => return i,
        }
    }
    i
}

// `env [-i] [-u NAME] [-C DIR] [-S STRING] [NAME=VALUE]... PROGRAM ARGS...`
fn env_inner(args: &[String]) -> Result<Vec<Vec<String>>, TooDeep> {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        let a = a.as_str();
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-" {
            i += 1;
            continue;
        }
        if let Some(l) = a.strip_prefix("--") {
            let (name, val) = match l.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (l, None),
            };
            if !name.is_empty() && "split-string".starts_with(name) {
                let (s, next) = match val {
                    Some(v) => (v.to_owned(), i + 1),
                    None => (args.get(i + 1).cloned().unwrap_or_default(), i + 2),
                };
                return split_string(&s, args.get(next..).unwrap_or(&[]));
            }
            let takes = val.is_none()
                && ["unset", "chdir"]
                    .iter()
                    .any(|n| !name.is_empty() && n.starts_with(name));
            i += if takes { 2 } else { 1 };
            continue;
        }
        if let Some(c) = short_cluster(a) {
            let mut width = 1;
            for (at, x) in c.char_indices() {
                let rest = &c[at + x.len_utf8()..];
                match x {
                    'S' => {
                        let (s, next) = if rest.is_empty() {
                            (args.get(i + 1).cloned().unwrap_or_default(), i + 2)
                        } else {
                            (rest.to_owned(), i + 1)
                        };
                        return split_string(&s, args.get(next..).unwrap_or(&[]));
                    }
                    'u' | 'C' => {
                        if rest.is_empty() {
                            width = 2;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            i += width;
            continue;
        }
        if is_assignment(a) {
            i += 1;
            continue;
        }
        break;
    }
    Ok(match args.get(i..) {
        Some(rest) if !rest.is_empty() => vec![rest.to_vec()],
        _ => Vec::new(),
    })
}

// `env -S`: the string's words, then the arguments after it; anything past an operator is its own command
fn split_string(s: &str, rest: &[String]) -> Result<Vec<Vec<String>>, TooDeep> {
    let mut cmds = shell_commands(s)?;
    match cmds.first_mut() {
        Some(first) => first.extend(rest.iter().cloned()),
        None if !rest.is_empty() => cmds.push(rest.to_vec()),
        None => {}
    }
    Ok(cmds)
}

// the script a shell runs from `-c`, or cmd's from `/c` and `/k`
fn shell_script(name: &str, args: &[String]) -> Option<String> {
    if name == "cmd" {
        let at = args
            .iter()
            .position(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))?;
        return Some(args[at + 1..].join(" "));
    }
    let at = args.iter().position(|a| {
        short_cluster(a).is_some_and(|c| c.contains('c'))
            || a.eq_ignore_ascii_case("-command")
            || long_named(a, &["command"], &[])
    })?;
    args.get(at + 1).cloned()
}

// the commands a wrapper runs, as far as its own grammar tells them; None for a program that is no wrapper
fn inner_commands(name: &str, args: &[String]) -> Option<Result<Vec<Vec<String>>, TooDeep>> {
    let tail = |at: usize| match args.get(at..) {
        Some(r) if !r.is_empty() => vec![r.to_vec()],
        _ => Vec::new(),
    };
    // past INVOCATIONS_MAX the caller overflows anyway, so the scan stops there
    let scan = || {
        (0..args.len())
            .take(INVOCATIONS_MAX)
            .map(|i| args[i..].to_vec())
            .collect::<Vec<_>>()
    };
    let script = || shell_script(name, args).map_or_else(|| Ok(Vec::new()), |s| shell_commands(&s));
    Some(Ok(match name {
        "env" => return Some(env_inner(args)),
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "pwsh" | "powershell" | "cmd" => {
            return Some(script());
        }
        "su" | "script" => match script() {
            Ok(mut v) => {
                v.extend(scan());
                v
            }
            Err(e) => return Some(Err(e)),
        },
        "nice" => tail(after_options(args, "n", &["adjustment"])),
        "nohup" | "setsid" | "command" => tail(after_options(args, "", &[])),
        "exec" => tail(after_options(args, "a", &[])),
        "time" => tail(after_options(args, "fo", &["format", "output"])),
        "stdbuf" => tail(after_options(args, "ioe", &["input", "output", "error"])),
        "ionice" => tail(after_options(
            args,
            "cnpPu",
            &["class", "classdata", "pid", "pgid", "uid"],
        )),
        "timeout" => tail(after_options(args, "sk", &["signal", "kill-after"]) + 1),
        "chroot" => tail(after_options(args, "", &["userspec", "groups"]) + 1),
        "busybox" => tail(0),
        "watch" => {
            let at = after_options(args, "nq", &["interval", "equexit"]);
            match shell_commands(&args.get(at..).unwrap_or(&[]).join(" ")) {
                Ok(mut v) => {
                    v.extend(tail(at));
                    v
                }
                Err(e) => return Some(Err(e)),
            }
        }
        "sudo" => {
            let at = after_options(
                args,
                "CDghpRrtTUu",
                &[
                    "chdir",
                    "close-from",
                    "group",
                    "host",
                    "prompt",
                    "chroot",
                    "role",
                    "type",
                    "command-timeout",
                    "other-user",
                    "user",
                ],
            );
            let at = at
                + args
                    .get(at..)
                    .unwrap_or(&[])
                    .iter()
                    .take_while(|a| is_assignment(a))
                    .count();
            let mut v = tail(at);
            v.extend(scan());
            v
        }
        "doas" | "xargs" => scan(),
        _ => return None,
    }))
}

struct Invocation {
    argv: Vec<String>,
    program: ResolvedProgram,
}

const INVOCATIONS_MAX: usize = 256;

// the command itself and every command found inside the wrappers it goes through, found once and checked
// by every rule. `overflow` when there were more than can be checked or a shell string nested too deep,
// which the deny rules treat as a hit
pub struct Analysis {
    found: Vec<Invocation>,
    overflow: bool,
}

impl Analysis {
    pub fn of(argv: &[String], r: &ResolvedProgram) -> Self {
        let mut out = Vec::new();
        if argv.is_empty() {
            return Self {
                found: out,
                overflow: false,
            };
        }
        out.push(Invocation {
            argv: argv.to_vec(),
            program: r.clone(),
        });
        let overflowed = |found| Self {
            found,
            overflow: true,
        };
        let mut next = 0;
        while next < out.len() {
            let inv = &out[next];
            next += 1;
            let names = inv.program.names(&inv.argv[0]);
            let windows = inv.program.windows;
            let Some(inner) = names.iter().find_map(|n| inner_commands(n, &inv.argv[1..])) else {
                continue;
            };
            let Ok(inner) = inner else {
                return overflowed(out);
            };
            for a in inner
                .into_iter()
                .filter(|a| a.first().is_some_and(|p| !p.is_empty()))
            {
                if out.len() >= INVOCATIONS_MAX {
                    return overflowed(out);
                }
                let program = ResolvedProgram::unresolved(&a[0], windows);
                out.push(Invocation { argv: a, program });
            }
        }
        Self {
            found: out,
            overflow: false,
        }
    }

    // whether the command, or one it runs through a wrapper, goes by one of `names`
    pub fn runs(&self, names: &[&str]) -> bool {
        self.overflow
            || self.found.iter().any(|inv| {
                inv.program
                    .names(&inv.argv[0])
                    .iter()
                    .any(|n| names.contains(&n.as_str()))
            })
    }

    // the built-in rule the command breaks, in itself or in any it runs through a wrapper
    pub fn builtin_deny(&self) -> Option<&'static str> {
        if self.overflow {
            return Some(NESTED_RULE);
        }
        self.found.iter().find_map(|inv| {
            let names = inv.program.names(&inv.argv[0]);
            let args = &inv.argv[1..];
            BUILTIN_DENY
                .iter()
                .find(|d| names.iter().any(|n| d.programs.contains(&n.as_str())) && (d.hit)(args))
                .map(|d| d.rule)
        })
    }

    pub fn denied_by(&self, p: &Pattern) -> bool {
        self.overflow
            || self.found.iter().any(|inv| {
                p.program_denied(&inv.program, &inv.argv[0]) && args_match(&p.args, &inv.argv[1..])
            })
    }
}

pub fn runs(argv: &[String], resolved: &ResolvedProgram, names: &[&str]) -> bool {
    Analysis::of(argv, resolved).runs(names)
}

// one entry of the built-in deny list, which always wins and is extended by deny patterns
pub struct BuiltinDeny {
    pub rule: &'static str,
    programs: &'static [&'static str],
    hit: fn(&[String]) -> bool,
}

fn git_hit(args: &[String]) -> bool {
    args.iter().any(|a| {
        (a.starts_with("-c") && !a.starts_with("--"))
            || long_named(a, &["config-env", "exec-path"], &[])
    })
}

// git's own options in front of the subcommand, the subcommand, and what follows it
fn git_parts(args: &[String]) -> (&[String], Option<&str>, &[String]) {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if !a.starts_with('-') {
            return (&args[..i], Some(a), &args[i + 1..]);
        }
        let separate = matches!(
            a.as_str(),
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--config-env"
                | "--super-prefix"
                | "--attr-source"
        );
        i += if separate { 2 } else { 1 };
    }
    (args, None, &[])
}

// config keys that make git run a program or load more config: written to any config file they outlive
// the job and run in the owner's own git use
const GIT_CONFIG_RUNS: &[&str] = &[
    "core.fsmonitor",
    "core.pager",
    "core.editor",
    "core.sshcommand",
    "core.hookspath",
    "core.askpass",
    "core.gitproxy",
    "core.alternaterefscommand",
    "sequence.editor",
    "diff.external",
    "interactive.difffilter",
    "credential.helper",
    "include.path",
    "init.templatedir",
    "gpg.program",
    "gpg.ssh.defaultkeycommand",
    "uploadpack.packobjectshook",
    "sendemail.sendmailcmd",
    "sendemail.tocmd",
    "sendemail.cccmd",
];
// whole sections: `url.<base>.insteadOf` with `protocol.ext.allow` reaches the `ext::` transport, which runs `sh -c`
const GIT_CONFIG_RUNS_SECTION: &[&str] = &[
    "alias.",
    "filter.",
    "includeif.",
    "pager.",
    "url.",
    "protocol.",
];
// `section.<subsection>.name` keys of the same kind
const GIT_CONFIG_RUNS_SUB: &[(&str, &str)] = &[
    ("credential.", ".helper"),
    ("diff.", ".command"),
    ("diff.", ".textconv"),
    ("merge.", ".driver"),
    ("difftool.", ".cmd"),
    ("difftool.", ".path"),
    ("mergetool.", ".cmd"),
    ("mergetool.", ".path"),
    ("gpg.", ".program"),
    ("remote.", ".uploadpack"),
    ("remote.", ".receivepack"),
    ("submodule.", ".update"),
    ("browser.", ".cmd"),
    ("man.", ".cmd"),
];
// the only keys a job may write outside the repository (--global, --system, --file): identity and display,
// which run nothing and load nothing, so a new key that runs a program can never slip past a stale list
const GIT_CONFIG_OUTSIDE_OK: &[&str] =
    &["user.name", "user.email", "init.defaultbranch", "color.ui"];

// section and variable names fold case as git folds them; subsections are compared folded too, which only
// widens a match
fn git_key_runs(a: &str) -> bool {
    let k = a.to_ascii_lowercase();
    GIT_CONFIG_RUNS.contains(&k.as_str())
        || GIT_CONFIG_RUNS_SECTION.iter().any(|s| k.starts_with(s))
        || GIT_CONFIG_RUNS_SUB
            .iter()
            .any(|(s, n)| k.len() > s.len() + n.len() && k.starts_with(s) && k.ends_with(n))
}

// what one `git config` invocation does, as far as its arguments tell
struct GitConfigCall {
    read: bool,
    edit: bool,
    // writes to a file outside the repository
    outside: bool,
    // a section rename or removal, whose names are sections rather than keys
    sections: bool,
    names: Vec<String>,
}

// the long options of `git config` and what an abbreviation of one names: git takes a unique prefix, and
// an ambiguous or unknown one is an error that writes nothing
const GIT_CONFIG_LONG: &[&str] = &[
    "global",
    "system",
    "local",
    "worktree",
    "file",
    "blob",
    "get",
    "get-all",
    "get-regexp",
    "get-urlmatch",
    "get-color",
    "get-colorbool",
    "list",
    "edit",
    "add",
    "replace-all",
    "unset",
    "unset-all",
    "rename-section",
    "remove-section",
    "type",
    "default",
    "comment",
    "value",
    "url",
    "null",
    "name-only",
    "show-origin",
    "show-scope",
    "includes",
    "no-includes",
    "fixed-value",
    "bool",
    "int",
    "bool-or-int",
    "path",
    "expiry-date",
    "all",
    "regexp",
];

fn git_config_long(name: &str) -> Option<&'static str> {
    if let Some(n) = GIT_CONFIG_LONG.iter().find(|n| **n == name) {
        return Some(n);
    }
    let mut hits = GIT_CONFIG_LONG
        .iter()
        .filter(|n| !name.is_empty() && n.starts_with(name));
    match (hits.next(), hits.next()) {
        (Some(n), None) => Some(n),
        _ => None,
    }
}

fn git_config_call(rest: &[String]) -> GitConfigCall {
    let mut c = GitConfigCall {
        read: false,
        edit: false,
        outside: false,
        sections: false,
        names: Vec::new(),
    };
    let (mut write_flag, mut pos) = (false, Vec::new());
    let mut i = 0;
    while let Some(a) = rest.get(i) {
        i += 1;
        if a == "--" {
            pos.extend(rest[i..].iter().cloned());
            break;
        }
        if !a.starts_with('-') || a == "-" {
            pos.push(a.clone());
            continue;
        }
        let inline = a.contains('=');
        let name = match a.strip_prefix("--") {
            Some(l) => git_config_long(l.split('=').next().unwrap_or(l)),
            None => match a.as_str() {
                "-f" => Some("file"),
                "-l" => Some("list"),
                "-e" => Some("edit"),
                _ if a.starts_with("-f") => Some("file"),
                _ => None,
            },
        };
        match name {
            Some("file") => {
                c.outside = true;
                i += usize::from(!inline && (a == "-f" || a.starts_with("--")));
            }
            Some("blob" | "type" | "default" | "comment" | "value" | "url") => {
                i += usize::from(!inline);
            }
            Some("global" | "system") => c.outside = true,
            Some(
                "get" | "get-all" | "get-regexp" | "get-urlmatch" | "get-color" | "get-colorbool"
                | "list",
            ) => c.read = true,
            Some("edit") => c.edit = true,
            Some("rename-section" | "remove-section") => {
                c.sections = true;
                write_flag = true;
            }
            Some("add" | "replace-all" | "unset" | "unset-all") => write_flag = true,
            _ => c.edit |= short_has(a, "e"),
        }
    }
    let sub = pos.first().map(String::as_str);
    match sub {
        Some("get" | "list") => c.read = true,
        Some("edit") => c.edit = true,
        Some("rename-section" | "remove-section") => c.sections = true,
        _ => {}
    }
    let named = matches!(
        sub,
        Some("get" | "list" | "set" | "unset" | "edit" | "rename-section" | "remove-section")
    );
    c.names = pos.into_iter().skip(usize::from(named)).collect();
    // the old form with one name and no value reads it
    if !named && !write_flag && c.names.len() == 1 {
        c.read = true;
    }
    c.read &= !write_flag;
    c
}

// `git config` opening a file in an editor, writing outside the repository anything but a harmless key, or
// writing in the repository a key that runs a program; reads pass
fn git_config_runs(rest: &[String]) -> bool {
    let c = git_config_call(rest);
    if c.edit {
        return true;
    }
    if c.read {
        return false;
    }
    if c.outside {
        let key = c.names.first().map(|k| k.to_ascii_lowercase());
        return c.sections || key.is_none_or(|k| !GIT_CONFIG_OUTSIDE_OK.contains(&k.as_str()));
    }
    c.names
        .iter()
        .any(|n| git_key_runs(n) || (c.sections && git_key_runs(&format!("{n}.x"))))
}

fn git_reach_hit(args: &[String]) -> bool {
    let (global, sub, rest) = git_parts(args);
    let moved = global.iter().any(|a| {
        a.starts_with("-C")
            || long_named(
                a,
                &["git-dir", "work-tree", "namespace", "super-prefix"],
                &[],
            )
    });
    let sub = sub.unwrap_or("");
    let runs = matches!(sub, "filter-branch")
        || (sub == "bisect" && rest.first().is_some_and(|a| a == "run"))
        || (sub == "submodule" && rest.iter().any(|a| a == "foreach"));
    let fetching = matches!(sub, "fetch" | "clone" | "ls-remote" | "pull");
    moved
        || runs
        || (sub == "config" && git_config_runs(rest))
        || global
            .iter()
            .chain(rest.iter().take_while(|a| *a != "--"))
            .any(|a| {
                long_named(
                    a,
                    &[
                        "upload-pack",
                        "receive-pack",
                        "exec",
                        "output",
                        "open-files-in-pager",
                        "extcmd",
                    ],
                    &[],
                ) || (fetching && short_has(a, "u"))
                    || (sub == "grep" && short_has(a, "O"))
                    || (matches!(sub, "rebase" | "difftool") && short_has(a, "x"))
            })
}

// a `--manifest-path` that is not a plain path below the working directory
fn manifest_outside(a: &str, next: Option<&String>) -> bool {
    if !long_named(a, &["manifest-path"], &[]) {
        return false;
    }
    let v = match a.split_once('=') {
        Some((_, v)) => v,
        None => next.map_or("", String::as_str),
    };
    let b = v.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    v.is_empty() || drive || v.starts_with(is_sep) || v.split(is_sep).any(|c| c == "..")
}

fn cargo_hit(args: &[String]) -> bool {
    args.iter().enumerate().any(|(i, a)| {
        long_named(a, &["config"], &[])
            || a.starts_with("-Z")
            || manifest_outside(a, args.get(i + 1))
    })
}

fn find_hit(args: &[String]) -> bool {
    args.iter()
        .any(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir"))
}

fn tar_hit(args: &[String]) -> bool {
    let long = [
        "to-command",
        "use-compress-program",
        "checkpoint-action",
        "info-script",
        "new-volume-script",
    ];
    let old_style = args
        .first()
        .is_some_and(|a| !a.starts_with('-') && a.contains(['I', 'F']));
    old_style
        || args
            .iter()
            .any(|a| short_has(a, "IF") || long_named(a, &long, &["checkpoint"]))
}

fn rsync_hit(args: &[String]) -> bool {
    args.iter()
        .any(|a| short_has(a, "e") || long_named(a, &["rsh"], &[]))
}

fn make_hit(args: &[String]) -> bool {
    let assigns = |a: &str| {
        a.contains('=') && !a.starts_with('-') && {
            let name = a.split([':', '+', '?', '!', '=']).next().unwrap_or("");
            matches!(name.trim(), "SHELL" | ".SHELLFLAGS" | "MAKESHELL")
        }
    };
    let stdin_makefile = args.windows(2).any(|w| w[0] == "-f" && w[1] == "-")
        || args
            .iter()
            .any(|a| a == "-f-" || a == "--file=-" || a == "--makefile=-");
    stdin_makefile
        || args
            .iter()
            .any(|a| assigns(a) || short_has(a, "E") || long_named(a, &["eval"], &[]))
}

fn script_shell_hit(args: &[String]) -> bool {
    args.iter().any(|a| long_named(a, &["script-shell"], &[]))
}

// `-S`, `-o` and `-F` among the options in front of the first operand
fn remote_shell_hit(args: &[String], takes_value: &str) -> bool {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        let Some(c) = short_cluster(a) else {
            return false;
        };
        if short_value_hit(a, "SoF", takes_value) {
            return true;
        }
        i += short_width(c, takes_value);
    }
    false
}

fn ssh_hit(args: &[String]) -> bool {
    remote_shell_hit(args, "BbcDEeFIiJLlmOoPpQRSWw")
}

fn scp_hit(args: &[String]) -> bool {
    remote_shell_hit(args, "cDFiJlLoPSX")
}

fn sftp_hit(args: &[String]) -> bool {
    remote_shell_hit(args, "BbcDFiJlLoPRSs")
}

fn vim_hit(args: &[String]) -> bool {
    args.iter().any(|a| {
        a.starts_with('+') || matches!(a.as_str(), "-c" | "--cmd" | "-S" | "-s" | "-u" | "-U")
    })
}

fn emacs_hit(args: &[String]) -> bool {
    args.iter().any(|a| {
        let name = a.trim_start_matches('-').split('=').next().unwrap_or("");
        a.starts_with('-')
            && matches!(
                name,
                "eval" | "execute" | "load" | "funcall" | "script" | "l" | "f" | "x" | "e"
            )
    })
}

fn pager_hit(args: &[String]) -> bool {
    args.iter().any(|a| a.starts_with('+'))
}

fn man_hit(args: &[String]) -> bool {
    args.iter().any(|a| {
        short_value_hit(a, "PHC", "MLmSep") || long_named(a, &["pager", "html", "config-file"], &[])
    })
}

pub const BUILTIN_DENY: &[BuiltinDeny] = &[
    BuiltinDeny {
        rule: "git -c|--config-env|--exec-path",
        programs: &["git"],
        hit: git_hit,
    },
    BuiltinDeny {
        rule: "git -C|--git-dir|--work-tree|--namespace|--upload-pack|--receive-pack|--exec|--output|--extcmd|fetch -u|grep -O|rebase -x|bisect run|submodule foreach|filter-branch|config --edit|config of a key that runs a program",
        programs: &["git"],
        hit: git_reach_hit,
    },
    BuiltinDeny {
        rule: "cargo --config|-Z|--manifest-path outside the working directory",
        programs: &["cargo"],
        hit: cargo_hit,
    },
    BuiltinDeny {
        rule: "find -exec|-execdir|-ok|-okdir",
        programs: &["find", "gfind"],
        hit: find_hit,
    },
    BuiltinDeny {
        rule: "tar --to-command|--use-compress-program|-I|--checkpoint-action|-F",
        programs: &["tar", "gtar", "bsdtar"],
        hit: tar_hit,
    },
    BuiltinDeny {
        rule: "rsync -e|--rsh",
        programs: &["rsync"],
        hit: rsync_hit,
    },
    BuiltinDeny {
        rule: "make SHELL=*|--eval|-f -",
        programs: &["make", "gmake"],
        hit: make_hit,
    },
    BuiltinDeny {
        rule: "npm|pnpm|yarn --script-shell",
        programs: &["npm", "pnpm", "yarn"],
        hit: script_shell_hit,
    },
    BuiltinDeny {
        rule: "ssh -S|-o|-F",
        programs: &["ssh", "slogin"],
        hit: ssh_hit,
    },
    BuiltinDeny {
        rule: "scp -S|-o|-F",
        programs: &["scp"],
        hit: scp_hit,
    },
    BuiltinDeny {
        rule: "sftp -S|-o|-F",
        programs: &["sftp"],
        hit: sftp_hit,
    },
    BuiltinDeny {
        rule: "vim -c|--cmd|+cmd|-S|-s|-u",
        programs: &["vim", "vi", "nvim", "view", "vimdiff", "ex", "gvim", "mvim"],
        hit: vim_hit,
    },
    BuiltinDeny {
        rule: "emacs --eval|--load|--funcall|--script",
        programs: &["emacs", "emacsclient"],
        hit: emacs_hit,
    },
    BuiltinDeny {
        rule: "less|more +cmd",
        programs: &["less", "more", "most"],
        hit: pager_hit,
    },
    BuiltinDeny {
        rule: "man -P|-H|-C|--pager|--html",
        programs: &["man"],
        hit: man_hit,
    },
];

// a rule rather than a pass when wrappers or substitutions nest past what can be checked
pub const NESTED_RULE: &str = "wrappers or substitutions nested too deep to check";

pub fn builtin_deny(argv: &[String], resolved: &ResolvedProgram) -> Option<&'static str> {
    Analysis::of(argv, resolved).builtin_deny()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::path::PathBuf;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    fn bin(name: &str) -> ResolvedProgram {
        let p = PathBuf::from(format!("/usr/bin/{name}"));
        ResolvedProgram::for_os(name, &p, &p, Some(Path::new("/work/proj")), false)
    }

    fn m(pat: &str, argv: &[&str]) -> bool {
        let argv = v(argv);
        let prog = argv.first().map_or("git", String::as_str);
        Pattern::parse(pat).unwrap().matches(&argv, &bin(prog))
    }

    #[test]
    fn literal_tokens_match_whole_elements() {
        assert!(m("git status", &["git", "status"]));
        assert!(!m("git status", &["git", "status", "-s"]));
        assert!(!m("git status", &["git"]));
        assert!(!m("git status", &["git", "stat"]));
        assert!(!m("git", &[]));
    }

    #[test]
    fn star_globs_inside_one_element_only() {
        assert!(m(
            "cargo build --features=*",
            &["cargo", "build", "--features=a,b"]
        ));
        assert!(m(
            "cargo build --features=*",
            &["cargo", "build", "--features="]
        ));
        assert!(!m("cargo *", &["cargo", "build", "--release"]));
        assert!(!m("cargo build*", &["cargo", "build", "x"]));
        assert!(m("ls *", &["ls", "a b c"]));
        assert!(m("ls *", &["ls", "dir/sub/file"]));
        assert!(m("ls a?c", &["ls", "abc"]));
        assert!(!m("ls a?c", &["ls", "ac"]));
        assert!(!m("ls a?c", &["ls", "abbc"]));
        assert!(m("ls ?", &["ls", "é"]));
    }

    #[test]
    fn a_wildcard_never_matches_an_empty_element() {
        assert!(!m("echo *", &["echo", ""]));
        assert!(!m("echo ?", &["echo", ""]));
        assert!(m("echo ''", &["echo", ""]));
        assert!(m("echo \"\"", &["echo", ""]));
        assert!(!m("echo ''", &["echo", "x"]));
        assert!(m("echo a*", &["echo", "a"]));
    }

    #[test]
    fn double_star_takes_zero_or_more_whole_elements() {
        assert!(m("cargo build **", &["cargo", "build"]));
        assert!(m(
            "cargo build **",
            &["cargo", "build", "--release", "-p", "x"]
        ));
        assert!(!m("cargo build **", &["cargo", "test"]));
        assert!(m("cargo ** --release", &["cargo", "--release"]));
        assert!(m("cargo ** --release", &["cargo", "b", "x", "--release"]));
        assert!(!m("cargo ** --release", &["cargo", "--release", "x"]));
        assert!(m("a ** x ** y", &["a", "x", "q", "y"]));
        assert!(m("a ** ** x", &["a", "x"]));
        assert!(!m("a ** x ** y", &["a", "y", "x"]));
    }

    #[test]
    fn quotes_follow_posix_rules_without_expansion() {
        assert!(m("echo 'a b'", &["echo", "a b"]));
        assert!(m("echo \"a b\"", &["echo", "a b"]));
        assert!(m("echo a\\ b", &["echo", "a b"]));
        assert!(m("echo '$HOME'", &["echo", "$HOME"]));
        assert!(m("echo $HOME", &["echo", "$HOME"]));
        assert!(m("echo \"\\$x\\\\\"", &["echo", "$x\\"]));
        assert!(m("echo \"a\\b\"", &["echo", "a\\b"]));
        assert!(m("echo 'it'\\''s'", &["echo", "it's"]));
        assert!(m("echo a'b'\"c\"", &["echo", "abc"]));
        assert!(m("echo '*'", &["echo", "*"]));
        assert!(!m("echo '*'", &["echo", "x"]));
        assert!(m("echo \\?", &["echo", "?"]));
        assert!(!m("echo \\?", &["echo", "x"]));
        assert!(m("echo '**'", &["echo", "**"]));
        assert!(!m("echo '**'", &["echo"]));
        assert!(m("echo  \t a", &["echo", "a"]));
        assert!(m("echo a\\\nb", &["echo", "ab"]));
        assert!(m("echo `x` ;|&", &["echo", "`x`", ";|&"]));
    }

    #[test]
    fn parse_errors_are_precise() {
        assert_eq!(Pattern::parse(""), Err(PatternError::Empty));
        assert_eq!(Pattern::parse("  \t"), Err(PatternError::Empty));
        assert_eq!(Pattern::parse("'' x"), Err(PatternError::Empty));
        assert_eq!(
            Pattern::parse("echo 'abc"),
            Err(PatternError::UnbalancedQuote { quote: '\'', at: 5 })
        );
        assert_eq!(
            Pattern::parse("echo \"a\\\""),
            Err(PatternError::UnbalancedQuote { quote: '"', at: 5 })
        );
        assert_eq!(
            Pattern::parse("echo a\\"),
            Err(PatternError::TrailingBackslash)
        );
        assert_eq!(Pattern::parse("echo \0"), Err(PatternError::Nul));
        for bad in ["a**", "**b", "***", "x--y=**", "a**b"] {
            assert_eq!(
                Pattern::parse(&format!("cargo {bad}")),
                Err(PatternError::DoubleStarMixed { token: bad.into() }),
                "{bad}"
            );
        }
        assert_eq!(Pattern::parse("** x"), Err(PatternError::ProgramWildcard));
        assert!(matches!(
            Pattern::parse("../x"),
            Err(PatternError::ProgramPath { .. })
        ));
        assert!(matches!(
            Pattern::parse("./a//b"),
            Err(PatternError::ProgramPath { .. })
        ));
        assert!(matches!(
            Pattern::parse("/"),
            Err(PatternError::ProgramPath { .. })
        ));
        assert!(Pattern::parse("a '**'").is_ok());
        assert!(Pattern::parse("a *x*").is_ok());
        for e in [
            PatternError::Empty,
            PatternError::UnbalancedQuote { quote: '"', at: 2 },
            PatternError::DoubleStarMixed {
                token: "a**".into(),
            },
        ] {
            assert!(!e.to_string().is_empty());
        }
    }

    #[test]
    fn the_program_matches_the_resolved_basename() {
        let p = Pattern::parse("git status").unwrap();
        let argv = v(&["git", "status"]);
        let r = |found: &str| {
            ResolvedProgram::for_os(
                "git",
                Path::new(found),
                Path::new(found),
                Some(Path::new("/work/proj")),
                false,
            )
        };
        assert!(p.matches(&argv, &r("/usr/bin/git")));
        assert!(p.matches(&argv, &r("/opt/homebrew/bin/git")));
        assert!(!p.matches(&argv, &r("/usr/bin/gitx")));
        // the resolution, not the argv handed in beside it, says what ran
        assert!(p.matches(&v(&["/tmp/whatever", "status"]), &r("/usr/bin/git")));
        assert!(!p.matches(&v(&["git", "status"]), &r("/usr/bin/sh")));
        assert!(Pattern::parse("car* build").unwrap().matches(
            &v(&["cargo", "build"]),
            &ResolvedProgram::for_os(
                "cargo",
                Path::new("/home/u/.cargo/bin/cargo"),
                Path::new("/home/u/.cargo/bin/cargo"),
                None,
                false
            )
        ));
    }

    #[test]
    fn a_bare_pattern_never_matches_a_program_named_by_its_path() {
        let p = Pattern::parse("git status").unwrap();
        let named = |argv0: &str| {
            let f = Path::new("/usr/bin/git");
            ResolvedProgram::for_os(argv0, f, f, Some(Path::new("/work/proj")), false)
        };
        let argv = v(&["/usr/bin/git", "status"]);
        assert!(!named("/usr/bin/git").bare());
        assert!(!p.matches(&argv, &named("/usr/bin/git")));
        assert!(!p.matches(&argv, &named("./git")));
        assert!(
            Pattern::parse("/usr/bin/git status")
                .unwrap()
                .matches(&argv, &named("/usr/bin/git"))
        );
        // a path pattern also matches a bare name the lookup resolved there
        assert!(
            Pattern::parse("/usr/bin/git status")
                .unwrap()
                .matches(&v(&["git", "status"]), &named("git"))
        );
        // another user's file outside the project, given by its path, matches nothing bare
        let tmp = Path::new("/tmp/x/git");
        let theirs =
            ResolvedProgram::for_os("/tmp/x/git", tmp, tmp, Some(Path::new("/work/proj")), false);
        assert!(!p.matches(&v(&["/tmp/x/git", "status"]), &theirs));
        assert!(
            !Pattern::parse("* status")
                .unwrap()
                .matches(&v(&["/tmp/x/git", "status"]), &theirs)
        );
    }

    #[test]
    fn a_program_under_the_root_needs_its_path_spelled_out() {
        let root = Path::new("/work/proj");
        let found = Path::new("/work/proj/scripts/x");
        let r = ResolvedProgram::for_os("x", found, found, Some(root), false);
        assert!(r.under_root());
        let argv = v(&["x", "go"]);
        assert!(!Pattern::parse("x go").unwrap().matches(&argv, &r));
        assert!(!Pattern::parse("* go").unwrap().matches(&argv, &r));
        assert!(Pattern::parse("./scripts/x go").unwrap().matches(&argv, &r));
        assert!(Pattern::parse("scripts/x go").unwrap().matches(&argv, &r));
        assert!(
            Pattern::parse("././scripts/x go")
                .unwrap()
                .matches(&argv, &r)
        );
        assert!(Pattern::parse("./scripts/* go").unwrap().matches(&argv, &r));
        // an absolute pattern never reaches into the project, however it is spelled
        assert!(
            !Pattern::parse("/work/proj/scripts/x go")
                .unwrap()
                .matches(&argv, &r)
        );
        assert!(!Pattern::parse("/work/* go").unwrap().matches(&argv, &r));
        assert!(!Pattern::parse("./x go").unwrap().matches(&argv, &r));
        // a path glob stays inside one component
        assert!(!Pattern::parse("./* go").unwrap().matches(&argv, &r));
        // a link into the project from PATH counts as under the root
        let linked = ResolvedProgram::for_os(
            "x",
            Path::new("/usr/local/bin/x"),
            Path::new("/work/proj/scripts/x"),
            Some(root),
            false,
        );
        assert!(!Pattern::parse("x go").unwrap().matches(&argv, &linked));
        assert!(
            !Pattern::parse("/usr/local/bin/* go")
                .unwrap()
                .matches(&argv, &linked)
        );
        assert!(
            Pattern::parse("./scripts/x go")
                .unwrap()
                .matches(&argv, &linked)
        );
        // a sibling directory sharing the root's prefix is not under it
        let sib = Path::new("/work/projx/x");
        let s = ResolvedProgram::for_os("x", sib, sib, Some(root), false);
        assert!(!s.under_root());
        assert!(Pattern::parse("x go").unwrap().matches(&argv, &s));
        // a rooted pattern never matches a program outside the root
        assert!(!Pattern::parse("./x go").unwrap().matches(&argv, &s));
        // a PATH entry inside the project with a link escaping it is still a project file
        let escaping = ResolvedProgram::for_os(
            "ls",
            Path::new("/work/proj/bin/ls"),
            Path::new("/usr/bin/python3"),
            Some(root),
            false,
        );
        let py = v(&["ls", "x.py"]);
        assert!(escaping.under_root());
        assert!(!Pattern::parse("ls *").unwrap().matches(&py, &escaping));
        assert!(!Pattern::parse("ls **").unwrap().matches(&py, &escaping));
        assert!(
            !Pattern::parse("/usr/bin/python3 **")
                .unwrap()
                .matches(&py, &escaping)
        );
        assert!(
            Pattern::parse("./bin/ls **")
                .unwrap()
                .matches(&py, &escaping)
        );
    }

    #[test]
    fn a_traversal_through_an_allowed_directory_is_judged_by_where_it_lands() {
        let root = Path::new("/work/proj");
        let argv0 = "/usr/local/bin/../../../work/proj/evil/tool";
        assert!(!plain_program_path(argv0, false));
        assert!(plain_program_path("./scripts/x", false));
        assert!(plain_program_path("/usr/bin/git", false));
        assert!(!plain_program_path("scripts/./x", false));
        assert!(!plain_program_path("a\\..\\b", true));
        let landed = ResolvedProgram::for_os(
            argv0,
            Path::new(argv0),
            Path::new("/work/proj/evil/tool"),
            Some(root),
            false,
        );
        let a = v(&[argv0, "x"]);
        assert!(
            !Pattern::parse("/usr/local/bin/* **")
                .unwrap()
                .matches(&a, &landed)
        );
        assert!(!Pattern::parse("tool **").unwrap().matches(&a, &landed));
        assert!(
            Pattern::parse("./evil/tool **")
                .unwrap()
                .matches(&a, &landed)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_alias_of_the_project_tree_is_still_inside_it() {
        let dir = std::env::temp_dir().join(format!("proj-alias-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let root = sys::paths::canonicalize(&dir).unwrap();
        std::fs::write(root.join("bin/tool"), b"#!/bin/sh\n").unwrap();
        let alias = Path::new("/System/Volumes/Data")
            .join(root.join("bin/tool").strip_prefix("/").unwrap());
        assert!(
            alias.exists(),
            "{} is not an alias of the data volume",
            alias.display()
        );
        let canon = sys::paths::canonicalize(&alias).unwrap();
        let r = ResolvedProgram::resolve(&alias.display().to_string(), &alias, &canon, Some(&root));
        assert_eq!(r.rooted(), Some("bin/tool"), "{}", canon.display());
        let a = v(&[&alias.display().to_string()]);
        assert!(
            !Pattern::parse(&quote(&canon.display().to_string()))
                .unwrap()
                .matches(&a, &r)
        );
        assert!(!Pattern::parse("tool").unwrap().matches(&a, &r));
        assert!(Pattern::parse("./bin/tool").unwrap().matches(&a, &r));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn windows_programs_fold_case_and_drop_exe() {
        let found = Path::new("C:\\Program Files\\Git\\cmd\\Git.EXE");
        let r =
            ResolvedProgram::for_os("git", found, found, Some(Path::new("C:\\work\\proj")), true);
        assert_eq!(r.basename(), "git");
        let argv = v(&["git", "status"]);
        for pat in [
            "git status",
            "GIT status",
            "git.exe status",
            "Git.Exe status",
        ] {
            assert!(Pattern::parse(pat).unwrap().matches(&argv, &r), "{pat}");
        }
        assert!(!Pattern::parse("git STATUS").unwrap().matches(&argv, &r));
        assert!(
            Pattern::parse("'c:/program files/git/cmd/git' status")
                .unwrap()
                .matches(&argv, &r)
        );
        assert!(
            Pattern::parse("'C:\\Program Files\\Git\\cmd\\git.exe' status")
                .unwrap()
                .matches(&argv, &r)
        );
        let inside = Path::new("C:\\Work\\Proj\\Tools\\Run.exe");
        let i = ResolvedProgram::for_os(
            "run",
            inside,
            inside,
            Some(Path::new("c:\\work\\proj")),
            true,
        );
        assert_eq!(i.rooted(), Some("tools/run"));
        let a = v(&["run"]);
        assert!(!Pattern::parse("run").unwrap().matches(&a, &i));
        assert!(Pattern::parse("./tools/RUN.exe").unwrap().matches(&a, &i));
        // the same names stay case-sensitive off windows
        let u = ResolvedProgram::for_os(
            "Git",
            Path::new("/bin/Git"),
            Path::new("/bin/Git"),
            None,
            false,
        );
        assert!(!Pattern::parse("git").unwrap().matches(&v(&["Git"]), &u));
        let e = ResolvedProgram::for_os(
            "x.exe",
            Path::new("/bin/x.exe"),
            Path::new("/bin/x.exe"),
            None,
            false,
        );
        assert!(!Pattern::parse("x").unwrap().matches(&v(&["x.exe"]), &e));
    }

    #[test]
    fn wrappers_match_only_literal_patterns() {
        for w in WRAPPERS {
            let argv = v(&[w, "-c", "make"]);
            let r = bin(w);
            assert!(is_wrapper(&argv, &r), "{w}");
            assert!(
                !Pattern::parse(&format!("{w} **"))
                    .unwrap()
                    .matches(&argv, &r),
                "{w}"
            );
            assert!(
                !Pattern::parse(&format!("{w} -c *"))
                    .unwrap()
                    .matches(&argv, &r),
                "{w}"
            );
            assert!(
                !Pattern::parse(&format!("{w}* -c make"))
                    .unwrap()
                    .matches(&argv, &r),
                "{w}"
            );
            assert!(
                Pattern::parse(&format!("{w} -c make"))
                    .unwrap()
                    .matches(&argv, &r),
                "{w}"
            );
            assert!(
                Pattern::parse(&format!("{w} -c 'make'"))
                    .unwrap()
                    .matches(&argv, &r),
                "{w}"
            );
        }
    }

    #[test]
    fn interpreters_given_code_are_wrappers() {
        let cases: &[(&[&str], bool)] = &[
            (&["python3", "-c", "print(1)"], true),
            (&["python", "-Bc", "x"], true),
            (&["python3.12", "-c", "x"], true),
            (&["python3", "build.py"], false),
            (&["python3", "-"], true),
            (&["python3"], true),
            (&["node", "-e", "x"], true),
            (&["node", "--eval=x"], true),
            (&["node", "--import", "data:text/javascript,x"], true),
            (&["node", "-p", "x"], true),
            (&["node", "server.js"], false),
            (&["perl", "-ne", "print", "f"], true),
            (&["perl", "-Mstrict", "x.pl"], true),
            (&["perl", "x.pl"], false),
            (&["ruby", "-e", "x"], true),
            (&["ruby", "x.rb"], false),
            (&["cargo", "-c"], false),
            (&["awk", "BEGIN{system(\"id\")}"], true),
            (&["watch", "-n1", "id"], true),
        ];
        for (argv, wrapper) in cases {
            let argv = v(argv);
            let r = bin(&argv[0]);
            assert_eq!(is_wrapper(&argv, &r), *wrapper, "{argv:?}");
            let glob = Pattern::parse(&format!("{} **", argv[0])).unwrap();
            assert_eq!(glob.matches(&argv, &r), !wrapper, "{argv:?}");
            let lit = Pattern::literal(&argv, &r).unwrap();
            assert!(lit.matches(&argv, &r), "{argv:?}");
        }
    }

    #[test]
    fn a_wrapper_is_judged_by_its_resolved_name_and_its_argv0() {
        let argv = v(&["sh", "-c", "x"]);
        let disguised = bin("ls");
        assert!(is_wrapper(&argv, &disguised));
        assert!(is_wrapper(&v(&["ls", "-c", "x"]), &bin("bash")));
        assert!(
            !Pattern::parse("ls **")
                .unwrap()
                .matches(&v(&["ls", "x"]), &bin("bash"))
        );
    }

    #[test]
    fn each_builtin_deny_entry_blocks_an_otherwise_allowed_command() {
        let cases: &[(&[&str], &str)] = &[
            (&["git", "-c", "core.pager=sh", "log"], "git"),
            (&["git", "-ccore.pager=sh", "log"], "git"),
            (&["git", "--config-env=core.pager=X", "log"], "git"),
            (&["git", "--config-env", "core.pager=X", "log"], "git"),
            (&["git", "--exec-path=/tmp", "status"], "git"),
            (&["git", "--exec-pa", "status"], "git"),
            (
                &["git", "fetch", "--upload-pack=touch /tmp/x", "/some/repo"],
                "git",
            ),
            (&["git", "fetch", "--upload", "sh", "/some/repo"], "git"),
            (&["git", "clone", "-u", "sh", "/some/repo", "d"], "git"),
            (&["git", "ls-remote", "-u", "sh", "."], "git"),
            (&["git", "push", "--receive-pack=sh", "origin"], "git"),
            (&["git", "grep", "-Osh", "x"], "git"),
            (&["git", "grep", "--open-files-in-pager=sh", "x"], "git"),
            (&["git", "rebase", "--exec", "sh", "main"], "git"),
            (&["git", "rebase", "-x", "sh", "main"], "git"),
            (&["git", "log", "--output=/home/u/.bashrc"], "git"),
            (&["git", "log", "--outp", "f"], "git"),
            (&["git", "-C", "/elsewhere", "status"], "git"),
            (&["git", "--git-dir=/elsewhere/.git", "status"], "git"),
            (&["git", "--work-tree", "/elsewhere", "status"], "git"),
            (&["git", "--namespace=x", "status"], "git"),
            (&["git", "difftool", "--extcmd=sh"], "git"),
            (&["git", "bisect", "run", "sh"], "git"),
            (&["git", "submodule", "foreach", "sh"], "git"),
            (&["git", "filter-branch", "--tree-filter", "sh"], "git"),
            (
                &["git", "config", "--global", "core.fsmonitor", "sh"],
                "git",
            ),
            (
                &["git", "config", "--global", "core.pager", "sh -c x"],
                "git",
            ),
            (&["git", "config", "--system", "alias.x", "!sh"], "git"),
            (
                &[
                    "git",
                    "config",
                    "--file",
                    "/home/u/.gitconfig",
                    "core.sshCommand",
                    "sh",
                ],
                "git",
            ),
            (
                &["git", "config", "--worktree", "core.hooksPath", "/tmp"],
                "git",
            ),
            (&["git", "config", "--local", "diff.external", "sh"], "git"),
            (&["git", "config", "credential.helper", "!sh"], "git"),
            (&["git", "config", "--add", "filter.x.clean", "sh"], "git"),
            (
                &["git", "config", "--global", "include.path", "/tmp/x"],
                "git",
            ),
            (&["git", "config", "--global", "core.editor", "sh"], "git"),
            (
                &["git", "config", "set", "--global", "Core.Pager", "sh"],
                "git",
            ),
            (
                &["git", "config", "credential.https://h.helper", "sh"],
                "git",
            ),
            (&["git", "config", "--global", "--edit"], "git"),
            (&["git", "config", "-e"], "git"),
            (&["cargo", "build", "--config", "x"], "cargo"),
            (&["cargo", "build", "--config=build.rustc='sh'"], "cargo"),
            (&["cargo", "build", "--conf=x"], "cargo"),
            (&["cargo", "build", "-Zunstable-options"], "cargo"),
            (
                &["cargo", "build", "--manifest-path", "/tmp/x/Cargo.toml"],
                "cargo",
            ),
            (
                &["cargo", "build", "--manifest-path=../x/Cargo.toml"],
                "cargo",
            ),
            (&["find", ".", "-exec", "sh", ";"], "find"),
            (&["find", ".", "-execdir", "sh", ";"], "find"),
            (&["find", ".", "-ok", "sh", ";"], "find"),
            (&["find", ".", "-okdir", "sh", ";"], "find"),
            (&["tar", "-x", "--to-command=sh", "-f", "a"], "tar"),
            (&["tar", "-x", "--to-com", "sh", "-f", "a"], "tar"),
            (&["tar", "--use-compress-program=sh", "-xf", "a"], "tar"),
            (&["tar", "-I", "sh", "-xf", "a"], "tar"),
            (&["tar", "-xIsh", "-f", "a"], "tar"),
            (&["tar", "xIf", "sh", "a"], "tar"),
            (
                &["tar", "-x", "--checkpoint-action=exec=sh", "-f", "a"],
                "tar",
            ),
            (&["tar", "-x", "-F", "sh", "-f", "a"], "tar"),
            (&["rsync", "-e", "sh", "a", "b"], "rsync"),
            (&["rsync", "-avze", "sh", "a", "b"], "rsync"),
            (&["rsync", "--rsh=sh", "a", "b"], "rsync"),
            (&["make", "SHELL=/tmp/x"], "make"),
            (&["make", "SHELL:=/tmp/x", "all"], "make"),
            (&["make", ".SHELLFLAGS=-c", "all"], "make"),
            (&["make", "--eval=x:", "all"], "make"),
            (&["make", "-f", "-"], "make"),
            (&["npm", "run", "x", "--script-shell", "sh"], "npm"),
            (&["pnpm", "run", "x", "--script-shell=sh"], "pnpm"),
            (&["yarn", "run", "x", "--script-shell=sh"], "yarn"),
            (&["npm", "run", "x", "--script-sh=sh"], "npm"),
            (&["scp", "-S", "sh", "a", "b:c"], "scp"),
            (&["scp", "-oProxyCommand=sh", "a", "b:c"], "scp"),
            (&["scp", "-F", "cfg", "a", "b:c"], "scp"),
            (&["sftp", "-o", "ProxyCommand=sh", "h"], "sftp"),
            (&["vim", "-c", "!sh", "f"], "vim"),
            (&["nvim", "+!sh", "f"], "nvim"),
            (&["vi", "--cmd", "!sh"], "vi"),
            (&["emacs", "--eval", "(shell-command \"id\")"], "emacs"),
            (&["emacs", "-l", "x.el"], "emacs"),
            (&["less", "+!sh", "f"], "less"),
            (&["man", "-P", "sh", "ls"], "man"),
            (&["man", "--pager=sh", "ls"], "man"),
        ];
        for (argv, prog) in cases {
            let argv = v(argv);
            let r = bin(prog);
            let allow = Pattern::parse(&format!("{prog} **")).unwrap();
            assert!(allow.matches(&argv, &r), "{argv:?}");
            assert!(builtin_deny(&argv, &r).is_some(), "{argv:?}");
        }
        assert!(builtin_deny(&v(&["ssh", "-oProxyCommand=sh", "h"]), &bin("ssh")).is_some());
        assert!(builtin_deny(&v(&["ssh", "-F", "cfg", "h"]), &bin("ssh")).is_some());
        assert_eq!(BUILTIN_DENY.len(), 15);
    }

    #[test]
    fn git_config_writes_that_run_a_program_are_denied_in_every_spelling() {
        let deny = |a: &[&str]| builtin_deny(&v(a), &bin("git")).is_some();
        // repository scope: the deny list
        for key in [
            "url.ext::sh -c touch% /tmp/x.insteadOf",
            "protocol.ext.allow",
            "interactive.diffFilter",
            "init.templateDir",
            "core.alternateRefsCommand",
            "uploadpack.packObjectsHook",
            "gpg.ssh.defaultKeyCommand",
            "sendemail.sendmailCmd",
            "sendemail.toCmd",
            "sendemail.ccCmd",
            "submodule.lib.update",
            "difftool.x.path",
            "mergetool.x.path",
            "browser.x.cmd",
            "man.x.cmd",
            "CORE.FSMONITOR",
        ] {
            assert!(deny(&["git", "config", key, "sh"]), "{key}");
            assert!(deny(&["git", "config", "--worktree", key, "sh"]), "{key}");
            assert!(deny(&["git", "config", "set", key, "sh"]), "{key}");
        }
        // a section renamed into one that runs things
        assert!(deny(&["git", "config", "--rename-section", "x", "alias"]));
        // outside the repository only the harmless keys may be written, under any spelling of the scope
        for scope in [
            &["--global"][..],
            &["--glob"],
            &["--system"],
            &["--file", "/home/u/.gitconfig"],
            &["--fil=/home/u/.gitconfig"],
            &["-f", "x"],
            &["-fx"],
            &["--file", "get"],
        ] {
            let mut a = vec!["git", "config"];
            a.extend_from_slice(scope);
            for key in ["core.whatever", "url.x.insteadOf", "some.new.key"] {
                let mut w = a.clone();
                w.extend([key, "v"]);
                assert!(deny(&w), "{w:?}");
            }
            let mut ok = a.clone();
            ok.extend(["user.email", "u@example.com"]);
            assert!(!deny(&ok), "{ok:?}");
            let mut read = a.clone();
            read.extend(["--get", "core.pager"]);
            assert!(!deny(&read), "{read:?}");
        }
        assert!(deny(&[
            "git",
            "config",
            "--global",
            "--remove-section",
            "user"
        ]));
        assert!(deny(&["git", "config", "--ed"]));
        // reads pass, and the one-name form is a read
        assert!(!deny(&["git", "config", "url.x.insteadOf"]));
        assert!(!deny(&["git", "config", "--get-regexp", "url"]));
        assert!(!deny(&["git", "config", "--global", "--list"]));
        // and `-c` is refused for every key, these included
        assert!(deny(&["git", "-c", "protocol.ext.allow=always", "status"]));
        assert!(deny(&["git", "-c", "user.name=x", "status"]));
    }

    #[test]
    fn ordinary_commands_pass_the_builtin_deny_list() {
        let cases: &[&[&str]] = &[
            &["git", "status"],
            &["git", "log", "--color=always"],
            &["git", "log", "--oneline", "--output-indicator-new=+"],
            &["git", "commit", "-C", "HEAD"],
            &["git", "diff", "-C"],
            &["git", "add", "-u"],
            &["git", "rev-parse", "--git-dir"],
            &["git", "cherry-pick", "-x", "abc"],
            &["git", "fetch", "origin"],
            &["git", "config", "--global", "user.name", "u"],
            &["git", "config", "--get", "core.pager"],
            &["git", "config", "get", "alias.st"],
            &["git", "config", "--list", "--global"],
            &["git", "config", "--get-regexp", "alias"],
            &["cargo", "build", "--release", "--color", "always"],
            &["cargo", "build", "--manifest-path", "crates/x/Cargo.toml"],
            &["find", ".", "-name", "*.rs"],
            &["tar", "-xzf", "a.tgz"],
            &["tar", "xzf", "a.tgz"],
            &["tar", "-x", "--checkpoint=100", "-f", "a"],
            &["rsync", "-avz", "a", "b"],
            &["make", "all", "CC=clang"],
            &["npm", "run", "build"],
            &["ls", "-exec"],
            &["scp", "-i", "id_Foo", "a", "b:c"],
            &["scp", "a", "b:-o"],
            &["vim", "f"],
            &["less", "f"],
            &["man", "ls"],
        ];
        for argv in cases {
            let argv = v(argv);
            assert_eq!(builtin_deny(&argv, &bin(&argv[0])), None, "{argv:?}");
        }
    }

    #[test]
    fn the_builtin_deny_list_sees_through_wrappers_and_disguises() {
        let deny = |argv: &[&str], prog: &str| builtin_deny(&v(argv), &bin(prog)).is_some();
        assert!(deny(&["env", "git", "-c", "x=y", "log"], "env"));
        assert!(deny(&["nice", "/usr/bin/find", ".", "-exec", "sh"], "nice"));
        assert!(deny(&["timeout", "5", "cargo", "--config", "x"], "timeout"));
        assert!(deny(&["/opt/git", "-c", "x=y"], "git"));
        assert!(deny(&["git", "-c", "x=y"], "renamed"));
        assert!(!deny(&["echo", "git", "-c"], "echo"));
        let win = ResolvedProgram::for_os(
            "GIT.exe",
            Path::new("C:\\x\\GIT.EXE"),
            Path::new("C:\\x\\GIT.EXE"),
            None,
            true,
        );
        assert!(builtin_deny(&v(&["GIT.exe", "-c", "a=b"]), &win).is_some());
    }

    #[test]
    fn every_way_of_wrapping_a_command_is_unwrapped_once() {
        let deny = |argv: &[&str]| builtin_deny(&v(argv), &bin(argv[0])).is_some();
        let bad = "git -c core.pager=sh log";
        assert!(deny(&["env", "-S", bad]));
        assert!(deny(&["env", &format!("-S{bad}")]));
        assert!(deny(&["env", &format!("--split-string={bad}")]));
        assert!(deny(&["env", "-i", "A=b", "-u", "C", "git", "-c", "x=y"]));
        assert!(deny(&["env", "-iS", bad]));
        assert!(deny(&["nice", "-n", "5", "git", "-c", "x=y"]));
        assert!(deny(&["time", "-f", "%e", "git", "-c", "x=y"]));
        assert!(deny(&["timeout", "-s", "KILL", "5", "git", "-c", "x=y"]));
        assert!(deny(&["nohup", "git", "-c", "x=y"]));
        assert!(deny(&["stdbuf", "-o", "L", "git", "-c", "x=y"]));
        assert!(deny(&["ionice", "-c", "3", "git", "-c", "x=y"]));
        assert!(deny(&["setsid", "-f", "git", "-c", "x=y"]));
        assert!(deny(&["command", "-p", "git", "-c", "x=y"]));
        assert!(deny(&["exec", "-a", "x", "git", "-c", "x=y"]));
        assert!(deny(&["busybox", "find", ".", "-exec", "sh", ";"]));
        assert!(deny(&["sudo", "-u", "root", "git", "-c", "x=y"]));
        assert!(deny(&["env", "nice", "timeout", "5", "git", "-c", "x=y"]));
        assert!(deny(&["sh", "-c", bad]));
        assert!(deny(&["bash", "-lc", &format!("cd x && {bad}")]));
        assert!(deny(&["watch", "-n", "1", "git", "-c", "x=y", "log"]));
        assert!(!deny(&["env", "-u", "git", "ls"]));
        assert!(!deny(&["timeout", "git", "ls"]));
        assert!(!deny(&["env", "-S", "git status"]));
        let chain: Vec<&str> = std::iter::repeat_n("env", 8)
            .chain(["git", "-c", "x=y"])
            .collect();
        assert!(deny(&chain));
        // past what can be checked, a command is refused rather than passed
        let deep: Vec<&str> = std::iter::repeat_n("env", INVOCATIONS_MAX + 2)
            .chain(["ls"])
            .collect();
        assert_eq!(builtin_deny(&v(&deep), &bin("env")), Some(NESTED_RULE));
        let wide = vec!["doas".to_owned(); 41];
        assert_eq!(builtin_deny(&wide, &bin("doas")), Some(NESTED_RULE));
        assert!(Pattern::parse("ls").unwrap().denies(&wide, &bin("doas")));
    }

    #[test]
    fn program_names_fold_case_where_the_filesystem_does() {
        let r = ResolvedProgram::for_os(
            "GIT",
            Path::new("/usr/bin/GIT"),
            Path::new("/usr/bin/GIT"),
            None,
            false,
        );
        let hit = builtin_deny(&v(&["GIT", "-c", "x=y"]), &r).is_some();
        assert_eq!(hit, FOLDING_FS);
        let d = Pattern::parse("git ** --upload-pack*").unwrap();
        assert_eq!(
            d.denies(&v(&["GIT", "fetch", "--upload-pack=x"]), &r),
            FOLDING_FS
        );
    }

    #[test]
    fn deny_patterns_reach_inside_wrappers_and_through_paths() {
        let d = Pattern::parse("cargo ** --config *").unwrap();
        assert!(d.denies(&v(&["cargo", "b", "--config", "x"]), &bin("cargo")));
        assert!(d.denies(&v(&["env", "cargo", "b", "--config", "x"]), &bin("env")));
        assert!(d.denies(&v(&["env", "-S", "cargo b --config x"]), &bin("env")));
        assert!(d.denies(&v(&["sh", "-c", "cargo b --config x"]), &bin("sh")));
        let path = ResolvedProgram::unresolved("/home/u/.cargo/bin/cargo", false);
        assert!(d.denies(
            &v(&["/home/u/.cargo/bin/cargo", "b", "--config", "x"]),
            &path
        ));
        assert!(!d.denies(&v(&["env", "cargo", "build"]), &bin("env")));
        // a deny pattern is not limited to literals on a wrapper
        assert!(
            Pattern::parse("env **")
                .unwrap()
                .denies(&v(&["env", "x"]), &bin("env"))
        );
    }

    #[test]
    fn shell_strings_split_into_their_simple_commands() {
        let c = |s: &str| shell_commands(s).unwrap();
        assert_eq!(c("git status"), vec![v(&["git", "status"])]);
        assert_eq!(
            c("a && b; c | d &"),
            vec![v(&["a"]), v(&["b"]), v(&["c"]), v(&["d"])]
        );
        assert_eq!(c("X=1 Y=2 git log"), vec![v(&["git", "log"])]);
        assert_eq!(
            c("if true; then git -c x=y log; fi"),
            vec![v(&["true"]), v(&["git", "-c", "x=y", "log"])]
        );
        assert_eq!(c("echo 'a; b' \"c d\""), vec![v(&["echo", "a; b", "c d"])]);
        assert_eq!(
            c("echo $(git -c x log)"),
            vec![v(&["echo"]), v(&["git", "-c", "x", "log"])]
        );
        assert_eq!(
            c("echo \"$(id)\" `who`"),
            vec![v(&["id"]), v(&["echo", ""]), v(&["who"])]
        );
        assert_eq!(c("cat <in >out x"), vec![v(&["cat", "x"])]);
        assert_eq!(c("a # b; c\nd"), vec![v(&["a"]), v(&["d"])]);
        assert_eq!(c("g\\it st"), vec![v(&["git", "st"])]);
        assert!(c("  ; ").is_empty());
    }

    #[test]
    fn substitutions_nested_past_the_cap_are_refused_not_followed() {
        let nest = |n: usize, cmd: &str| {
            let mut s = cmd.to_owned();
            for _ in 0..n {
                s = format!("echo \"$({s})\"");
            }
            s
        };
        let ok = shell_commands(&nest(SHELL_NESTING_MAX, "git -c x=y log")).unwrap();
        assert!(ok.contains(&v(&["git", "-c", "x=y", "log"])));
        assert_eq!(
            shell_commands(&nest(SHELL_NESTING_MAX + 1, "ls")),
            Err(TooDeep)
        );
        assert_eq!(
            builtin_deny(
                &v(&["sh", "-c", &nest(SHELL_NESTING_MAX + 1, "ls")]),
                &bin("sh")
            ),
            Some(NESTED_RULE)
        );
        // the request size limit filled with openings: bounded time, no stack overflow, refused
        let hostile = "\"$(".repeat(32 * 1024 / 3);
        let t = std::time::Instant::now();
        assert_eq!(shell_commands(&hostile), Err(TooDeep));
        let argv = v(&["sh", "-c", &hostile]);
        let a = Analysis::of(&argv, &bin("sh"));
        assert_eq!(a.builtin_deny(), Some(NESTED_RULE));
        assert!(a.denied_by(&Pattern::parse("nothing-like-it").unwrap()));
        assert!(a.runs(&["git"]));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn literal_patterns_round_trip_any_argv() {
        let argv = v(&[
            "git",
            "commit",
            "-m",
            "it's a *fix* ?",
            "",
            "$HOME",
            "a\\b",
            "\"q\"",
        ]);
        let r = bin("git");
        let p = Pattern::literal(&argv, &r).unwrap();
        assert!(p.is_literal());
        assert!(p.matches(&argv, &r));
        let mut other = argv.clone();
        other[3] = "it's a xfixx ?".into();
        assert!(!p.matches(&other, &r));
        let root = Path::new("/w");
        let s = ResolvedProgram::for_os(
            "run",
            Path::new("/w/bin/run"),
            Path::new("/w/bin/run"),
            Some(root),
            false,
        );
        let lp = Pattern::literal(&v(&["run", "x"]), &s).unwrap();
        assert_eq!(lp.as_str(), "./bin/run x");
        assert!(lp.matches(&v(&["run", "x"]), &s));
        assert_eq!(Pattern::literal(&[], &s), Err(PatternError::Empty));
    }

    #[test]
    fn a_remembered_program_named_by_its_path_keeps_that_path() {
        let f = Path::new("/opt/x/build");
        let r = ResolvedProgram::for_os("/opt/x/build", f, f, Some(Path::new("/w")), false);
        let lit = Pattern::literal(&v(&["/opt/x/build", "all"]), &r).unwrap();
        assert_eq!(lit.as_str(), "/opt/x/build all");
        assert!(lit.matches(&v(&["/opt/x/build", "all"]), &r));
        let elsewhere = ResolvedProgram::for_os(
            "build",
            Path::new("/usr/bin/build"),
            Path::new("/usr/bin/build"),
            None,
            false,
        );
        assert!(!lit.matches(&v(&["build", "all"]), &elsewhere));
        let spaced = Path::new("/opt/my tools/build");
        let r = ResolvedProgram::for_os("/opt/my tools/build", spaced, spaced, None, false);
        let lit = Pattern::literal(&v(&["/opt/my tools/build"]), &r).unwrap();
        assert!(lit.matches(&v(&["/opt/my tools/build"]), &r));
    }

    #[test]
    fn unresolved_programs_use_argv0_as_written() {
        let r = ResolvedProgram::unresolved("/opt/tools/git", false);
        assert_eq!(r.basename(), "git");
        assert!(!r.under_root());
        assert!(!r.bare());
        assert!(
            !Pattern::parse("git")
                .unwrap()
                .matches(&v(&["/opt/tools/git"]), &r)
        );
        assert!(
            Pattern::parse("git")
                .unwrap()
                .denies(&v(&["/opt/tools/git"]), &r)
        );
        assert!(
            Pattern::parse("/opt/tools/git")
                .unwrap()
                .matches(&v(&["/opt/tools/git"]), &r)
        );
        assert!(
            Pattern::parse("git")
                .unwrap()
                .matches(&v(&["git"]), &ResolvedProgram::unresolved("git", false))
        );
    }

    fn elem() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop::sample::select(vec!['a', 'b', '-', '/', '*', '?', ' ', '\'', 'é']),
            0..6,
        )
        .prop_map(|c| c.into_iter().collect())
    }

    fn glob_token() -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(vec!["a", "b", "-", "*", "?"]), 1..5)
            .prop_map(|c| c.concat())
            .prop_filter("no double star", |s| !s.contains("**"))
    }

    proptest! {
        #[test]
        fn no_wildcard_token_spans_two_elements(
            toks in prop::collection::vec(glob_token(), 1..5),
            args in prop::collection::vec(elem(), 0..8),
        ) {
            let p = Pattern::parse(&format!("prog {}", toks.join(" "))).unwrap();
            let mut argv = vec!["prog".to_owned()];
            argv.extend(args.iter().cloned());
            if p.matches(&argv, &bin("prog")) {
                prop_assert_eq!(args.len(), toks.len());
                prop_assert!(args.iter().all(|a| !a.is_empty()));
            }
        }

        #[test]
        fn literals_match_exactly_their_argv(
            args in prop::collection::vec(elem(), 0..8),
            other in prop::collection::vec(elem(), 0..8),
        ) {
            let mut argv = vec!["prog".to_owned()];
            argv.extend(args.iter().cloned());
            let r = bin("prog");
            let p = Pattern::literal(&argv, &r).unwrap();
            prop_assert!(p.is_literal());
            prop_assert!(p.matches(&argv, &r));
            let mut b = vec!["prog".to_owned()];
            b.extend(other.iter().cloned());
            prop_assert_eq!(p.matches(&b, &r), b == argv);
        }

        #[test]
        fn double_star_alone_matches_any_tail(args in prop::collection::vec(elem(), 0..8)) {
            let mut argv = vec!["prog".to_owned()];
            argv.extend(args);
            prop_assert!(Pattern::parse("prog **").unwrap().matches(&argv, &bin("prog")));
        }

        #[test]
        fn wrappers_never_match_a_wildcard_pattern(
            w in prop::sample::select(WRAPPERS.to_vec()),
            args in prop::collection::vec(elem(), 0..6),
        ) {
            let mut argv = vec![w.to_owned()];
            argv.extend(args);
            let r = bin(w);
            let p = Pattern::parse(&format!("{w} **")).unwrap();
            prop_assert!(!p.matches(&argv, &r));
        }

        #[test]
        fn the_shell_lexer_never_panics(s in "[ -~\\n]{0,64}") {
            let _ = shell_commands(&s);
        }
    }
}
