// a job's environment: empty, then the node's pass list, then the caller's allowed names, then what the
// node sets itself, then proj's own two
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::Path,
};

pub const JOB_VAR: &str = "PROJ_EXEC_JOB";
pub const CALLER_VAR: &str = "PROJ_EXEC_CALLER";
pub const CALLER_VARS_MAX: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvPolicy {
    // names copied from the node's own environment; `*` and `?` glob
    pub pass: Vec<String>,
    // names a caller may set; the same globs, and never one of the refused names
    pub caller: Vec<String>,
}

impl EnvPolicy {
    pub fn standard() -> Self {
        let common = [
            "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_*", "TZ", "TMPDIR", "TERM",
        ];
        // without these windows programs cannot find the system, a temp directory or their profile
        let windows: &[&str] = if cfg!(windows) {
            &[
                "SystemRoot",
                "PATHEXT",
                "TEMP",
                "TMP",
                "USERPROFILE",
                "COMSPEC",
                "ProgramData",
                "APPDATA",
                "LOCALAPPDATA",
            ]
        } else {
            &[]
        };
        Self {
            pass: common
                .iter()
                .chain(windows)
                .map(|s| (*s).to_owned())
                .collect(),
            caller: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Built {
    pub vars: Vec<(OsString, OsString)>,
    // caller-supplied names that were not set, for the audit log; never their values
    pub dropped: Vec<String>,
}

// a refused name: literal parts in order with any text between them, the first anchored at the start
// unless `open_start`, the last at the end unless `open_end`
#[derive(Clone, Copy)]
struct Refusal {
    parts: &'static [&'static str],
    open_start: bool,
    open_end: bool,
}

const fn exact(parts: &'static [&'static str]) -> Refusal {
    Refusal {
        parts,
        open_start: false,
        open_end: false,
    }
}

const fn prefix(parts: &'static [&'static str]) -> Refusal {
    Refusal {
        parts,
        open_start: false,
        open_end: true,
    }
}

const fn infix(parts: &'static [&'static str]) -> Refusal {
    Refusal {
        parts,
        open_start: true,
        open_end: true,
    }
}

// names that carry secrets, locate proj, or make a program load code or config the node did not choose:
// the environment twins of what the built-in deny list refuses on the command line
const REFUSED_EXACT: &[&str] = &[
    "SSH_AUTH_SOCK",
    "PATH",
    "HOME",
    "ZDOTDIR",
    "XDG_CONFIG_HOME",
    "XDG_CONFIG_DIRS",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
    "PS4",
    "SHELLOPTS",
    "BASHOPTS",
    "PAGER",
    "EDITOR",
    "VISUAL",
    "MAKEFLAGS",
    "MFLAGS",
    "GNUMAKEFLAGS",
    "MAKEFILES",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "RUSTC",
    "RUSTDOC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTFLAGS",
    "RUSTDOCFLAGS",
    "CARGO_HOME",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_ENCODED_RUSTDOCFLAGS",
    "GOFLAGS",
    "GOROOT",
    "GOPATH",
    "GOPROXY",
    "GOENV",
    "GOTOOLCHAIN",
    "OPENSSL_CONF",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];
const REFUSED_PREFIX: &[&str] = &[
    "PROJ_",
    "AWS_",
    "GITHUB_",
    "LD_",
    "DYLD_",
    "GIT_",
    "NPM_CONFIG_",
    "BASH_FUNC_",
    "CARGO_BUILD_",
];
const REFUSED_SHAPES: &[Refusal] = &[
    exact(&["CARGO_TARGET_", "_RUNNER"]),
    exact(&["CARGO_TARGET_", "_LINKER"]),
    exact(&["CARGO_TARGET_", "_RUSTFLAGS"]),
    exact(&["CARGO_TARGET_", "_RUSTDOCFLAGS"]),
];
// names that look like secrets
const SECRET_INFIX: &[&str] = &["TOKEN", "SECRET", "PASSWORD"];
const SECRET_SUFFIX: Refusal = Refusal {
    parts: &["_KEY"],
    open_start: true,
    open_end: false,
};

