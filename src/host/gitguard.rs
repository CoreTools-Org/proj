// git runs hooks and config-named commands on every member's machine: no guest hooks, config only if every key is allowlisted, redirects only into a .git tree
use crate::ignore::rules;
use crate::proto::RelPath;

pub(crate) const CONTENT_MAX: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Guard {
    // nothing to check beyond the class
    Free,
    // under a hooks directory: refused
    Hooks,
    // read by git as configuration: content must pass config_safe
    Config,
    // a gitlink (.git file) or commondir: content must pass redirect_safe
    Redirect,
}

// the name a folding volume resolves c to, so no other spelling slips past a name check
fn fold(c: &str) -> String {
    rules::fold_name(c).collect()
}

pub(crate) fn is_dotgit(c: &str) -> bool {
    fold(c) == ".git"
}

// p is a path in the .git class (a .git entry or anything beneath one)
pub(crate) fn guard(p: &RelPath) -> Guard {
    let comps: Vec<&str> = p.components().collect();
    let Some(at) = comps.iter().position(|c| is_dotgit(c)) else {
        return Guard::Free;
    };
    let rest = &comps[at + 1..];
    if rest.iter().any(|c| fold(c) == "hooks") {
        return Guard::Hooks;
    }
    let Some(last) = comps.last() else {
        return Guard::Free;
    };
    let last = fold(last);
    let last = last.strip_suffix(".lock").unwrap_or(&last);
    match last {
        ".git" => Guard::Redirect,
        "commondir" if !rest.is_empty() => Guard::Redirect,
        "config" | "config.worktree" if !rest.is_empty() => Guard::Config,
        _ => Guard::Free,
    }
}

fn plain_text(text: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(text).ok()?;
    let s = s.strip_prefix('\u{feff}').unwrap_or(s);
    s.chars()
        .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
        .then_some(s)
}

fn key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-'
}

// core.worktree is checked on its own: only a submodule's git dir may name one, and only inside the project
const CORE_DENY: [&str; 10] = [
    "fsmonitor",
    "hookspath",
    "sshcommand",
    "pager",
    "editor",
    "askpass",
    "gitproxy",
    "alternaterefscommand",
    "excludesfile",
    "attributesfile",
];

// push, mirror and refspecs outside refs/remotes/<name>/ let a guest choose what a push deletes; promisor settings make reads fetch
const REMOTE_KEYS: [&str; 8] = [
    "url",
    "pushurl",
    "fetch",
    "tagopt",
    "prune",
    "prunetags",
    "skipdefaultupdate",
    "skipfetchall",
];

// branch.<name>.mergeoptions would hand merge and pull any option, such as -F <secret file>
const BRANCH_KEYS: [&str; 5] = ["remote", "merge", "rebase", "pushremote", "description"];

const BRANCH_DEFAULTS: [&str; 3] = ["autosetupmerge", "autosetuprebase", "sort"];

// storage formats; extensions.partialclone makes reads fetch missing objects over the network
const EXTENSIONS: [&str; 5] = [
    "objectformat",
    "compatobjectformat",
    "refstorage",
    "worktreeconfig",
    "preciousobjects",
];

// excluded: bundleuri (fetches a bundle), pushoption, recursesubmodules (unguarded submodule config) and external or tool settings (programs)
const FETCH_KEYS: [&str; 7] = [
    "prune",
    "prunetags",
    "writecommitgraph",
    "parallel",
    "showforcedupdates",
    "all",
    "output",
];

// submodule.<name>.update is only checkout, rebase, merge or none: `!command` runs a shell
const SUBMODULE_KEYS: [&str; 7] = [
    "url",
    "active",
    "branch",
    "shallow",
    "ignore",
    "fetchrecursesubmodules",
    "update",
];

const PUSH_KEYS: [&str; 4] = ["default", "followtags", "autosetupremote", "usebitmaps"];

const MERGE_KEYS: [&str; 7] = [
    "conflictstyle",
    "ff",
    "renames",
    "renamelimit",
    "stat",
    "directoryrenames",
    "log",
];

const DIFF_KEYS: [&str; 10] = [
    "renames",
    "renamelimit",
    "algorithm",
    "colormoved",
    "colormovedws",
    "mnemonicprefix",
    "noprefix",
    "context",
    "interhunkcontext",
    "indentheuristic",
];

fn allowed(section: &str, sub: bool, key: &str) -> bool {
    match (section, sub) {
        ("core", false) => !CORE_DENY.contains(&key),
        ("branch", true) => BRANCH_KEYS.contains(&key),
        ("branch", false) => BRANCH_DEFAULTS.contains(&key),
        ("color", _) => true,
        ("remote", true) => REMOTE_KEYS.contains(&key),
        ("remote", false) => key == "pushdefault",
        ("user", false) => true,
        ("pull", false) => matches!(key, "rebase" | "ff"),
        ("fetch", false) => FETCH_KEYS.contains(&key),
        ("push", false) => PUSH_KEYS.contains(&key),
        ("merge", false) => MERGE_KEYS.contains(&key),
        ("extensions", false) => EXTENSIONS.contains(&key),
        ("init", false) => key != "templatedir",
        ("diff", false) => DIFF_KEYS.contains(&key),
        ("submodule", true) => SUBMODULE_KEYS.contains(&key),
        ("submodule", false) => key == "active",
        _ => false,
    }
}

// a boolean or merges; interactive opens the sequence editor
fn rebase_safe(v: Option<&str>) -> bool {
    v.is_none_or(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "" | "true" | "false" | "yes" | "no" | "on" | "off" | "1" | "0" | "merges" | "m"
        )
    })
}

// only refs/remotes/<remote>/ destinations, none (fills FETCH_HEAD) or a negative refspec
fn fetch_safe(remote: &str, v: Option<&str>) -> bool {
    let Some(v) = v else {
        return false;
    };
    if v.is_empty() || v.chars().any(|c| c.is_control() || c == ' ') {
        return false;
    }
    if let Some(neg) = v.strip_prefix('^') {
        return !neg.contains(':');
    }
    let spec = v.strip_prefix('+').unwrap_or(v);
    let Some((_, dst)) = spec.split_once(':') else {
        return true;
    };
    let prefix = format!("refs/remotes/{remote}/");
    dst.strip_prefix(&prefix).is_some_and(|rest| {
        !rest.is_empty()
            && !rest.contains(':')
            && !rest
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
    })
}

