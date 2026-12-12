use super::rules::Rules;
use crate::proto::{RelPath, TEXT_MAX};
use crate::sys;
use crate::sys::fd::{AsFd, BorrowedFd};
use crate::sys::fs::OFlags;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

pub const GIT_OUT_MAX: usize = 64 << 20;
pub(crate) const DOTGIT_MAX: usize = 4096;
const CONFIG_MAX: usize = 1 << 20;
const INCLUDE_DEPTH: u32 = 10;
pub(crate) const INDEX_MAX: usize = 128 << 20;
// no filesystem takes a longer path; bounds each v4 path rebuilt from the one before it
const INDEX_PATH_MAX: usize = 4096;
const INDEX_LIMITS: IndexLimits = IndexLimits {
    entries: 2 << 20,
    paths: 256 << 20,
};
// global excludes plus an external info/exclude must fit one ExcludeSrc on the wire
pub(crate) const EXTRA_PART_MAX: usize = TEXT_MAX / 2 - 1;

const GIT_ENV_REMOVE: [&str; 9] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CEILING_DIRECTORIES",
];

// runs git with a fixed argv in a directory and returns (exit code, capped stdout); injected so tests see every spawn
pub type GitRun<'a> = &'a dyn Fn(&Path, &[&str], usize) -> io::Result<(i32, Vec<u8>)>;

#[derive(Clone, Debug)]
pub struct RepoInfo {
    pub worktree: RelPath,
    pub gitdir: Option<PathBuf>,
    pub common: Option<PathBuf>,
    // these are Some only when the git dir lives inside the project root
    pub common_rel: Option<RelPath>,
    pub index_rel: Option<RelPath>,
}

pub fn read_bounded(path: &Path, max: usize) -> io::Result<Option<Vec<u8>>> {
    let f = match crate::sys::open_nofollow(OpenOptions::new().read(true), path, true) {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if !f.metadata()?.is_file() {
        return Ok(None);
    }
    let mut out = Vec::new();
    f.take(max as u64 + 1).read_to_end(&mut out)?;
    if out.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds its size limit",
        ));
    }
    Ok(Some(out))
}

fn abs(root: &Path, p: &RelPath) -> PathBuf {
    if p.is_root() {
        root.to_path_buf()
    } else {
        root.join(p.as_str())
    }
}

fn rel_inside(root_c: &Path, p: &Path) -> Option<RelPath> {
    RelPath::new(p.strip_prefix(root_c).ok()?.to_str()?).ok()
}

// a gitlink file reads "gitdir: <path>", relative to the directory holding it
fn resolve_gitdir(wt_abs: &Path) -> Option<PathBuf> {
    let dotgit = wt_abs.join(".git");
    let md = fs::symlink_metadata(&dotgit).ok()?;
    if md.is_dir() {
        return crate::sys::paths::canonicalize(&dotgit).ok();
    }
    if !md.is_file() {
        return None;
    }
    let text = read_bounded(&dotgit, DOTGIT_MAX).ok()??;
    let first = text.split(|&b| b == b'\n').next()?;
    let target = first.strip_prefix(b"gitdir:")?.trim_ascii();
    if target.is_empty() {
        return None;
    }
    crate::sys::paths::canonicalize(wt_abs.join(crate::sys::paths::from_bytes(target)?)).ok()
}

fn common_dir(gitdir: &Path) -> PathBuf {
    let Ok(Some(text)) = read_bounded(&gitdir.join("commondir"), DOTGIT_MAX) else {
        return gitdir.to_path_buf();
    };
    let target = text
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or_default()
        .trim_ascii();
    if target.is_empty() {
        return gitdir.to_path_buf();
    }
    crate::sys::paths::from_bytes(target)
        .and_then(|t| crate::sys::paths::canonicalize(gitdir.join(t)).ok())
        .unwrap_or_else(|| gitdir.to_path_buf())
}

pub fn inspect(root: &Path, worktree: &RelPath) -> RepoInfo {
    let root_c = crate::sys::paths::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let gitdir = resolve_gitdir(&abs(root, worktree));
    let common = gitdir.as_deref().map(common_dir);
    let common_rel = common.as_deref().and_then(|c| rel_inside(&root_c, c));
    let index_rel = gitdir
        .as_deref()
        .and_then(|g| rel_inside(&root_c, &g.join("index")));
    RepoInfo {
        worktree: worktree.clone(),
        gitdir,
        common,
        common_rel,
        index_rel,
    }
}

// registers a worktree that has a .git entry: info/exclude, excludes file and tracked-ignored exceptions
pub fn register(rules: &mut Rules, root: &Path, worktree: &RelPath) -> RepoInfo {
    register_with(rules, root, worktree, &run_git)
}