fn named_refusals() -> impl Iterator<Item = Refusal> {
    let one = std::slice::from_ref::<&'static str>;
    REFUSED_EXACT
        .iter()
        .map(move |n| exact(one(n)))
        .chain(REFUSED_PREFIX.iter().map(move |n| prefix(one(n))))
        .chain(REFUSED_SHAPES.iter().copied())
}

fn refusals() -> impl Iterator<Item = Refusal> {
    let one = std::slice::from_ref::<&'static str>;
    named_refusals()
        .chain(SECRET_INFIX.iter().map(move |n| infix(one(n))))
        .chain([SECRET_SUFFIX])
}

impl Refusal {
    fn matches(&self, name: &str) -> bool {
        let (mut lo, mut hi, mut parts) = (0, name.len(), self.parts);
        if !self.open_start {
            let Some((f, r)) = parts.split_first() else {
                return false;
            };
            if !name.starts_with(f) {
                return false;
            }
            (lo, parts) = (f.len(), r);
        }
        if !self.open_end {
            let Some((l, r)) = parts.split_last() else {
                return lo == hi;
            };
            if hi < lo + l.len() || !name.ends_with(l) {
                return false;
            }
            (hi, parts) = (hi - l.len(), r);
        }
        for p in parts {
            match name[lo..hi].find(p) {
                Some(i) => lo += i + p.len(),
                None => return false,
            }
        }
        true
    }

    // whether some name matching the glob `pat` is refused: the glob's positions are an automaton, run
    // over the literal parts with any text allowed between them
    fn reachable_by(&self, pat: &[u8]) -> bool {
        let n = pat.len();
        let close = |mut s: Vec<bool>| {
            for p in 0..n {
                if s[p] && pat[p] == b'*' {
                    s[p + 1] = true;
                }
            }
            s
        };
        let any_text = |s: Vec<bool>| {
            let from = s.iter().position(|x| *x);
            (0..=n)
                .map(|p| from.is_some_and(|f| p >= f))
                .collect::<Vec<_>>()
        };
        let read = |s: Vec<bool>, lit: &str| {
            lit.bytes().fold(s, |s, c| {
                let mut next = vec![false; n + 1];
                for p in 0..n {
                    if !s[p] {
                        continue;
                    }
                    match pat[p] {
                        b'*' => next[p] = true,
                        b'?' => next[p + 1] = true,
                        x if x == c => next[p + 1] = true,
                        _ => {}
                    }
                }
                close(next)
            })
        };
        let mut start = vec![false; n + 1];
        start[0] = true;
        let mut s = close(start);
        if self.open_start {
            s = any_text(s);
        }
        for (i, part) in self.parts.iter().enumerate() {
            s = read(s, part);
            if i + 1 < self.parts.len() || self.open_end {
                s = any_text(s);
            }
        }
        if self.open_end {
            s.contains(&true)
        } else {
            s[n]
        }
    }
}

// names a caller may never set, compared without case on every platform
pub fn refused(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    refusals().any(|r| r.matches(&up))
}

// a caller glob that would let a named refused variable through, such as a bare `*`; the policy file is
// refused. secret-looking names are left to `refused`, since any `*` could reach one
pub fn glob_reaches_refused(pat: &str) -> bool {
    let up = pat.to_ascii_uppercase();
    named_refusals().any(|r| r.reachable_by(up.as_bytes()))
}

// names that locate proj's own config, token or identity; never copied in from the node either
fn proj_owned(name: &str) -> bool {
    name.to_ascii_uppercase().starts_with("PROJ_")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0']) && name.len() <= 256
}

fn fold(name: &str) -> String {
    if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    }
}