// a remote or branch name that git would read as an option where proj passes it on a command line
fn subsection_safe(section: &str, sub: &str) -> bool {
    !(matches!(section, "remote" | "branch" | "submodule") && sub.starts_with('-'))
}

fn update_safe(v: Option<&str>) -> bool {
    v.is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "checkout" | "rebase" | "merge" | "none"
        )
    })
}

// git resolves core.worktree against the git dir; from .git/modules/... it must land in the project, outside every .git tree
fn worktree_safe(file: Option<&RelPath>, v: Option<&str>) -> bool {
    let (Some(file), Some(v)) = (file, v) else {
        return false;
    };
    let comps: Vec<&str> = file.components().collect();
    let Some(at) = comps.iter().position(|c| is_dotgit(c)) else {
        return false;
    };
    let in_modules = comps.len() >= at + 4
        && fold(comps[at + 1]) == "modules"
        && comps.last().is_some_and(|c| fold(c) == "config");
    if !in_modules || v.is_empty() || v.starts_with('/') || v.contains(['\\', '\n', '\r']) {
        return false;
    }
    let mut parts: Vec<&str> = comps[..comps.len() - 1].to_vec();
    for c in v.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return false;
                }
            }
            c => parts.push(c),
        }
    }
    !parts.is_empty() && !parts.iter().any(|c| is_dotgit(c))
}

// https, ssh or scp-style only: local paths, file:// and <transport>::<address> helpers would run hooks or a named program
fn url_safe(v: &str) -> bool {
    if v.is_empty() || v.chars().any(char::is_control) {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("ssh://"))
    {
        let auth = rest.split('/').next().unwrap_or_default();
        let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
        return !host.is_empty() && !host.starts_with('-');
    }
    // git reads host:path as ssh when no slash comes before the first colon and it is not <scheme>://
    let Some((head, path)) = v.split_once(':') else {
        return false;
    };
    let host = head.rsplit_once('@').map_or(head, |(_, h)| h);
    !host.is_empty()
        && !host.starts_with('-')
        && !head.contains(['/', '\\', '[', ']'])
        && !path.starts_with(':')
        && !path.starts_with("//")
        && !(head.len() == 1 && head.chars().all(|c| c.is_ascii_alphabetic()))
}

// git's reader: crlf reads as lf and the end of input reads as an endless run of lf with eof set
struct Src<'a> {
    s: std::iter::Peekable<std::str::Chars<'a>>,
    eof: bool,
}

impl Src<'_> {
    fn next(&mut self) -> char {
        match self.s.next() {
            Some('\r') if self.s.peek() == Some(&'\n') => {
                self.s.next();
                '\n'
            }
            Some(c) => c,
            None => {
                self.eof = true;
                '\n'
            }
        }
    }
}

fn space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

// mirrors git's parser (config.c, git_parse_source); None for anything git refuses, a key outside a section, or a value continued past the end
pub(crate) fn parse(text: &str, mut each: impl FnMut(&str, &str, Option<&str>)) -> Option<()> {
    let mut src = Src {
        s: text.chars().peekable(),
        eof: false,
    };
    let mut base: Option<String> = None;
    let mut comment = false;
    loop {
        let c = src.next();
        if c == '\n' {
            if src.eof {
                return Some(());
            }
            comment = false;
            continue;
        }
        if comment || space(c) {
            continue;
        }
        if c == '#' || c == ';' {
            comment = true;
            continue;
        }
        if c == '[' {
            base = Some(section(&mut src)?);
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return None;
        }
        let base = base.as_deref()?;
        let mut key = String::from(c.to_ascii_lowercase());
        let mut c = src.next();
        while !src.eof && key_char(c) {
            key.push(c.to_ascii_lowercase());
            c = src.next();
        }
        while c == ' ' || c == '\t' {
            c = src.next();
        }
        let value = match c {
            '\n' => None,
            '=' => Some(value(&mut src)?),
            _ => return None,
        };
        each(base, &key, value.as_deref());
    }
}

// after '[': "name]", "name.sub]" or "name \"sub\"]"
fn section(src: &mut Src) -> Option<String> {
    let mut name = String::new();
    loop {
        let c = src.next();
        if src.eof {
            return None;
        }
        if c == ']' {
            return (!name.is_empty()).then_some(name);
        }
        if space(c) {
            return subsection(src, name, c);
        }
        if !key_char(c) && c != '.' {
            return None;
        }
        name.push(c.to_ascii_lowercase());
    }
}

fn subsection(src: &mut Src, mut name: String, mut c: char) -> Option<String> {
    loop {
        if c == '\n' {
            return None;
        }
        c = src.next();
        if !space(c) {
            break;
        }
    }
    if c != '"' {
        return None;
    }
    name.push('.');
    loop {
        let mut c = src.next();
        if c == '\n' {
            return None;
        }
        if c == '"' {
            break;
        }
        if c == '\\' {
            c = src.next();
            if c == '\n' {
                return None;
            }
        }
        name.push(c);
    }
    (src.next() == ']').then_some(name)
}

// after '=': quotes and backslash-newline continuations carry across lines, comments start only outside quotes
fn value(src: &mut Src) -> Option<String> {
    let (mut quote, mut comment) = (false, false);
    let mut v = String::new();
    // where trailing unquoted whitespace began, 0 when there is none
    let mut trim = 0;
    loop {
        let c = src.next();
        if c == '\n' {
            if quote {
                return None;
            }
            if trim > 0 {
                v.truncate(trim);
            }
            return Some(v);
        }
        if comment {
            continue;
        }
        if space(c) && !quote {
            if trim == 0 {
                trim = v.len();
            }
            if !v.is_empty() {
                v.push(c);
            }
            continue;
        }
        if !quote && (c == ';' || c == '#') {
            comment = true;
            continue;
        }
        trim = 0;
        match c {
            '\\' => v.push(match src.next() {
                '\n' if src.eof || src.s.peek().is_none() => return None,
                '\n' => continue,
                't' => '\t',
                'b' => '\u{8}',
                'n' => '\n',
                e @ ('\\' | '"') => e,
                _ => return None,
            }),
            '"' => quote = !quote,
            c => v.push(c),
        }
    }
}