pub fn register_with(rules: &mut Rules, root: &Path, worktree: &RelPath, run: GitRun) -> RepoInfo {
    if worktree.is_root() {
        probe_fold(rules, root);
    }
    if rules.untrusted_tree() {
        return register_untrusted(rules, root, worktree);
    }
    let info = inspect(root, worktree);
    let wt_abs = abs(root, worktree);
    let nominal = RelPath::new(&join_rel(worktree, ".git")).unwrap_or_else(|_| worktree.clone());
    rules.add_repo(worktree, info.common_rel.as_ref().unwrap_or(&nominal));

    let mut extra = read_excludes(run, &wt_abs, info.common.as_deref());
    if let Some(common) = info.common.as_deref() {
        let text = read_bounded(&common.join("info").join("exclude"), EXTRA_PART_MAX)
            .ok()
            .flatten();
        match info
            .common_rel
            .as_ref()
            .and_then(|c| RelPath::new(&join_rel(c, "info/exclude")).ok())
        {
            Some(rel) => {
                rules.set_rule_file(&rel, text.as_deref());
            }
            None => {
                if let Some(t) = text {
                    extra.push(b'\n');
                    extra.extend_from_slice(&t);
                }
            }
        }
    }
    rules.set_extra(worktree, Some(&extra));
    rules.set_repo_exceptions(worktree, tracked_ignored_with(run, &wt_abs, worktree));
    info
}

// a project root that is not itself a repo still honours the user's global excludes
pub fn register_plain_root(rules: &mut Rules, root: &Path) {
    register_plain_root_with(rules, root, &run_git);
}

pub fn register_plain_root_with(rules: &mut Rules, root: &Path, run: GitRun) {
    probe_fold(rules, root);
    if rules.untrusted_tree() {
        rules.set_extra(&RelPath::root(), None);
        return;
    }
    let extra = read_excludes(run, root, None);
    rules.set_extra(&RelPath::root(), Some(&extra));
}

// uploaded tree: reads only beneath the root, never through a symlink, never runs git or honours its config; outside gitlinks are ignored
fn register_untrusted(rules: &mut Rules, root: &Path, worktree: &RelPath) -> RepoInfo {
    let nominal = RelPath::new(&join_rel(worktree, ".git")).unwrap_or_else(|_| worktree.clone());
    let root_c = crate::sys::paths::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let Ok(root_fd) = open_root(root) else {
        rules.add_repo(worktree, &nominal);
        rules.set_extra(worktree, None);
        rules.set_repo_exceptions(worktree, Vec::new());
        return RepoInfo {
            worktree: worktree.clone(),
            gitdir: None,
            common: None,
            common_rel: None,
            index_rel: None,
        };
    };
    let info = inspect_contained(root_fd.as_fd(), &root_c, worktree);
    rules.add_repo(worktree, info.common_rel.as_ref().unwrap_or(&nominal));
    if let Some(rel) = info
        .common_rel
        .as_ref()
        .and_then(|c| RelPath::new(&join_rel(c, "info/exclude")).ok())
    {
        let text = read_beneath(root_fd.as_fd(), &rel, EXTRA_PART_MAX);
        rules.set_rule_file(&rel, text.as_deref());
    }
    rules.set_extra(worktree, None);
    rules.set_repo_exceptions(worktree, index_tracked_in(root_fd.as_fd(), &info));
    info
}

fn open_root(root: &Path) -> io::Result<crate::sys::fd::OwnedFd> {
    Ok(crate::sys::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        crate::sys::fs::Mode::empty(),
    )?)
}

fn open_entry(root_fd: BorrowedFd<'_>, rel: &RelPath) -> Option<File> {
    // open_beneath refuses a symlink in every component, the last one included
    sys::open_beneath(root_fd, rel, OFlags::RDONLY | OFlags::NONBLOCK)
        .ok()
        .map(File::from)
}

// a regular file beneath the root, reached without following any symlink, at most max bytes
fn read_beneath(root_fd: BorrowedFd<'_>, rel: &RelPath, max: usize) -> Option<Vec<u8>> {
    let f = open_entry(root_fd, rel)?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = Vec::new();
    f.take(max as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() <= max).then_some(out)
}