fn glob(pat: &[u8], s: &[u8]) -> bool {
    let (mut p, mut i) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while i < s.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == s[i]) {
            p += 1;
            i += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            back = Some((p, i));
            p += 1;
        } else if let Some((bp, bi)) = back {
            p = bp + 1;
            i = bi + 1;
            back = Some((bp, bi + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|&c| c == b'*')
}

pub fn listed(list: &[String], name: &str) -> bool {
    let n = fold(name);
    list.iter().any(|p| glob(fold(p).as_bytes(), n.as_bytes()))
}

// set on every job: less refuses its shell and editor commands, which a terminal job could reach
pub fn job_vars() -> Vec<(String, String)> {
    vec![("LESSSECURE".into(), "1".into())]
}

// the node's own variables for a job that runs git: what proj's own git calls in a shared tree run with
// (git::SHARED_CONFIG) and the job-only git::JOB_CONFIG as command-scope config, which outranks any
// repository's, and repository discovery that stops at the project root
pub fn git_vars(root: &Path) -> Vec<(String, String)> {
    let config = crate::git::SHARED_CONFIG
        .iter()
        .chain(crate::git::JOB_CONFIG.iter());
    let mut v = vec![(
        "GIT_CONFIG_COUNT".to_owned(),
        config.clone().count().to_string(),
    )];
    for (i, kv) in config.enumerate() {
        let (k, val) = kv.split_once('=').unwrap_or((kv, ""));
        v.push((format!("GIT_CONFIG_KEY_{i}"), k.to_owned()));
        v.push((format!("GIT_CONFIG_VALUE_{i}"), val.to_owned()));
    }
    if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
        v.push((
            "GIT_CEILING_DIRECTORIES".to_owned(),
            parent.display().to_string(),
        ));
    }
    v
}

// `own` comes from the node, never the caller, and overrides both the pass list and the caller
pub fn build<I>(
    policy: &EnvPolicy,
    node: I,
    caller_vars: &[(String, String)],
    own: &[(String, String)],
    job: u64,
    caller: &str,
) -> Built
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut out: BTreeMap<String, (OsString, OsString)> = BTreeMap::new();
    for (k, v) in node {
        let Some(name) = k.to_str() else { continue };
        if valid_name(name) && !proj_owned(name) && listed(&policy.pass, name) {
            out.insert(fold(name), (k.clone(), v));
        }
    }
    let mut dropped = Vec::new();
    for (i, (k, v)) in caller_vars.iter().enumerate() {
        let ok = i < CALLER_VARS_MAX
            && valid_name(k)
            && !v.contains('\0')
            && !refused(k)
            && listed(&policy.caller, k);
        if ok {
            out.insert(fold(k), (OsString::from(k), OsString::from(v)));
        } else if !dropped.contains(k) {
            dropped.push(k.clone());
        }
    }
    for (k, v) in own {
        out.insert(fold(k), (k.into(), v.into()));
    }
    for (k, v) in [
        (JOB_VAR, format!("{job:016x}")),
        (CALLER_VAR, caller.to_owned()),
    ] {
        out.insert(fold(k), (k.into(), v.into()));
    }
    Built {
        vars: out.into_values().collect(),
        dropped,
    }
}