// anything not understood is refused
// `file` is where the config sits in the project, None when unknown
pub(crate) fn config_safe(file: Option<&RelPath>, text: &[u8]) -> bool {
    let Some(text) = plain_text(text) else {
        return false;
    };
    let mut ok = true;
    let parsed = parse(text, |base, key, value| {
        let (section, sub) = match base.split_once('.') {
            Some((s, sub)) => (s, Some(sub)),
            None => (base, None),
        };
        ok &= allowed(section, sub.is_some(), key);
        ok &= sub.is_none_or(|sub| subsection_safe(section, sub));
        match (section, sub, key) {
            ("remote", Some(_), "url" | "pushurl") | ("submodule", Some(_), "url") => {
                ok &= value.is_some_and(url_safe)
            }
            ("submodule", Some(_), "update") => ok &= update_safe(value),
            ("core", None, "worktree") => ok &= worktree_safe(file, value),
            ("remote", Some(name), "fetch") => ok &= fetch_safe(name, value),
            ("branch", Some(_), "rebase") | ("pull", None, "rebase") => ok &= rebase_safe(value),
            _ => {}
        }
    });
    parsed.is_some() && ok
}

// the path must be relative, stay inside the project and lead into a .git tree, where config and hooks are guarded
pub(crate) fn redirect_safe(file: &RelPath, text: &[u8]) -> bool {
    let Some(text) = plain_text(text) else {
        return false;
    };
    let body = text.trim_end_matches(['\n', '\r']);
    if body.contains(['\n', '\r']) {
        return false;
    }
    let Some((dir, name)) = file.split_last() else {
        return false;
    };
    let target = if is_dotgit(name) {
        match body.strip_prefix("gitdir:") {
            Some(t) => t.trim(),
            None => return false,
        }
    } else {
        body.trim()
    };
    if target.is_empty() || target.starts_with('/') || target.contains('\\') {
        return false;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|c| !c.is_empty()).collect();
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return false;
                }
            }
            c => parts.push(c),
        }
    }
    let Some(at) = parts.iter().position(|c| is_dotgit(c)) else {
        return false;
    };
    !parts[at + 1..].iter().any(|c| fold(c) == "hooks")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    #[test]
    fn hooks_config_and_redirects_are_recognised_in_any_spelling() {
        assert_eq!(guard(&rp(".git/hooks/pre-commit")), Guard::Hooks);
        assert_eq!(guard(&rp(".git/hooks")), Guard::Hooks);
        assert_eq!(guard(&rp("sub/.GIT/Hooks/post-checkout")), Guard::Hooks);
        assert_eq!(guard(&rp(".git/modules/m/hoo\u{212a}s/x")), Guard::Hooks);
        assert_eq!(guard(&rp(".git/hook\u{17f}/x")), Guard::Hooks);
        assert_eq!(guard(&rp(".git/config")), Guard::Config);
        assert_eq!(guard(&rp(".git/config.lock")), Guard::Config);
        assert_eq!(guard(&rp(".git/CONFIG")), Guard::Config);
        assert_eq!(
            guard(&rp(".git/worktrees/w/config.worktree")),
            Guard::Config
        );
        assert_eq!(guard(&rp(".git/modules/m/config")), Guard::Config);
        assert_eq!(guard(&rp(".git/worktrees/w/commondir")), Guard::Redirect);
        assert_eq!(guard(&rp("sub/.git")), Guard::Redirect);
        assert_eq!(guard(&rp(".git/HEAD")), Guard::Free);
        assert_eq!(guard(&rp(".git/objects/ab/cdef")), Guard::Free);
        assert_eq!(guard(&rp(".git/index.lock")), Guard::Free);
    }

    #[test]
    fn config_from_everyday_git_commands_is_accepted() {
        let init = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\
            \tlogallrefupdates = true\n\tignorecase = true\n\tprecomposeunicode = true\n";
        assert!(config_safe(None, init));
        let remote = b"[remote \"origin\"]\n\turl = git@github.com:o/r.git\n\
            \tfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n\tremote = origin\n\
            \tmerge = refs/heads/main\n[user]\n\tname = A \"B\" ; c\n[pull]\n\trebase\n\
            [extensions]\n\tobjectformat = sha256\n[color \"diff\"]\n\tmeta = yellow\n";
        assert!(config_safe(None, remote));
        assert!(config_safe(None, b"[branch.main]\n\tremote = origin\n"));
        assert!(config_safe(
            None,
            b"\xef\xbb\xbf[core]\r\n\tbare = false\r\n"
        ));
        assert!(config_safe(None, b"[user]\n\tname = long \\\n\tname\n"));
    }

    // the configs git itself writes for init, clone, tracking branches, sparse checkouts and storage formats
    #[test]
    fn configs_that_git_writes_by_itself_are_accepted() {
        let linux = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n";
        assert!(config_safe(None, linux));
        assert!(config_safe(
            None,
            b"[core]\n\trepositoryformatversion = 0\n\tfilemode = false\n\tbare = false\n\
            \tlogallrefupdates = true\n\tsymlinks = false\n\tignorecase = true\n"
        ));
        let Some(git) = std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("git"))
                .find(|g| g.is_file())
        }) else {
            eprintln!("git is not on PATH: configs written by git not checked");
            return;
        };
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "proj-gitguard-own-{}",
            crate::crypto::trust::hex(&r)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |at: &std::path::Path, args: &[&str]| {
            let o = std::process::Command::new(&git)
                .args(args)
                .current_dir(at)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "a")
                .env("GIT_AUTHOR_EMAIL", "a@example.com")
                .env("GIT_COMMITTER_NAME", "a")
                .env("GIT_COMMITTER_EMAIL", "a@example.com")
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        let config =
            |repo: &str, f: &str| std::fs::read(dir.join(repo).join(".git").join(f)).unwrap();
        run(&dir, &["init", "-q", "origin"]);
        assert!(config_safe(None, &config("origin", "config")));
        run(
            &dir.join("origin"),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        run(&dir.join("origin"), &["branch", "feat"]);
        run(&dir, &["clone", "-q", "--no-local", "origin", "clone"]);
        // a local-path clone names that path as its remote, letting a guest point fetches at any repo on a member's disk
        assert!(!config_safe(None, &config("clone", "config")));
        let clone = dir.join("clone");
        run(
            &clone,
            &["remote", "set-url", "origin", "https://example.com/o/r.git"],
        );
        run(
            &clone,
            &["checkout", "-q", "-b", "feat", "--track", "origin/feat"],
        );
        run(&clone, &["branch", "-q", "--track", "local", "feat"]);
        run(
            &clone,
            &["remote", "add", "fork", "git@example.com:me/r.git"],
        );
        run(&clone, &["sparse-checkout", "set", "--cone", "src"]);
        assert!(
            config_safe(None, &config("clone", "config")),
            "{}",
            String::from_utf8_lossy(&config("clone", "config"))
        );
        assert!(config_safe(None, &config("clone", "config.worktree")));
        run(&dir, &["init", "-q", "--object-format=sha256", "modern"]);
        assert!(config_safe(None, &config("modern", "config")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_that_could_run_commands_or_read_elsewhere_is_refused() {
        for bad in [
            &b"[core]\n\tfsmonitor = touch /tmp/x\n"[..],
            b"[core]\n\tFsMonitor = x\n",
            b"[core]\n\thooksPath = /tmp\n",
            b"[core]\n\tsshCommand = x\n",
            b"[core]\n\tpager = x\n",
            b"[core]\n\teditor = x\n",
            b"[core]\n\taskPass = x\n",
            b"[core]\n\tgitProxy = x\n",
            b"[core]\n\tworktree = /\n",
            b"[core \"x\"]\n\tbare = false\n",
            b"[alias]\n\tst = !touch /tmp/x\n",
            b"[include]\n\tpath = /etc/x\n",
            b"[includeIf \"gitdir:/\"]\n\tpath = x\n",
            b"[filter \"lfs\"]\n\tclean = x\n",
            b"[credential]\n\thelper = !x\n",
            b"[diff]\n\texternal = x\n",
            b"[diff \"bin\"]\n\ttextconv = x\n",
            b"[diff.bin]\n\ttextconv = x\n",
            b"[merge \"m\"]\n\tdriver = x\n",
            b"[remote \"o\"]\n\tuploadpack = x\n",
            b"[remote \"o\"]\n\treceivepack = x\n",
            b"[init]\n\ttemplateDir = /tmp\n",
            b"[url \"x\"]\n\tinsteadOf = y\n",
            b"[submodule \"s\"]\n\tupdate = !x\n",
            b"[sequence]\n\teditor = x\n",
            b"bare = false\n",
            b"[core\n\tbare = false\n",
            b"[core]\n\t0x = 1\n",
            b"[core]\n\tbare false\n",
            b"[core]\n\tbare = \\\n",
            b"[user]\n\tname = a \\\n\tfsmonitor = x\n[core]\n\tfsmonitor = y\n",
            b"[core]\n\tbare = false\x00\n[core]\n\tfsmonitor = x\n",
            b"\xff[core]\n",
            b"[core]\n\tbare = false\n[core \"a\\\"]\n\tfsmonitor = x\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn a_superproject_and_its_submodule_git_dirs_are_accepted() {
        let top = b"[core]\n\tbare = false\n[submodule]\n\tactive = .\n\
            [submodule \"crates/core\"]\n\turl = https://github.com/o/core.git\n\tactive = true\n\
            \tbranch = main\n\tshallow = true\n\tignore = dirty\n\tfetchRecurseSubmodules = on-demand\n\
            \tupdate = rebase\n";
        assert!(config_safe(Some(&rp(".git/config")), top));
        let module = b"[core]\n\tbare = false\n\tworktree = ../../../../crates/core\n\
            [remote \"origin\"]\n\turl = https://github.com/o/core.git\n";
        assert!(config_safe(
            Some(&rp(".git/modules/crates/core/config")),
            module
        ));
        let nested = b"[core]\n\tworktree = ../../../../../../a/b\n";
        assert!(config_safe(
            Some(&rp("x/.git/modules/a/modules/b/config")),
            nested
        ));
    }

    #[test]
    fn submodule_settings_that_run_commands_or_leave_the_project_are_refused() {
        let at = rp(".git/modules/crates/core/config");
        for bad in [
            &b"[submodule \"s\"]\n\tupdate = !touch /tmp/x\n"[..],
            b"[submodule \"s\"]\n\tupdate\n",
            b"[submodule \"s\"]\n\turl = /srv/repo\n",
            b"[submodule \"s\"]\n\turl = file:///srv/repo\n",
            b"[submodule \"s\"]\n\turl = ext::sh -c x\n",
            b"[submodule \"--upload-pack=x\"]\n\turl = https://h/r\n",
            b"[submodule \"s\"]\n\tpath = x\n",
            b"[submodule]\n\trecurse = true\n",
            b"[core]\n\tworktree = /\n",
            b"[core]\n\tworktree = ../../../../..\n",
            b"[core]\n\tworktree = ../../../../../outside\n",
            b"[core]\n\tworktree = ../..\n",
            b"[core]\n\tworktree = ../../../../.git\n",
            b"[core]\n\tworktree = ../../../../a\\\\b\n",
            b"[core]\n\tworktree\n",
        ] {
            assert!(
                !config_safe(Some(&at), bad),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        // only a submodule's git dir may name a work tree
        let wt = b"[core]\n\tworktree = crates/core\n";
        assert!(!config_safe(Some(&rp(".git/config")), wt));
        assert!(!config_safe(
            Some(&rp(".git/worktrees/w/config.worktree")),
            wt
        ));
        assert!(!config_safe(
            None,
            b"[core]\n\tworktree = ../../../../crates/core\n"
        ));
        assert!(!config_safe(
            Some(&rp(".git/modules/crates/core/config.worktree")),
            b"[core]\n\tworktree = ../../../../crates/core\n"
        ));
    }

    #[test]
    fn remote_and_branch_names_that_read_as_options_are_refused() {
        for bad in [
            &b"[remote \"--receive-pack=touch /tmp/pwn;\"]\n\turl = git@github.com:o/r.git\n"[..],
            b"[remote \"-u\"]\n\tfetch = +refs/heads/*:refs/remotes/x/*\n",
            b"[branch \"--force\"]\n\tremote = origin\n",
            b"[branch.--exec=x]\n\tmerge = refs/heads/main\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(None, b"[remote \"up-stream\"]\n\turl = https://example.com/r.git\n[branch \"a-b\"]\n\tremote = up-stream\n"));
    }

    #[test]
    fn remote_urls_must_reach_a_server() {
        for good in [
            "https://github.com/o/r.git",
            "HTTPS://github.com/o/r",
            "ssh://git@github.com/o/r.git",
            "ssh://git@host:2222/~/r.git",
            "git@github.com:o/r.git",
            "host.example:path/r.git",
        ] {
            assert!(url_safe(good), "{good}");
            let text = format!("[remote \"origin\"]\n\turl = {good}\n\tpushurl = {good}\n");
            assert!(config_safe(None, text.as_bytes()), "{good}");
        }
        for bad in [
            "./evil.git",
            "evil.git",
            "../x",
            "/abs/repo.git",
            "file:///abs/repo.git",
            "ext::sh -c touch% /tmp/pwn",
            "fd::17",
            "https::example.com/x",
            "http://example.com/r.git",
            "git://example.com/r.git",
            "-oProxyCommand=x:path",
            "user@-oProxyCommand=x:path",
            "ssh://-oProxyCommand=x/r",
            "ssh://u@-oProxyCommand=x/r",
            "dir/sub:path",
            "c:repo",
            "[::1]:r.git",
            "",
        ] {
            assert!(!url_safe(bad), "{bad}");
            for key in ["url", "pushurl"] {
                let text = format!("[remote \"origin\"]\n\t{key} = \"{bad}\"\n");
                assert!(!config_safe(None, text.as_bytes()), "{key} {bad}");
            }
        }
        assert!(!config_safe(None, b"[remote \"origin\"]\n\turl\n"));
        // url rewriting is refused outright, so an allowed url cannot be turned into a local one
        assert!(!config_safe(
            None,
            b"[url \"./evil.git\"]\n\tinsteadOf = https://github.com/\n"
        ));
        assert!(!config_safe(
            None,
            b"[url \"./evil.git\"]\n\tpushInsteadOf = https://github.com/\n"
        ));
    }

    #[test]
    fn submodule_recursion_and_submodule_diffs_are_refused() {
        for bad in [
            &b"[fetch]\n\trecurseSubmodules = true\n"[..],
            b"[push]\n\trecurseSubmodules = on-demand\n",
            b"[diff]\n\tsubmodule = diff\n",
            b"[submodule]\n\trecurse = true\n",
            b"[status]\n\tsubmoduleSummary = true\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(
            None,
            b"[fetch]\n\tprune = true\n[push]\n\tdefault = simple\n[diff]\n\trenames = true\n"
        ));
    }

    #[test]
    fn fetch_push_merge_and_diff_settings_are_an_allowlist() {
        for bad in [
            &b"[fetch]\n\tbundleURI = /Users/victim/.ssh/id_ed25519\n"[..],
            b"[fetch]\n\tbundleUri = https://example.com/b.bundle\n",
            b"[fetch]\n\tbundleCreationToken = 1\n",
            b"[fetch]\n\tfsckObjects = false\n",
            b"[fetch]\n\tnegotiationAlgorithm = noop\n",
            b"[push]\n\tpushOption = merge_request.create\n",
            b"[push]\n\tpushOption = ci.variable=X=1\n",
            b"[push]\n\tgpgSign = true\n",
            b"[push]\n\tnegotiate = true\n",
            b"[merge]\n\ttool = x\n",
            b"[merge]\n\tverifySignatures = true\n",
            b"[merge]\n\tdefaultToUpstream = true\n",
            b"[diff]\n\ttool = x\n",
            b"[diff]\n\torderFile = /etc/passwd\n",
            b"[diff]\n\tguitool = x\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(None,
            b"[fetch]\n\tprune = true\n\tpruneTags = true\n\twriteCommitGraph = true\n\tparallel = 4\n\
              [push]\n\tdefault = simple\n\tfollowTags = true\n\tautoSetupRemote = true\n\
              [merge]\n\tconflictStyle = zdiff3\n\tff = only\n\trenames = true\n\
              [diff]\n\trenames = copies\n\talgorithm = histogram\n\tcolorMoved = zebra\n\
              \tmnemonicPrefix = true\n\tnoPrefix = false\n"
        ));
    }

    #[test]
    fn branch_settings_that_hand_merge_options_or_open_an_editor_are_refused() {
        for bad in [
            &b"[branch \"main\"]\n\tmergeoptions = --no-ff -F /Users/victim/.ssh/id_ed25519\n"[..],
            b"[branch \"main\"]\n\tmergeOptions = -s ours\n",
            b"[branch.main]\n\tmergeoptions = -S\n",
            b"[branch \"main\"]\n\trebase = interactive\n",
            b"[branch \"main\"]\n\trebase = i\n",
            b"[branch \"main\"]\n\trebase = preserve\n",
            b"[branch \"main\"]\n\tvcs = x\n",
            b"[branch]\n\tmergeoptions = -F x\n",
            b"[pull]\n\trebase = interactive\n",
            b"[pull]\n\ttwohead = x\n",
            b"[pull]\n\toctopus = x\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(None,
            b"[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n\trebase = merges\n\
              \tpushRemote = fork\n\tdescription = the trunk\n[branch \"b\"]\n\trebase\n\trebase = FALSE\n\
              [branch]\n\tautoSetupMerge = always\n\tsort = -committerdate\n[pull]\n\trebase = true\n\tff = only\n"
        ));
    }

    #[test]
    fn remote_refspecs_cannot_push_or_write_outside_the_remotes_own_refs() {
        for bad in [
            &b"[remote \"origin\"]\n\tpush = :refs/heads/release\n"[..],
            b"[remote \"origin\"]\n\tpush = +refs/heads/x:refs/heads/main\n",
            b"[remote \"origin\"]\n\tmirror = true\n",
            b"[remote \"origin\"]\n\tfetch = +refs/heads/*:refs/heads/*\n",
            b"[remote \"origin\"]\n\tfetch = +refs/heads/*:refs/remotes/other/*\n",
            b"[remote \"origin\"]\n\tfetch = +refs/*:refs/*\n",
            b"[remote \"origin\"]\n\tfetch = refs/heads/main:refs/tags/v1\n",
            b"[remote \"origin\"]\n\tfetch = +refs/heads/*:refs/remotes/origin/../../heads/*\n",
            b"[remote \"origin\"]\n\tfetch = +refs/heads/*:refs/remotes/origin/\n",
            b"[remote \"origin\"]\n\tfetch = +refs/heads/*:refs/remotes/originx/*\n",
            b"[remote \"origin\"]\n\tfetch = ^refs/heads/x:refs/heads/y\n",
            b"[remote \"origin\"]\n\tfetch\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(
            None,
            b"[remote \"origin\"]\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
              \tfetch = refs/heads/main:refs/remotes/origin/main\n\tfetch = ^refs/heads/wip\n\
              \tfetch = refs/heads/main\n\tfetch = +refs/pull/*/head:refs/remotes/origin/pr/*\n"
        ));
        assert!(config_safe(
            None,
            b"[remote \"up/stream\"]\n\tfetch = +refs/heads/*:refs/remotes/up/stream/*\n"
        ));
    }

    #[test]
    fn partial_clone_settings_that_fetch_on_read_are_refused() {
        for bad in [
            &b"[remote \"origin\"]\n\tpromisor = true\n"[..],
            b"[remote \"origin\"]\n\tpartialclonefilter = blob:none\n",
            b"[extensions]\n\tpartialClone = origin\n",
            b"[extensions]\n\tunknownext = x\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(
            None,
            b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectFormat = sha256\n\
              \trefStorage = reftable\n\tworktreeConfig = true\n"
        ));
    }

    #[test]
    fn fold_drops_the_code_points_hfs_ignores() {
        assert_eq!(guard(&rp(".g\u{200c}it/config")), Guard::Config);
        assert_eq!(guard(&rp("\u{feff}.git/hooks/x")), Guard::Hooks);
        assert_eq!(guard(&rp(".git/ho\u{202a}oks/x")), Guard::Hooks);
        assert_eq!(guard(&rp(".git/con\u{206f}fig")), Guard::Config);
        assert_eq!(guard(&rp(".git/config.work\u{200f}tree")), Guard::Config);
        assert_eq!(
            guard(&rp(".git/config\u{200d}.lo\u{202e}ck")),
            Guard::Config
        );
        assert_eq!(
            guard(&rp(".git/worktrees/w/common\u{200e}dir")),
            Guard::Redirect
        );
        assert_eq!(guard(&rp("sub/.gi\u{feff}t")), Guard::Redirect);
        assert!(!redirect_safe(
            &rp("sub/.git"),
            "gitdir: ../.git/hoo\u{200c}ks\n".as_bytes()
        ));
        assert!(redirect_safe(
            &rp("sub/.git"),
            "gitdir: ../.g\u{200c}it/modules/sub\n".as_bytes()
        ));
    }

    #[test]
    fn a_quote_open_across_a_continuation_hides_nothing() {
        let text = b"[user]\n\tname = \"a \\\nx\" #\\\n[core] fsmonitor = touch /tmp/x; false\n";
        let es = entries(std::str::from_utf8(text).unwrap()).unwrap();
        let names: Vec<&[u8]> = es.iter().map(|(k, _)| &k[..]).collect();
        assert_eq!(names, [&b"user.name"[..], b"core.fsmonitor"]);
        assert_eq!(es[0].1.as_deref(), Some(&b"a x"[..]));
        assert!(!config_safe(None, text));
        for bad in [
            &b"[user]\n\tname = \"open\n"[..],
            b"[user]\n\tname = \"a \\\n",
            b"[user]\n\tname = a\\q\n",
            b"[user]\n\tname = a\\r\n",
            b"[pull]\n\trebase # c\n",
        ] {
            assert!(!config_safe(None, bad), "{}", String::from_utf8_lossy(bad));
        }
        assert!(config_safe(
            None,
            b"[user]\n\tname = \"a ; \\\nb\" ; c \\\n[core]\n\tbare = true\n"
        ));
        assert!(config_safe(
            None,
            b"[user]\n\tname = a\\tb\\nc\\\\d\\\"e\\b\n"
        ));
        // the header is swallowed into the value, so the key after it is still in [user]
        let swallowed = "[user]\n\tname = \"a \\\nb # \" \\\n[core]\n\tfsmonitor = x\n";
        let names: Vec<Vec<u8>> = entries(swallowed)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(names, [b"user.name".to_vec(), b"user.fsmonitor".to_vec()]);
    }

    // a byte-for-byte transcription of git's config.c reader, kept apart from the guard's own parser
    mod git_model {
        pub struct Src<'a> {
            b: &'a [u8],
            at: usize,
            pub eof: bool,
        }

        impl Src<'_> {
            pub fn getc(&mut self) -> i32 {
                let mut c = self.raw();
                if c == i32::from(b'\r') {
                    c = self.raw();
                    if c != i32::from(b'\n') {
                        if c != -1 {
                            self.at -= 1;
                        }
                        c = i32::from(b'\r');
                    }
                }
                if c == -1 {
                    self.eof = true;
                    c = i32::from(b'\n');
                }
                c
            }

            fn raw(&mut self) -> i32 {
                match self.b.get(self.at) {
                    Some(&c) => {
                        self.at += 1;
                        i32::from(c)
                    }
                    None => -1,
                }
            }
        }

        fn isspace(c: i32) -> bool {
            b" \t\n\r".iter().any(|&s| c == i32::from(s))
        }

        fn iskeychar(c: i32) -> bool {
            u8::try_from(c).is_ok_and(|c| c.is_ascii_alphanumeric() || c == b'-')
        }

        fn lower(c: i32) -> u8 {
            u8::try_from(c).unwrap().to_ascii_lowercase()
        }

        fn is(c: i32, b: u8) -> bool {
            c == i32::from(b)
        }

        pub type Pairs = Vec<(Vec<u8>, Option<Vec<u8>>)>;

        // strict is set when git accepts something the guard refuses on purpose (a key outside a section, a value continued past the end)
        pub fn parse(text: &[u8], strict: &mut bool) -> Option<Pairs> {
            let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
            let mut cs = Src {
                b: text,
                at: 0,
                eof: false,
            };
            let mut var: Vec<u8> = Vec::new();
            let mut baselen = 0;
            let mut comment = false;
            let mut out = Vec::new();
            loop {
                let c = cs.getc();
                if is(c, b'\n') {
                    if cs.eof {
                        return Some(out);
                    }
                    comment = false;
                    continue;
                }
                if comment || isspace(c) {
                    continue;
                }
                if is(c, b'#') || is(c, b';') {
                    comment = true;
                    continue;
                }
                if is(c, b'[') {
                    var.clear();
                    if !base_var(&mut cs, &mut var) || var.is_empty() {
                        return None;
                    }
                    var.push(b'.');
                    baselen = var.len();
                    continue;
                }
                if !u8::try_from(c).is_ok_and(|c| c.is_ascii_alphabetic()) {
                    return None;
                }
                *strict |= baselen == 0;
                var.truncate(baselen);
                var.push(lower(c));
                let mut c;
                loop {
                    c = cs.getc();
                    if cs.eof || !iskeychar(c) {
                        break;
                    }
                    var.push(lower(c));
                }
                while is(c, b' ') || is(c, b'\t') {
                    c = cs.getc();
                }
                let mut value = None;
                if !is(c, b'\n') {
                    if !is(c, b'=') {
                        return None;
                    }
                    value = Some(parse_value(&mut cs, strict)?);
                }
                out.push((var.clone(), value));
            }
        }

        fn base_var(cs: &mut Src, name: &mut Vec<u8>) -> bool {
            loop {
                let c = cs.getc();
                if cs.eof {
                    return false;
                }
                if is(c, b']') {
                    return true;
                }
                if isspace(c) {
                    return extended(cs, name, c);
                }
                if !iskeychar(c) && !is(c, b'.') {
                    return false;
                }
                name.push(lower(c));
            }
        }

        fn extended(cs: &mut Src, name: &mut Vec<u8>, mut c: i32) -> bool {
            loop {
                if is(c, b'\n') {
                    return false;
                }
                c = cs.getc();
                if !isspace(c) {
                    break;
                }
            }
            if !is(c, b'"') {
                return false;
            }
            name.push(b'.');
            loop {
                let mut c = cs.getc();
                if is(c, b'\n') {
                    return false;
                }
                if is(c, b'"') {
                    break;
                }
                if is(c, b'\\') {
                    c = cs.getc();
                    if is(c, b'\n') {
                        return false;
                    }
                }
                name.push(u8::try_from(c).unwrap());
            }
            is(cs.getc(), b']')
        }

        fn parse_value(cs: &mut Src, strict: &mut bool) -> Option<Vec<u8>> {
            let (mut quote, mut comment) = (false, false);
            let mut trim_len = 0;
            let mut value = Vec::new();
            loop {
                let mut c = cs.getc();
                if is(c, b'\n') {
                    if quote {
                        return None;
                    }
                    if trim_len > 0 {
                        value.truncate(trim_len);
                    }
                    return Some(value);
                }
                if comment {
                    continue;
                }
                if isspace(c) && !quote {
                    if trim_len == 0 {
                        trim_len = value.len();
                    }
                    if !value.is_empty() {
                        value.push(u8::try_from(c).unwrap());
                    }
                    continue;
                }
                if !quote && (is(c, b';') || is(c, b'#')) {
                    comment = true;
                    continue;
                }
                trim_len = 0;
                if is(c, b'\\') {
                    c = cs.getc();
                    let e = match u8::try_from(c).unwrap() {
                        b'\n' => {
                            *strict |= cs.eof || cs.at >= cs.b.len();
                            continue;
                        }
                        b't' => b'\t',
                        b'b' => 8,
                        b'n' => b'\n',
                        e @ (b'\\' | b'"') => e,
                        _ => return None,
                    };
                    value.push(e);
                    continue;
                }
                if is(c, b'"') {
                    quote = !quote;
                    continue;
                }
                value.push(u8::try_from(c).unwrap());
            }
        }
    }

    const FRAGS: [&str; 34] = [
        "[core]",
        "[user]",
        "[core \"x\"]",
        "[branch.main]",
        "[remote \"o\\\"]",
        "[",
        "]",
        "\"",
        "\\",
        "\n",
        "\r\n",
        "\r",
        " ",
        "\t",
        "#",
        ";",
        "=",
        " = ",
        "name",
        "fsmonitor",
        "bare",
        "url",
        "a",
        "x y",
        "\\n",
        "\\t",
        "\\\"",
        "\\\\",
        "\\\n",
        "\u{e9}",
        ".",
        "-",
        "0",
        "\\q",
    ];

    // what the guard's parser reports, shaped like the model's pairs
    fn entries(text: &str) -> Option<git_model::Pairs> {
        let mut out = Vec::new();
        parse(text, |base, key, value| {
            out.push((
                format!("{base}.{key}").into_bytes(),
                value.map(|v| v.as_bytes().to_vec()),
            ));
        })?;
        Some(out)
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(4000))]
        #[test]
        fn configs_parse_as_git_does_or_are_refused(
            parts in proptest::collection::vec(proptest::sample::select(FRAGS.to_vec()), 0..48)
        ) {
            let text = parts.concat();
            let mut strict = false;
            let model = git_model::parse(text.as_bytes(), &mut strict);
            match entries(&text) {
                Some(es) => proptest::prop_assert_eq!(&Some(es), &model),
                None => proptest::prop_assert!(model.is_none() || strict, "{:?}", text),
            }
            if config_safe(None, text.as_bytes()) {
                for (k, _) in model.unwrap() {
                    let k = String::from_utf8(k).unwrap();
                    let (stem, key) = k.rsplit_once('.').unwrap();
                    let (section, sub) = match stem.split_once('.') {
                        Some((s, _)) => (s, true),
                        None => (stem, false),
                    };
                    proptest::prop_assert!(allowed(section, sub, key), "{}", k);
                }
            }
        }
    }

    const HEADS: [&str; 7] = [
        "[core]\n",
        "[user]\n",
        "[Core]",
        "[remote \"o\"]\n",
        "[branch.Main]\n",
        "[remote \"a\\\"b\\\\\"] ",
        "[user] ",
    ];

    const VALUE_FRAGS: [&str; 16] = [
        "a", "x y", "\"", "\\\"", "\\\\", "\\n", "\\t", "\\b", "\\\n", "#", ";", " ", "\t",
        "\u{e9}", "[core]", "=",
    ];

    const CORPUS: [&str; 16] = [
        "[user]\n\tname = \"a \\\nx\" #\\\n[core] fsmonitor = touch /tmp/x; false\n",
        "[user]\n\tname = a \\\n\tfsmonitor = x\n[core]\n\tbare = true\n",
        "[core]fsmonitor=x\n",
        "[user]name=\"#\";[core]\n",
        "[core][user]\n\tname = x\n",
        "[remote \"o\\\\\"]\n\turl = u\n",
        "[remote \"a\\\"b\"]\n\turl = u\n",
        "[Branch.Main]\n\tRemote = o\n",
        "[core \"\"]\n\tbare = x\n",
        "[ \"x\"]\n\tbare = x\n",
        "[user]\r\n\tname = a\r\n[core]\r\n\tbare\r\n",
        "[user]\n\tname = a\r[core]\n",
        "[user]\n\tname = \"a\\nb\\tc\\\\d\\\"e\"  ; c\n",
        "[user]\n\tname =    a   b   \n\temail\n",
        "\u{feff}[core]\n\tbare = true\n",
        "[user]\n\tname = a\\ \n",
    ];

    fn xorshift(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    // what `git config --file f --list -z` prints, or None when git refuses the file
    fn git_list(
        git: &std::path::Path,
        dir: &std::path::Path,
        text: &str,
    ) -> Option<git_model::Pairs> {
        let f = dir.join("config");
        std::fs::write(&f, text).unwrap();
        let o = std::process::Command::new(git)
            .args(["config", "--file"])
            .arg(&f)
            .args(["--list", "-z"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .output()
            .unwrap();
        if !o.status.success() {
            return None;
        }
        let mut out = Vec::new();
        for rec in o.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            match rec.iter().position(|&b| b == b'\n') {
                Some(i) => out.push((rec[..i].to_vec(), Some(rec[i + 1..].to_vec()))),
                None => out.push((rec.to_vec(), None)),
            }
        }
        Some(out)
    }

    #[test]
    fn the_guard_reads_tricky_configs_as_git_does() {
        let Some(git) = std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("git"))
                .find(|g| g.is_file())
        }) else {
            eprintln!("git is not on PATH: comparison with git skipped");
            return;
        };
        let dir = std::env::temp_dir().join(format!("proj-gitguard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut texts: Vec<String> = CORPUS.iter().map(|s| (*s).to_owned()).collect();
        let mut pick =
            |from: &[&'static str]| from[(xorshift(&mut seed) % from.len() as u64) as usize];
        for _ in 0..300 {
            let n = pick(&["0", "1", "2"]).len() * 20;
            let t: String = (0..n).map(|_| pick(&FRAGS)).collect();
            texts.push(t);
        }
        // line-shaped configs, which mostly parse, with tricky values
        for _ in 0..300 {
            let mut t = String::new();
            for _ in 0..pick(&["1", "22", "333", "4444"]).len() {
                t.push_str(pick(&HEADS));
                for _ in 0..pick(&["", "1", "22"]).len() {
                    t.push_str(pick(&["\t", " ", ""]));
                    t.push_str(pick(&["name", "fsmonitor", "Bare", "url", "a-b"]));
                    t.push_str(pick(&[" = ", "=", " =", "\n", ""]));
                    for _ in 0..pick(&["1", "22", "333", "4444"]).len() {
                        t.push_str(pick(&VALUE_FRAGS));
                    }
                    t.push_str(pick(&["\n", "\r\n", " # c\n", " ; c \\\n"]));
                }
            }
            texts.push(t);
        }
        let mut compared = 0;
        for text in &texts {
            let theirs = git_list(&git, &dir, text);
            let mut strict = false;
            let model = git_model::parse(text.as_bytes(), &mut strict);
            assert_eq!(model, theirs, "model and git differ on {text:?}");
            match entries(text.strip_prefix('\u{feff}').unwrap_or(text)) {
                Some(es) => {
                    assert_eq!(Some(es), theirs, "guard and git differ on {text:?}");
                    compared += 1;
                }
                None => assert!(theirs.is_none() || strict, "guard refused {text:?}"),
            }
        }
        let first = git_list(&git, &dir, CORPUS[0]).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(first.iter().any(|(k, _)| k == b"core.fsmonitor"));
        assert!(!config_safe(None, CORPUS[0].as_bytes()));
        assert!(compared > 100, "only {compared} configs parsed");
    }

    #[test]
    fn redirects_must_lead_into_a_git_tree_inside_the_project() {
        assert!(redirect_safe(
            &rp("sub/.git"),
            b"gitdir: ../.git/modules/sub\n"
        ));
        assert!(redirect_safe(&rp(".git/worktrees/w/commondir"), b"../..\n"));
        assert!(!redirect_safe(&rp("sub/.git"), b"gitdir: ../evil\n"));
        assert!(!redirect_safe(
            &rp("sub/.git"),
            b"gitdir: /home/u/proj/.git\n"
        ));
        assert!(!redirect_safe(&rp("sub/.git"), b"gitdir: ../../..\n"));
        assert!(!redirect_safe(&rp("sub/.git"), b"gitdir: ../.git/hooks\n"));
        assert!(!redirect_safe(
            &rp("sub/.git"),
            b"gitdir: ../.git/modules/x\nmore\n"
        ));
        assert!(!redirect_safe(&rp("sub/.git"), b"../.git/modules/sub\n"));
        assert!(!redirect_safe(
            &rp(".git/worktrees/w/commondir"),
            b"../../../evil\n"
        ));
        assert!(!redirect_safe(
            &rp(".git/worktrees/w/commondir"),
            b"../../../.git/../evil\n"
        ));
    }
}