// resolves a path written in a gitlink or commondir lexically against base; None when it leaves the root
fn contained(root_c: &Path, base: &RelPath, target: &[u8]) -> Option<RelPath> {
    let t = crate::sys::paths::from_bytes(target)?;
    let (mut parts, rest): (Vec<&str>, &Path) = if t.is_absolute() {
        (Vec::new(), t.strip_prefix(root_c).ok()?)
    } else {
        (base.components().collect(), t)
    };
    for c in rest.components() {
        match c {
            Component::Normal(n) => parts.push(n.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    RelPath::new(&parts.join("/")).ok()
}

fn first_line(text: &[u8]) -> &[u8] {
    text.split(|&b| b == b'\n')
        .next()
        .unwrap_or_default()
        .trim_ascii()
}

pub fn inspect_contained(root_fd: BorrowedFd<'_>, root_c: &Path, worktree: &RelPath) -> RepoInfo {
    let gitdir_rel = RelPath::new(&join_rel(worktree, ".git"))
        .ok()
        .and_then(|dotgit| {
            let md = open_entry(root_fd, &dotgit)?.metadata().ok()?;
            if md.is_dir() {
                return Some(dotgit);
            }
            let text = read_beneath(root_fd, &dotgit, DOTGIT_MAX)?;
            let target = first_line(&text).strip_prefix(b"gitdir:")?.trim_ascii();
            if target.is_empty() {
                return None;
            }
            let rel = contained(root_c, worktree, target)?;
            open_entry(root_fd, &rel)?
                .metadata()
                .ok()?
                .is_dir()
                .then_some(rel)
        });
    let common_rel = gitdir_rel.as_ref().and_then(|g| {
        let Some(text) = RelPath::new(&join_rel(g, "commondir"))
            .ok()
            .and_then(|c| read_beneath(root_fd, &c, DOTGIT_MAX))
        else {
            return Some(g.clone());
        };
        let target = first_line(&text);
        if target.is_empty() {
            return Some(g.clone());
        }
        let rel = contained(root_c, g, target)?;
        open_entry(root_fd, &rel)?
            .metadata()
            .ok()?
            .is_dir()
            .then_some(rel)
    });
    let index_rel = gitdir_rel
        .as_ref()
        .and_then(|g| RelPath::new(&join_rel(g, "index")).ok());
    let to_abs = |r: &RelPath| abs(root_c, r);
    RepoInfo {
        worktree: worktree.clone(),
        gitdir: gitdir_rel.as_ref().map(to_abs),
        common: common_rel.as_ref().map(to_abs),
        common_rel,
        index_rel,
    }
}

// a superset of the tracked-but-ignored list, equivalent because exceptions only matter for ignored paths
fn index_tracked_in(root_fd: BorrowedFd<'_>, info: &RepoInfo) -> Vec<RelPath> {
    let Some(index) = info
        .index_rel
        .as_ref()
        .and_then(|r| read_beneath(root_fd, r, INDEX_MAX))
    else {
        return Vec::new();
    };
    let sha256 = info
        .common_rel
        .as_ref()
        .and_then(|c| RelPath::new(&join_rel(c, "config")).ok())
        .and_then(|c| read_beneath(root_fd, &c, CONFIG_MAX))
        .is_some_and(|b| {
            let mut fmt = None;
            scan_config(&String::from_utf8_lossy(&b), |sec, key, v| {
                if sec == "extensions" && key == "objectformat" {
                    fmt = Some(v);
                }
            });
            fmt.is_some_and(|f| f.eq_ignore_ascii_case("sha256"))
        });
    let Some(mut paths) = index_paths(&index, if sha256 { 32 } else { 20 }) else {
        return Vec::new();
    };
    paths.dedup();
    paths
        .iter()
        .filter_map(|p| std::str::from_utf8(p).ok())
        .filter_map(|s| RelPath::new(&join_rel(&info.worktree, s)).ok())
        .collect()
}

pub fn index_tracked(root: &Path, worktree: &RelPath) -> Vec<RelPath> {
    let root_c = crate::sys::paths::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let Ok(root_fd) = open_root(root) else {
        return Vec::new();
    };
    let info = inspect_contained(root_fd.as_fd(), &root_c, worktree);
    index_tracked_in(root_fd.as_fd(), &info)
}

// the tracked paths that may override ignore rules for a worktree: from git on a trusted tree, from the index otherwise
pub fn tracked_exceptions(root: &Path, worktree: &RelPath, untrusted: bool) -> Vec<RelPath> {
    if untrusted {
        index_tracked(root, worktree)
    } else {
        tracked_ignored(&abs(root, worktree), worktree)
    }
}

struct IndexLimits {
    entries: usize,
    // bytes of all paths kept together
    paths: usize,
}

// git's dircache format, versions 2 to 4; None for anything malformed or truncated, or beyond the limits
fn index_paths(data: &[u8], hash_len: usize) -> Option<Vec<Vec<u8>>> {
    index_paths_within(data, hash_len, &INDEX_LIMITS)
}

fn index_paths_within(data: &[u8], hash_len: usize, lim: &IndexLimits) -> Option<Vec<Vec<u8>>> {
    if data.get(..4)? != b"DIRC" {
        return None;
    }
    let be32 = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    let ver = be32(4)?;
    if !(2..=4).contains(&ver) {
        return None;
    }
    let count = be32(8)? as usize;
    if count > lim.entries {
        return None;
    }
    let fixed = 40 + hash_len + 2;
    let mut out = Vec::with_capacity(count.min(1 << 20));
    let mut total = 0usize;
    let mut prev: Vec<u8> = Vec::with_capacity(INDEX_PATH_MAX);
    let mut pos = 12;
    for _ in 0..count {
        let start = pos;
        let mode = be32(start + 24)?;
        let flags = u16::from_be_bytes(
            data.get(start + fixed - 2..start + fixed)?
                .try_into()
                .ok()?,
        );
        pos = start + fixed;
        if flags & 0x4000 != 0 {
            if ver < 3 {
                return None;
            }
            pos += 2;
        }
        let path: &[u8] = if ver == 4 {
            let (strip, n) = varint(data.get(pos..)?)?;
            pos += n;
            let end = pos + data.get(pos..)?.iter().position(|&b| b == 0)?;
            let keep = prev.len().checked_sub(strip)?;
            if keep + (end - pos) > INDEX_PATH_MAX {
                return None;
            }
            prev.truncate(keep);
            prev.extend_from_slice(&data[pos..end]);
            pos = end + 1;
            &prev
        } else {
            let end = pos + data.get(pos..)?.iter().position(|&b| b == 0)?;
            if end - pos > INDEX_PATH_MAX {
                return None;
            }
            let p = &data[pos..end];
            // one to eight nuls pad each entry to a multiple of eight bytes
            pos = start + ((end - start + 8) & !7);
            p
        };
        // a sparse index keeps whole directories as single entries
        if mode & sys::S_IFMT != sys::S_IFDIR {
            total += path.len();
            if total > lim.paths {
                return None;
            }
            out.push(path.to_vec());
        }
    }
    Some(out)
}

// the offset varint of index v4 path compression
fn varint(b: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    let mut c = *b.get(i)?;
    i += 1;
    let mut val = usize::from(c & 0x7f);
    while c & 0x80 != 0 {
        val = val.checked_add(1)?;
        if val > usize::MAX >> 7 {
            return None;
        }
        c = *b.get(i)?;
        i += 1;
        val = (val << 7) + usize::from(c & 0x7f);
    }
    Some((val, i))
}

// once per Rules; a root that cannot be probed is treated as folding names, which only refuses more
fn probe_fold(rules: &mut Rules, root: &Path) {
    if rules.fold_known() {
        return;
    }
    let probed = crate::sys::fs::open(
        root,
        crate::sys::fs::OFlags::RDONLY
            | crate::sys::fs::OFlags::DIRECTORY
            | crate::sys::fs::OFlags::CLOEXEC,
        crate::sys::fs::Mode::empty(),
    )
    .map_err(io::Error::from)
    .and_then(|fd| sys::probe_fold(fd.as_fd()));
    match probed {
        Ok((case, norm)) => rules.set_fs_fold(case, norm),
        Err(_) => rules.set_fs_fold(false, true),
    }
}

pub fn refresh_exceptions(rules: &mut Rules, root: &Path, worktree: &RelPath) {
    let list = tracked_exceptions(root, worktree, rules.untrusted_tree());
    rules.set_repo_exceptions(worktree, list);
}

fn join_rel(a: &RelPath, b: &str) -> String {
    if a.is_root() {
        b.to_owned()
    } else {
        format!("{}/{b}", a.as_str())
    }
}

fn read_excludes(run: GitRun, wt_abs: &Path, common: Option<&Path>) -> Vec<u8> {
    excludes_file_with(run, wt_abs, common)
        .and_then(|p| read_bounded(&p, EXTRA_PART_MAX).ok().flatten())
        .unwrap_or_default()
}

pub fn tracked_ignored(wt_abs: &Path, worktree: &RelPath) -> Vec<RelPath> {
    tracked_ignored_with(&run_git, wt_abs, worktree)
}

fn tracked_ignored_with(run: GitRun, wt_abs: &Path, worktree: &RelPath) -> Vec<RelPath> {
    let Ok((0, out)) = run(
        wt_abs,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--ignored",
            "--exclude-standard",
        ],
        GIT_OUT_MAX,
    ) else {
        return Vec::new();
    };
    out.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| std::str::from_utf8(s).ok())
        .filter_map(|s| {
            if worktree.is_root() {
                RelPath::new(s).ok()
            } else {
                RelPath::new(&format!("{}/{s}", worktree.as_str())).ok()
            }
        })
        .collect()
}

// fixed argv, no shell, no inherited repository overrides, no fsmonitor hook, output capped at max bytes
pub fn run_git(dir: &Path, args: &[&str], max: usize) -> io::Result<(i32, Vec<u8>)> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-C"])
        .arg(dir)
        .args(args);
    for k in GIT_ENV_REMOVE {
        cmd.env_remove(k);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    let mut out = Vec::new();
    let read = match child.stdout.take() {
        Some(s) => s.take(max as u64 + 1).read_to_end(&mut out).map(|_| ()),
        None => Ok(()),
    };
    if read.is_err() || out.len() > max {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "git output exceeds its limit",
        ));
    }
    let status = child.wait()?;
    Ok((status.code().unwrap_or(-1), out))
}