pub fn get<'a>(b: &'a Built, name: &str) -> Option<&'a OsStr> {
    let n = fold(name);
    b.vars
        .iter()
        .find(|(k, _)| k.to_str().is_some_and(|k| fold(k) == n))
        .map(|(_, v)| v.as_os_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn names(b: &Built) -> Vec<String> {
        b.vars
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn every_refused_name_is_refused_in_any_case() {
        let bad = [
            "PROJ_HOME",
            "proj_token",
            "GITHUB_TOKEN",
            "MY_TOKEN_FILE",
            "db_secret",
            "PGPASSWORD",
            "SIGNING_KEY",
            "aws_region",
            "GITHUB_ACTIONS",
            "SSH_AUTH_SOCK",
            "LD_PRELOAD",
            "ld_library_path",
            "DYLD_INSERT_LIBRARIES",
            "PATH",
            "Path",
            "BASH_ENV",
            "ENV",
            "NODE_OPTIONS",
            "PYTHONSTARTUP",
            "RUSTC_WRAPPER",
            "GIT_SSH_COMMAND",
            "git_dir",
            "MAKEFLAGS",
            "MFLAGS",
            "GNUMAKEFLAGS",
            "NPM_CONFIG_SCRIPT_SHELL",
            "npm_config_script_shell",
            "npm_config_userconfig",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "cargo_target_aarch64_apple_darwin_linker",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "PERL5OPT",
            "PERL5LIB",
            "RUBYOPT",
            "RUBYLIB",
            "PYTHONPATH",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "ZDOTDIR",
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_CONFIG_DIRS",
            "PAGER",
            "EDITOR",
            "VISUAL",
            "PROMPT_COMMAND",
            "PS4",
            "BASH_FUNC_ls%%",
            "OPENSSL_CONF",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "HTTP_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NODE_PATH",
            "GOFLAGS",
            "GOROOT",
            "GOPATH",
            "GOPROXY",
            "API_KEY_KEY",
        ];
        for n in bad {
            assert!(refused(n), "{n} should be refused");
        }
        for n in [
            "CARGO_TARGET_DIR",
            "CARGO_TERM_COLOR",
            "HOMEBREW_NO_ANALYTICS",
        ] {
            assert!(!refused(n), "{n} should be allowed");
        }
        for n in [
            "RUST_LOG",
            "CI",
            "KEYBOARD",
            "ENVIRONMENT",
            "MY_KEYS",
            "TERM",
        ] {
            assert!(!refused(n), "{n} should be allowed");
        }
    }

    #[test]
    fn a_caller_glob_that_reaches_a_refused_name_is_caught() {
        for g in [
            "*",
            "?*",
            "H*",
            "CARGO_TARGET_*",
            "CARGO_TARGET_*_RUNNER",
            "npm_config_*",
            "PATH",
            "P?TH",
            "LD_*",
            "*PROXY",
        ] {
            assert!(glob_reaches_refused(g), "{g} should be caught");
        }
        for g in [
            "RUST_LOG",
            "RUST_*",
            "CI",
            "CARGO_TARGET_DIR",
            "CARGO_TERM_*",
            "LC_*",
            "MY_APP_?",
            "MY_*",
        ] {
            assert!(!glob_reaches_refused(g), "{g} should pass");
        }
    }

    #[test]
    fn the_windows_pass_list_carries_what_windows_programs_need() {
        let p = EnvPolicy::standard();
        for n in [
            "SystemRoot",
            "PATHEXT",
            "TEMP",
            "USERPROFILE",
            "COMSPEC",
            "LOCALAPPDATA",
        ] {
            assert_eq!(listed(&p.pass, n), cfg!(windows), "{n}");
        }
    }

    #[test]
    fn the_job_starts_empty_with_only_the_pass_list_and_never_proj_locations() {
        let p = EnvPolicy::standard();
        let b = build(
            &p,
            node(&[
                ("PATH", "/usr/bin"),
                ("HOME", "/home/u"),
                ("LC_ALL", "C"),
                ("LC_CTYPE", "UTF-8"),
                ("LCX", "no"),
                ("SECRET_THING", "s"),
                ("PROJ_HOME", "/x"),
                ("RUST_LOG", "debug"),
            ]),
            &[],
            &[],
            0xab,
            "laptop",
        );
        let mut want = vec!["HOME", "LC_ALL", "LC_CTYPE", "PATH", JOB_VAR, CALLER_VAR];
        want.sort();
        let mut got = names(&b);
        got.sort();
        assert_eq!(got, want);
        assert!(b.dropped.is_empty());
        assert_eq!(get(&b, JOB_VAR).unwrap(), "00000000000000ab");
        assert_eq!(get(&b, CALLER_VAR).unwrap(), "laptop");
    }

    #[test]
    fn caller_variables_need_the_allow_list_and_refused_ones_never_pass() {
        let p = EnvPolicy {
            pass: vec!["PATH".into()],
            caller: vec!["RUST_*".into(), "CI".into(), "*".into()],
        };
        let b = build(
            &p,
            node(&[("PATH", "/usr/bin")]),
            &vars(&[
                ("RUST_LOG", "debug"),
                ("CI", "1"),
                ("PATH", "/evil"),
                ("LD_PRELOAD", "/evil.so"),
                ("GH_TOKEN", "t"),
                ("PROJ_EXEC_JOB", "forged"),
                ("BAD=NAME", "x"),
                ("", "x"),
                ("NUL", "a\0b"),
            ]),
            &[],
            1,
            "c",
        );
        assert_eq!(get(&b, "RUST_LOG").unwrap(), "debug");
        assert_eq!(get(&b, "CI").unwrap(), "1");
        assert_eq!(get(&b, "PATH").unwrap(), "/usr/bin");
        assert_eq!(get(&b, JOB_VAR).unwrap(), "0000000000000001");
        assert!(get(&b, "LD_PRELOAD").is_none());
        assert!(get(&b, "GH_TOKEN").is_none());
        assert_eq!(
            b.dropped,
            vec![
                "PATH",
                "LD_PRELOAD",
                "GH_TOKEN",
                "PROJ_EXEC_JOB",
                "BAD=NAME",
                "",
                "NUL"
            ]
        );
    }

    #[test]
    fn without_an_allow_list_every_caller_variable_is_dropped() {
        let b = build(
            &EnvPolicy::standard(),
            node(&[]),
            &vars(&[("RUST_LOG", "x"), ("CI", "1"), ("CI", "2")]),
            &[],
            2,
            "c",
        );
        assert_eq!(b.dropped, vec!["RUST_LOG", "CI"]);
        assert_eq!(names(&b).len(), 2);
    }

    #[test]
    fn caller_variables_beyond_the_maximum_are_dropped() {
        let p = EnvPolicy {
            pass: vec![],
            caller: vec!["V*".into()],
        };
        let many: Vec<(String, String)> = (0..CALLER_VARS_MAX + 3)
            .map(|i| (format!("V{i}"), "x".to_owned()))
            .collect();
        let b = build(&p, node(&[]), &many, &[], 3, "c");
        assert_eq!(b.dropped.len(), 3);
        assert_eq!(b.vars.len(), CALLER_VARS_MAX + 2);
    }

    #[test]
    fn the_nodes_own_git_config_outranks_the_node_and_the_caller() {
        let p = EnvPolicy {
            pass: vec!["GIT_*".into()],
            caller: vec!["*".into()],
        };
        let own = git_vars(Path::new("/work/proj"));
        let b = build(
            &p,
            node(&[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "core.pager"),
            ]),
            &vars(&[("GIT_CONFIG_COUNT", "0"), ("GIT_CEILING_DIRECTORIES", "/")]),
            &own,
            1,
            "c",
        );
        let count = crate::git::SHARED_CONFIG.len() + crate::git::JOB_CONFIG.len();
        assert_eq!(
            get(&b, "GIT_CONFIG_COUNT").unwrap(),
            count.to_string().as_str()
        );
        assert_eq!(get(&b, "GIT_CONFIG_KEY_0").unwrap(), "core.hooksPath");
        assert_eq!(get(&b, "GIT_CEILING_DIRECTORIES").unwrap(), "/work");
        let pairs: Vec<(&str, &str)> = (0..count)
            .map(|i| {
                let at = |n: &str| get(&b, &format!("{n}_{i}")).unwrap().to_str().unwrap();
                (at("GIT_CONFIG_KEY"), at("GIT_CONFIG_VALUE"))
            })
            .collect();
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
        for k in [
            "core.fsmonitor",
            "safe.bareRepository",
            "protocol.file.allow",
            "protocol.ext.allow",
        ] {
            assert!(keys.contains(&k), "{k}");
        }
        for kv in [
            ("core.sshCommand", "ssh"),
            ("credential.helper", ""),
            ("core.pager", "cat"),
        ] {
            assert!(pairs.contains(&kv), "{kv:?}");
        }
        // proj's own git calls keep their pager and helpers: the job-only keys stay out of SHARED_CONFIG
        assert!(
            crate::git::SHARED_CONFIG
                .iter()
                .all(|kv| !kv.starts_with("core.pager") && !kv.starts_with("credential."))
        );
        assert!(b.dropped.contains(&"GIT_CONFIG_COUNT".to_owned()));
        assert!(
            git_vars(Path::new("/"))
                .iter()
                .all(|(k, _)| k != "GIT_CEILING_DIRECTORIES")
        );
    }

    #[test]
    fn globs_match_whole_names_only() {
        assert!(glob(b"LC_*", b"LC_ALL"));
        assert!(glob(b"LC_*", b"LC_"));
        assert!(!glob(b"LC_*", b"XLC_ALL"));
        assert!(glob(b"?A*Z", b"BAxyZ"));
        assert!(!glob(b"?A*Z", b"BAxyZq"));
        assert!(glob(b"*", b""));
        assert!(!glob(b"A", b"AB"));
    }

    #[test]
    fn allow_lists_follow_the_platform_case_rule() {
        let list = vec!["TERM".to_owned()];
        assert!(listed(&list, "TERM"));
        assert_eq!(listed(&list, "term"), cfg!(windows));
    }
}