pub fn excludes_file(wt_abs: &Path, common: Option<&Path>) -> Option<PathBuf> {
    excludes_file_with(&run_git, wt_abs, common)
}

fn excludes_file_with(run: GitRun, wt_abs: &Path, common: Option<&Path>) -> Option<PathBuf> {
    match run(
        wt_abs,
        &["config", "--path", "--get", "core.excludesFile"],
        CONFIG_MAX,
    ) {
        Ok((0, out)) => {
            let v = out.strip_suffix(b"\n").unwrap_or(&out);
            if v.is_empty() {
                return None;
            }
            Some(wt_abs.join(crate::sys::paths::from_bytes(v)?))
        }
        Ok((1, _)) => default_excludes(),
        _ => {
            let mut val = None;
            for f in config_files(common) {
                parse_config(&f, 0, &mut val);
            }
            match val {
                Some(v) if v.is_empty() => None,
                Some(v) => Some(wt_abs.join(expand_tilde(&v))),
                None => default_excludes(),
            }
        }
    }
}

// git's own rule: HOME when set, and on windows the user profile otherwise
fn home() -> Option<PathBuf> {
    let set = env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    #[cfg(windows)]
    let set = set.or_else(crate::config::user_home);
    set
}

fn xdg_config() -> Option<PathBuf> {
    match env::var_os("XDG_CONFIG_HOME") {
        Some(x) if !x.is_empty() => Some(PathBuf::from(x)),
        _ => home().map(|h| h.join(".config")),
    }
}

fn default_excludes() -> Option<PathBuf> {
    xdg_config().map(|x| x.join("git").join("ignore"))
}

fn expand_tilde(v: &str) -> PathBuf {
    match (v.strip_prefix("~/"), home()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ if v == "~" => home().unwrap_or_else(|| PathBuf::from(v)),
        _ => PathBuf::from(v),
    }
}

// same order git reads them in; the last assignment wins
fn config_files(common: Option<&Path>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if env::var_os("GIT_CONFIG_NOSYSTEM").is_none() {
        v.push(
            env::var_os("GIT_CONFIG_SYSTEM")
                .map_or_else(|| PathBuf::from("/etc/gitconfig"), PathBuf::from),
        );
    }
    match env::var_os("GIT_CONFIG_GLOBAL") {
        Some(g) => v.push(PathBuf::from(g)),
        None => {
            if let Some(x) = xdg_config() {
                v.push(x.join("git").join("config"));
            }
            if let Some(h) = home() {
                v.push(h.join(".gitconfig"));
            }
        }
    }
    if let Some(c) = common {
        v.push(c.join("config"));
    }
    v
}

// fallback when git itself is unavailable: core.excludesFile and unconditional include.path only
fn parse_config(path: &Path, depth: u32, val: &mut Option<String>) {
    if depth > INCLUDE_DEPTH {
        return;
    }
    let Ok(Some(bytes)) = read_bounded(path, CONFIG_MAX) else {
        return;
    };
    scan_config(
        &String::from_utf8_lossy(&bytes),
        |section, key, value| match (section, key) {
            ("core", "excludesfile") => *val = Some(value),
            ("include", "path") if !value.is_empty() => {
                let inc = expand_tilde(&value);
                let inc = if inc.is_relative() {
                    path.parent().map_or(inc.clone(), |d| d.join(&inc))
                } else {
                    inc
                };
                parse_config(&inc, depth + 1, val);
            }
            _ => {}
        },
    );
}

// calls f with (section, key, value) for each assignment in a plain section; names are lowercased
fn scan_config(text: &str, mut f: impl FnMut(&str, &str, String)) {
    let mut section = String::new();
    let mut lines = text.lines();
    while let Some(raw) = lines.next() {
        let mut l = raw.trim_start();
        if let Some(rest) = l.strip_prefix('[') {
            let Some(end) = rest.find(']') else { continue };
            let hdr = &rest[..end];
            let name = hdr
                .split(|c: char| c.is_whitespace() || c == '.')
                .next()
                .unwrap_or_default();
            section = if hdr.len() == name.len() {
                name.to_ascii_lowercase()
            } else {
                String::new()
            };
            l = rest[end + 1..].trim_start();
        }
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        let (key, rawv) = match l.find('=') {
            Some(i) => (l[..i].trim(), &l[i + 1..]),
            None => continue,
        };
        let value = parse_value(rawv, &mut lines);
        f(&section, &key.to_ascii_lowercase(), value);
    }
}

fn parse_value<'a>(first: &'a str, rest: &mut impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut cur = first;
    loop {
        let mut chars = cur.chars();
        let mut cont = false;
        while let Some(c) = chars.next() {
            match c {
                '"' => quoted = !quoted,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('b') => {
                        out.pop();
                    }
                    Some(o) => out.push(o),
                    None => cont = true,
                },
                '#' | ';' if !quoted => break,
                c => out.push(c),
            }
        }
        if !cont {
            break;
        }
        match rest.next() {
            Some(n) => cur = n,
            None => break,
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::engine::tests::tmp;
    use crate::ignore::rules::Class;
    use crate::sys::symlink;
    use std::cell::Cell;

    const SECRET: &str = "secret-marker-7f3a";

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn write(p: &Path, text: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    // a file outside the root whose content must never reach the rules
    fn secret(dir: &Path) -> PathBuf {
        let p = dir.join("outside").join("secret");
        write(&p, format!("{SECRET}\n*.leak\n").as_bytes());
        fs::canonicalize(p).unwrap()
    }

    fn leaked(rules: &Rules) -> bool {
        rules
            .exclude_srcs()
            .iter()
            .any(|x| String::from_utf8_lossy(&x.text.0).contains(SECRET))
            || rules.classify(&rp("a.leak"), false) == Class::Ignored
    }

    fn untrusted() -> Rules {
        let mut r = Rules::new(&[]);
        r.set_untrusted_tree(true);
        r
    }

    // records every git invocation; answers as if git were not installed
    fn counting(
        n: &Cell<u32>,
    ) -> impl Fn(&Path, &[&str], usize) -> io::Result<(i32, Vec<u8>)> + '_ {
        move |_, _, _| {
            n.set(n.get() + 1);
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }

    fn entry(path: &str, mode: u32, hash_len: usize) -> Vec<u8> {
        let mut e = vec![0u8; 40 + hash_len + 2];
        e[24..28].copy_from_slice(&mode.to_be_bytes());
        let n = e.len();
        e[n - 2..].copy_from_slice(&(path.len() as u16).to_be_bytes());
        e
    }

    // git config reads a backslash as an escape, so a windows path is written with forward slashes
    fn git_path(p: &Path) -> String {
        p.display().to_string().replace('\\', "/")
    }

    fn index_v2(paths: &[&str]) -> Vec<u8> {
        let mut out = b"DIRC".to_vec();
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&(paths.len() as u32).to_be_bytes());
        for p in paths {
            let mut e = entry(p, 0o100_644, 20);
            e.extend_from_slice(p.as_bytes());
            let padded = (e.len() + 8) & !7;
            e.resize(padded, 0);
            out.extend_from_slice(&e);
        }
        out.extend_from_slice(&[0u8; 20]);
        out
    }

    #[test]
    fn an_absolute_excludes_file_is_ignored_on_an_untrusted_tree_and_honoured_on_a_trusted_one() {
        let t = tmp();
        let root = t.0.join("root");
        let secret = secret(&t.0);
        let cfg = format!("[core]\n\texcludesFile = {}\n", git_path(&secret));
        write(&root.join(".git/config"), cfg.as_bytes());

        let spawned = Cell::new(0);
        let mut rules = untrusted();
        register_with(&mut rules, &root, &RelPath::root(), &counting(&spawned));
        assert!(!leaked(&rules));
        assert_eq!(spawned.get(), 0);

        let mut lan = Rules::new(&[]);
        register_with(&mut lan, &root, &RelPath::root(), &counting(&spawned));
        assert!(leaked(&lan), "a lan host keeps honouring core.excludesFile");
        assert!(spawned.get() > 0);
    }

    #[test]
    fn include_path_is_not_followed_on_an_untrusted_tree() {
        let t = tmp();
        let root = t.0.join("root");
        let secret = secret(&t.0);
        let inc = t.0.join("outside").join("inc.cfg");
        write(
            &inc,
            format!("[core]\n\texcludesFile = {}\n", git_path(&secret)).as_bytes(),
        );
        let cfg = format!("[include]\n\tpath = {}\n", git_path(&inc));
        write(&root.join(".git/config"), cfg.as_bytes());

        let spawned = Cell::new(0);
        let mut rules = untrusted();
        register_with(&mut rules, &root, &RelPath::root(), &counting(&spawned));
        assert!(!leaked(&rules));
        assert_eq!(spawned.get(), 0);
    }

    #[test]
    fn a_plain_root_reads_no_global_excludes_when_untrusted() {
        let t = tmp();
        let root = t.0.join("root");
        let spawned = Cell::new(0);
        let mut rules = untrusted();
        register_plain_root_with(&mut rules, &root, &counting(&spawned));
        assert!(rules.exclude_srcs().is_empty());
        assert_eq!(spawned.get(), 0);
    }

    #[test]
    fn a_gitlink_leading_outside_the_root_is_refused() {
        let t = tmp();
        let root = t.0.join("root");
        let outside = t.0.join("outside").join("gitdir");
        write(&outside.join("info/exclude"), b"*.leak\n");
        write(&outside.join("index"), &index_v2(&["a.leak"]));
        let outside = fs::canonicalize(outside).unwrap();
        for link in [
            format!("gitdir: {}\n", outside.display()),
            "gitdir: ../outside/gitdir\n".to_owned(),
        ] {
            write(&root.join(".git"), link.as_bytes());
            let spawned = Cell::new(0);
            let mut rules = untrusted();
            let info = register_with(&mut rules, &root, &RelPath::root(), &counting(&spawned));
            assert!(info.gitdir.is_none(), "{link}");
            assert!(info.common.is_none(), "{link}");
            assert!(info.index_rel.is_none(), "{link}");
            assert!(!leaked(&rules), "{link}");
            assert_eq!(rules.classify(&rp("a.leak"), false), Class::Synced);
            assert_eq!(spawned.get(), 0);
        }
    }

    #[test]
    fn a_gitlink_inside_the_root_is_followed() {
        let t = tmp();
        let root = t.0.join("root");
        write(&root.join("store/wt/info/exclude"), b"*.log\n");
        write(&root.join("sub/.git"), b"gitdir: ../store/wt\n");
        let mut rules = untrusted();
        let spawned = Cell::new(0);
        let info = register_with(&mut rules, &root, &rp("sub"), &counting(&spawned));
        assert_eq!(info.common_rel, Some(rp("store/wt")));
        assert_eq!(rules.classify(&rp("sub/x.log"), false), Class::Ignored);
        assert_eq!(spawned.get(), 0);
    }

    #[test]
    fn a_commondir_leading_outside_the_root_is_refused() {
        let t = tmp();
        let root = t.0.join("root");
        let outside = t.0.join("outside").join("common");
        write(&outside.join("info/exclude"), b"*.leak\n");
        let outside = fs::canonicalize(outside).unwrap();
        for target in [
            outside.display().to_string(),
            "../../outside/common".to_owned(),
        ] {
            write(
                &root.join(".git/commondir"),
                format!("{target}\n").as_bytes(),
            );
            let spawned = Cell::new(0);
            let mut rules = untrusted();
            let info = register_with(&mut rules, &root, &RelPath::root(), &counting(&spawned));
            assert!(info.common.is_none(), "{target}");
            assert!(!leaked(&rules), "{target}");
            assert_eq!(spawned.get(), 0);
        }
    }

    #[test]
    fn info_exclude_inside_the_root_is_honoured_but_not_through_a_symlink() {
        let t = tmp();
        let root = t.0.join("root");
        write(&root.join(".git/info/exclude"), b"*.log\n");
        let mut rules = untrusted();
        register_with(
            &mut rules,
            &root,
            &RelPath::root(),
            &counting(&Cell::new(0)),
        );
        assert_eq!(rules.classify(&rp("x.log"), false), Class::Ignored);

        let secret = secret(&t.0);
        fs::remove_file(root.join(".git/info/exclude")).unwrap();
        symlink(&secret, root.join(".git/info/exclude")).unwrap();
        let mut rules = untrusted();
        register_with(
            &mut rules,
            &root,
            &RelPath::root(),
            &counting(&Cell::new(0)),
        );
        assert!(!leaked(&rules));

        fs::remove_file(root.join(".git/info/exclude")).unwrap();
        fs::remove_dir(root.join(".git/info")).unwrap();
        symlink(secret.parent().unwrap(), root.join(".git/info")).unwrap();
        fs::rename(&secret, secret.with_file_name("exclude")).unwrap();
        let mut rules = untrusted();
        register_with(
            &mut rules,
            &root,
            &RelPath::root(),
            &counting(&Cell::new(0)),
        );
        assert!(!leaked(&rules));
    }

    #[test]
    fn tracked_files_come_from_the_index_without_running_git() {
        let t = tmp();
        let root = t.0.join("root");
        write(&root.join(".git/info/exclude"), b"*.log\n");
        write(
            &root.join(".git/index"),
            &index_v2(&["keep.log", "src/a.rs"]),
        );
        let spawned = Cell::new(0);
        let mut rules = untrusted();
        register_with(&mut rules, &root, &RelPath::root(), &counting(&spawned));
        assert_eq!(rules.classify(&rp("keep.log"), false), Class::Synced);
        assert_eq!(rules.classify(&rp("other.log"), false), Class::Ignored);
        assert!(rules.ignored_without_exceptions(&rp("keep.log"), false));
        assert_eq!(spawned.get(), 0);

        let mut got = index_tracked(&root, &RelPath::root());
        got.sort_unstable();
        assert_eq!(got, vec![rp("keep.log"), rp("src/a.rs")]);
    }

    #[test]
    fn index_versions_and_hash_sizes_parse() {
        assert_eq!(
            index_paths(&index_v2(&["a", "bcdefgh", "dir/x"]), 20).unwrap(),
            vec![b"a".to_vec(), b"bcdefgh".to_vec(), b"dir/x".to_vec()]
        );
        // v4: each path drops a suffix of the previous one, then appends its own
        let mut v4 = b"DIRC".to_vec();
        v4.extend_from_slice(&4u32.to_be_bytes());
        v4.extend_from_slice(&3u32.to_be_bytes());
        for (strip, suffix, full) in [(0u8, "dir/a", "dir/a"), (1, "b", "dir/b"), (5, "z", "z")] {
            v4.extend_from_slice(&entry(full, 0o100_644, 32));
            v4.push(strip);
            v4.extend_from_slice(suffix.as_bytes());
            v4.push(0);
        }
        assert_eq!(
            index_paths(&v4, 32).unwrap(),
            vec![b"dir/a".to_vec(), b"dir/b".to_vec(), b"z".to_vec()]
        );
        // a sparse directory entry is not a tracked file
        let mut sparse = b"DIRC".to_vec();
        sparse.extend_from_slice(&4u32.to_be_bytes());
        sparse.extend_from_slice(&1u32.to_be_bytes());
        sparse.extend_from_slice(&entry("d/", 0o040_000, 20));
        sparse.extend_from_slice(b"\0d/\0");
        assert!(index_paths(&sparse, 20).unwrap().is_empty());
        // truncated or foreign data yields nothing rather than garbage
        let full = index_v2(&["abc"]);
        assert!(index_paths(&full[..30], 20).is_none());
        assert!(index_paths(b"NOPE\0\0\0\x02\0\0\0\x01", 20).is_none());
        assert_eq!(varint(&[0x80, 0x00]), Some((128, 2)));
    }

    fn v4_index(entries: &[(usize, &[u8])]) -> Vec<u8> {
        let mut v4 = b"DIRC".to_vec();
        v4.extend_from_slice(&4u32.to_be_bytes());
        v4.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
        let head = entry("x", 0o100_644, 20);
        for (strip, suffix) in entries {
            v4.extend_from_slice(&head);
            let mut n = *strip;
            let mut var = vec![u8::try_from(n & 0x7f).unwrap()];
            n >>= 7;
            while n > 0 {
                n -= 1;
                var.insert(0, 0x80 | u8::try_from(n & 0x7f).unwrap());
                n >>= 7;
            }
            v4.extend_from_slice(&var);
            v4.extend_from_slice(suffix);
            v4.push(0);
        }
        v4
    }

    #[test]
    fn a_v4_index_whose_paths_keep_growing_is_refused() {
        // each entry keeps the whole previous path and adds a byte: memory would grow with the square of the count
        let grow = v4_index(&vec![(0, &b"a"[..]); 6000]);
        assert!(grow.len() < 1 << 20);
        assert!(index_paths(&grow, 20).is_none());
        let fits = v4_index(&vec![(0, &b"a"[..]); INDEX_PATH_MAX]);
        let got = index_paths(&fits, 20).unwrap();
        assert_eq!(got.last().unwrap().len(), INDEX_PATH_MAX);
        let long = index_v2(&[&"d/".repeat(INDEX_PATH_MAX / 2 + 1)]);
        assert!(index_paths(&long, 20).is_none());
    }

    #[test]
    fn index_entries_and_path_bytes_are_capped() {
        // long paths that each differ from the last in one byte: small on disk, large once expanded
        let long = vec![b'p'; 4000];
        let mut entries = vec![(0, &long[..])];
        entries.extend(std::iter::repeat_n((1, &b"q"[..]), 299));
        let v4 = v4_index(&entries);
        let lim = IndexLimits {
            entries: 1000,
            paths: 1 << 20,
        };
        assert!(index_paths_within(&v4, 20, &lim).is_none());
        let roomy = IndexLimits {
            entries: 1000,
            paths: 2 << 20,
        };
        let got = index_paths_within(&v4, 20, &roomy).unwrap();
        assert_eq!(got.len(), 300);
        assert!(got.iter().map(Vec::len).sum::<usize>() <= roomy.paths);
        let few = IndexLimits {
            entries: 299,
            paths: 2 << 20,
        };
        assert!(index_paths_within(&v4, 20, &few).is_none());
        let mut huge = b"DIRC".to_vec();
        huge.extend_from_slice(&2u32.to_be_bytes());
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(index_paths(&huge, 20).is_none());
    }
}
