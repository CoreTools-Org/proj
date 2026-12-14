// git by shelling out to the user's git: hooks, signing, credential helpers and filters all behave as in a shell
pub mod exec;
pub mod forge;
pub mod log;
pub mod patch;
pub mod status;
pub mod suggest;

use crate::host::gitguard;
use crate::proto::RelPath;
use crate::tui::app::msg::Data;
use crossbeam_channel::Sender;
use exec::Output;
pub use patch::FileDiff;
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

const QUEUE_MAX: usize = 16;
const PATHS_PER_CALL: usize = 500;
const SSH_BATCH: &str = "ssh -o BatchMode=yes";
// ends option parsing before a remote, ref or revision, so a name that starts with '-' is never an option
const EOO: &str = "--end-of-options";
const MODULES_DEPTH: usize = 16;
// directory entries the shared-tree guard reads per request before it refuses the tree
const WALK_BUDGET: usize = 100_000;
// carries the empty value that clears branch.<name>.mergeoptions, whatever the branch name holds
const EMPTY_ENV: &str = "PROJ_GIT_EMPTY";

// a shared tree runs nothing others wrote: no hooks, fsmonitor, bare-repo discovery, local or ext transport, submodule recursion or bundle uri
pub(crate) const SHARED_CONFIG: [&str; 11] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "safe.bareRepository=explicit",
    "protocol.file.allow=never",
    "protocol.ext.allow=never",
    "diff.submodule=short",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
    "push.recurseSubmodules=no",
    "fetch.bundleURI=",
    "transfer.bundleURI=false",
];

// for exec jobs only, after SHARED_CONFIG: ssh, credential helpers and the pager never come from a
// repository. core.sshCommand is reset to plain ssh because an empty one makes git fail
pub(crate) const JOB_CONFIG: [&str; 3] = [
    "core.sshCommand=ssh",
    "credential.helper=",
    "core.pager=cat",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitReq {
    Status,
    Diff {
        path: String,
        staged: bool,
        untracked: bool,
    },
    Stage {
        paths: Vec<String>,
    },
    Unstage {
        paths: Vec<String>,
    },
    // throws away working tree changes: restore for tracked files, clean for untracked
    Discard {
        paths: Vec<String>,
        untracked: bool,
    },
    ApplyPatch {
        patch: String,
        cached: bool,
        reverse: bool,
    },
    // replaces lines start..=end (1-based); `expect` is what they said when the review was written
    ApplySuggestion {
        path: String,
        start: u32,
        end: u32,
        lines: Vec<String>,
        expect: Vec<String>,
    },
    Commit {
        message: String,
        amend: bool,
        signoff: bool,
    },
    Branches,
    Switch {
        name: String,
    },
    CreateBranch {
        name: String,
        from: Option<String>,
    },
    DeleteBranch {
        name: String,
        force: bool,
    },
    RenameBranch {
        from: String,
        to: String,
    },
    // no upstream unsets it
    SetUpstream {
        branch: String,
        upstream: Option<String>,
    },
    // merges the named branch into the current one; conflicts stop it for the user to resolve
    MergeBranch {
        name: String,
    },
    // replays the current branch on top of `onto`
    Rebase {
        onto: String,
    },
    Log {
        skip: usize,
        limit: usize,
    },
    Show {
        rev: String,
    },
    StashList,
    StashPush {
        message: Option<String>,
        include_untracked: bool,
    },
    StashApply {
        index: usize,
        pop: bool,
    },
    StashDrop {
        index: usize,
    },
    StashShow {
        index: usize,
    },
    Pull,
    Push {
        set_upstream: bool,
    },
    Fetch,
    CheckoutPr {
        number: u64,
        branch: String,
    },
    Remote,
    // kills the running operation's process group; never queued
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitResp {
    Status(Status),
    Diff(FileDiff),
    Done { op: &'static str, out: String },
    Failed { op: &'static str, err: GitError },
    Branches(Vec<Branch>),
    // rows (graph lines included) and whether more commits may follow
    Log(Vec<LogRow>, bool),
    Show(Vec<FileDiff>),
    Stashes(Vec<Stash>),
    Remote(Option<String>),
    NotRepo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitError {
    // another process holds the index lock; retrying is safe, the lock is never removed
    Locked(String),
    Spawn(String),
    Timeout,
    Cancelled,
    Exit { code: i32, text: String },
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Locked(t) => write!(f, "git is busy in another process (index.lock): {t}"),
            Self::Spawn(e) => write!(f, "cannot run git: {e}"),
            Self::Timeout => f.write_str("git did not answer in time"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Exit { text, .. } if text.is_empty() => f.write_str("git failed"),
            Self::Exit { text, .. } => f.write_str(text),
        }
    }
}

impl std::error::Error for GitError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    // the old name of a rename or copy
    pub orig: Option<String>,
    // M A D R C T from the porcelain status code
    pub code: char,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoOp {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Bisect,
}

impl RepoOp {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Bisect => "bisect",
        }
    }

    pub fn abort_hint(self) -> &'static str {
        match self {
            Self::Merge => "git merge --abort",
            Self::Rebase => "git rebase --abort",
            Self::CherryPick => "git cherry-pick --abort",
            Self::Revert => "git revert --abort",
            Self::Bisect => "git bisect reset",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub staged: Vec<FileEntry>,
    pub unstaged: Vec<FileEntry>,
    pub untracked: Vec<String>,
    pub conflicted: Vec<String>,
    pub op: Option<RepoOp>,
    pub counts: LineCounts,
    // when the last fetch finished, unix seconds; None when this clone never fetched
    pub fetched: Option<i64>,
}

// added and removed lines per path from `git diff --numstat`; binary files are left out
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineCounts {
    pub staged: BTreeMap<String, (u32, u32)>,
    pub unstaged: BTreeMap<String, (u32, u32)>,
}

impl Status {
    pub fn dirty(&self) -> usize {
        self.staged.len() + self.unstaged.len() + self.untracked.len() + self.conflicted.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    // short name: `main` or `origin/main`
    pub name: String,
    pub remote: bool,
    pub sha: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub gone: bool,
    pub current: bool,
    pub time: i64,
    // subject of the tip commit
    pub subject: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogRow {
    pub graph: String,
    // empty on rows that only draw graph lines
    pub hash: String,
    pub author: String,
    pub when: i64,
    pub refs: Vec<String>,
    pub subject: String,
}

impl LogRow {
    pub fn is_commit(&self) -> bool {
        !self.hash.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stash {
    pub index: usize,
    pub name: String,
    pub when: i64,
    pub message: String,
}

pub fn op_name(req: &GitReq) -> &'static str {
    match req {
        GitReq::Status => "status",
        GitReq::Diff { .. } => "diff",
        GitReq::Stage { .. } => "stage",
        GitReq::Unstage { .. } => "unstage",
        GitReq::Discard { .. } => "discard",
        GitReq::ApplyPatch { .. } => "apply",
        GitReq::ApplySuggestion { .. } => "suggestion",
        GitReq::Commit { .. } => "commit",
        GitReq::Branches => "branches",
        GitReq::Switch { .. } => "switch",
        GitReq::CreateBranch { .. } => "branch",
        GitReq::DeleteBranch { .. } => "delete-branch",
        GitReq::RenameBranch { .. } => "rename-branch",
        GitReq::SetUpstream { .. } => "upstream",
        GitReq::MergeBranch { .. } => "merge-branch",
        GitReq::Rebase { .. } => "rebase",
        GitReq::Log { .. } => "log",
        GitReq::Show { .. } => "show",
        GitReq::StashList => "stash-list",
        GitReq::StashPush { .. } => "stash",
        GitReq::StashApply { pop: false, .. } => "stash-apply",
        GitReq::StashApply { pop: true, .. } => "stash-pop",
        GitReq::StashDrop { .. } => "stash-drop",
        GitReq::StashShow { .. } => "stash-show",
        GitReq::Pull => "pull",
        GitReq::Push { .. } => "push",
        GitReq::Fetch => "fetch",
        GitReq::CheckoutPr { .. } => "checkout-pr",
        GitReq::Remote => "remote",
        GitReq::Cancel => "cancel",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    // never takes locks, has a time limit
    Read,
    // may run hooks, no time limit, never opens an editor
    Write,
    // talks to a remote; ssh must not prompt on the terminal
    Net,
}

fn needs_login(text: &str) -> bool {
    [
        "Permission denied",
        "Authentication failed",
        "could not read Username",
        "could not read Password",
        "Host key verification failed",
        "terminal prompts disabled",
    ]
    .iter()
    .any(|p| text.contains(p))
}

fn failure(o: &Output, mode: Mode) -> GitError {
    let text = o.combined();
    if text.contains("index.lock")
        && (text.contains("File exists") || text.contains("Unable to create"))
    {
        return GitError::Locked(text);
    }
    let text = if mode == Mode::Net && needs_login(&text) {
        format!("{text}\nrun the same command in a shell to sign in, then retry")
    } else {
        text
    };
    GitError::Exit { code: o.code, text }
}

fn fail(op: &'static str, err: GitError) -> GitResp {
    if let GitError::Exit { text, .. } = &err
        && text.contains("not a git repository")
    {
        return GitResp::NotRepo;
    }
    GitResp::Failed { op, err }
}

fn exit_err(text: impl Into<String>) -> GitError {
    GitError::Exit {
        code: 1,
        text: text.into(),
    }
}

// textconv, external diff and gpg are named by repository config, so proj's own diffs and logs never run them
fn no_diff_drivers<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let (at, signed) = match args {
        ["show" | "log", ..] => (1, true),
        ["diff", ..] => (1, false),
        ["stash", "show", ..] => (2, false),
        _ => return args.to_vec(),
    };
    let mut v = args[..at].to_vec();
    v.extend(["--no-textconv", "--no-ext-diff"]);
    if signed {
        v.push("--no-show-signature");
    }
    v.extend_from_slice(&args[at..]);
    v
}

// status and diff that never look inside a submodule, and fetch and pull that never recurse into one
fn no_submodules(mut args: Vec<&str>) -> Vec<&str> {
    let opts = || args.iter().take_while(|a| **a != "--");
    let flag = match args.first() {
        Some(&"status") => "--ignore-submodules=all",
        Some(&"diff") if !opts().any(|a| *a == "--no-index") => "--ignore-submodules=all",
        Some(&("fetch" | "pull")) => "--no-recurse-submodules",
        _ => return args,
    };
    args.insert(1, flag);
    args
}

// filter drivers defined by the repository's own config (local and worktree scope, includes followed)
fn repo_filters(listing: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut recs = listing.split(|&b| b == 0);
    while let (Some(scope), Some(kv)) = (recs.next(), recs.next()) {
        if !matches!(scope, b"local" | b"worktree") {
            continue;
        }
        let key = kv.split(|&b| b == b'\n').next().unwrap_or_default();
        let key = String::from_utf8_lossy(key);
        if let Some(name) = filter_name(&key)
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_owned());
        }
    }
    out
}

// the driver name in filter.<name>.<var>; the name may itself hold dots
fn filter_name(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("filter.")?;
    let (name, _) = rest.rsplit_once('.')?;
    Some(name)
}

// the -c overrides that leave a filter driver with nothing to run and nothing that must succeed
fn neutral_filter(name: &str) -> Result<Vec<String>, GitError> {
    if name.contains(['=', '\n', '\0']) {
        return Err(exit_err(format!(
            "the repository config defines a filter named {name:?}, which proj cannot switch off; \
             rename it or run git yourself"
        )));
    }
    Ok(["clean=", "smudge=", "process=", "required=false"]
        .iter()
        .flat_map(|v| ["-c".to_owned(), format!("filter.{name}.{v}")])
        .collect())
}

// others may write this tree's .git: a guest mount, a cloud-linked directory or a hosted tree
fn shared_tree(root: &Path) -> bool {
    let root = crate::sys::paths::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if crate::links::linked_project(&root).is_some() {
        return true;
    }
    if let Ok(dirs) = crate::config::Dirs::discover()
        && root
            .ancestors()
            .any(|a| dirs.project_dir(a).join(crate::host::INDEX_FILE).is_file())
    {
        return true;
    }
    proj_mounts().iter().any(|m| root.starts_with(m))
}

#[cfg(target_os = "macos")]
fn proj_mounts() -> Vec<PathBuf> {
    Command::new("/sbin/mount")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| crate::doctor::proj_mounts_bsd(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

#[cfg(not(target_os = "macos"))]
fn proj_mounts() -> Vec<PathBuf> {
    std::fs::read_to_string("/proc/self/mountinfo")
        .map(|t| crate::doctor::proj_mounts(&t))
        .unwrap_or_default()
}

// opened without blocking so a fifo planted in its place cannot stall the guard
fn read_small(path: &Path) -> Result<Option<Vec<u8>>, GitError> {
    let unreadable = |e: io::Error| exit_err(format!("cannot read {}: {e}", path.display()));
    let f = match crate::sys::paths::open_read_nonblock(path) {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(unreadable(e)),
    };
    if !f.metadata().map_err(unreadable)?.is_file() {
        return Err(exit_err(format!(
            "{} is not a regular file, and others can write this project's .git; proj will not run git here",
            path.display()
        )));
    }
    let mut text = Vec::new();
    f.take(gitguard::CONTENT_MAX as u64 + 1)
        .read_to_end(&mut text)
        .map_err(unreadable)?;
    Ok(Some(text))
}

// where path sits in the project, for the checks that depend on it
fn project_rel(root: &Path, path: &Path) -> Option<RelPath> {
    let real = crate::sys::paths::canonicalize(path).ok()?;
    let root = crate::sys::paths::canonicalize(root).ok()?;
    RelPath::new(real.strip_prefix(root).ok()?.to_str()?).ok()
}

// the config file at path, if any, must pass the guard that host commits apply to a guest's .git writes
fn config_file_safe(root: &Path, path: &Path) -> Result<(), GitError> {
    let Some(text) = read_small(path)? else {
        return Ok(());
    };
    let rel = project_rel(root, path);
    if text.len() <= gitguard::CONTENT_MAX && gitguard::config_safe(rel.as_ref(), &text) {
        return Ok(());
    }
    Err(exit_err(format!(
        "{} has settings that could make git run a command or read files outside the project, and others \
         can write this project's .git; proj will not run git here until it is reviewed and cleaned up",
        path.display()
    )))
}

// symlinks are never followed and `budget` caps entries read, so a planted tree cannot stall the walk; submodule names may hold slashes
fn git_dir_safe(root: &Path, dir: &Path, depth: usize, budget: &mut usize) -> Result<(), GitError> {
    if depth > MODULES_DEPTH {
        return Err(exit_err(format!(
            "{} nests too deep for proj to check",
            dir.display()
        )));
    }
    config_file_safe(root, &dir.join("config"))?;
    config_file_safe(root, &dir.join("config.worktree"))?;
    let unreadable = |e: io::Error| exit_err(format!("cannot read {}: {e}", dir.display()));
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(e) => return Err(unreadable(e)),
    };
    let repo = std::fs::symlink_metadata(dir.join("HEAD")).is_ok();
    for e in entries {
        let e = e.map_err(unreadable)?;
        let Some(left) = budget.checked_sub(1) else {
            return Err(exit_err(format!(
                "the git directories under {} hold more than {WALK_BUDGET} entries, more than proj will check \
                 when others can write this project's .git; proj will not run git here",
                dir.display()
            )));
        };
        *budget = left;
        if repo && !matches!(e.file_name().to_str(), Some("modules" | "worktrees")) {
            continue;
        }
        let path = e.path();
        let ft = e.file_type().map_err(unreadable)?;
        if ft.is_symlink() {
            return Err(exit_err(format!(
                "{} is a symbolic link where git looks for nested repositories, and others can write this \
                 project's .git; proj will not follow it or run git here",
                path.display()
            )));
        }
        if ft.is_dir() {
            git_dir_safe(root, &path, depth + 1, budget)?;
        }
    }
    Ok(())
}

// git dir and common dir from the .git directory or gitfile and the commondir file
fn work_tree_git_dirs(wt: &Path) -> Result<Option<(PathBuf, PathBuf)>, GitError> {
    let dotgit = wt.join(".git");
    let unsafe_link = |why: &str| {
        exit_err(format!(
            "{} {why}, and others can write this project; proj will not run git here",
            dotgit.display()
        ))
    };
    let meta = match std::fs::metadata(&dotgit) {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(exit_err(format!("cannot read {}: {e}", dotgit.display()))),
    };
    let dir = if meta.is_dir() {
        dotgit.clone()
    } else {
        // git reads "gitdir: <path>", drops trailing line ends and resolves a relative path from the file's dir
        let text = read_small(&dotgit)?.unwrap_or_default();
        let text =
            std::str::from_utf8(&text).map_err(|_| unsafe_link("is not a gitfile git can read"))?;
        let target = text
            .strip_prefix("gitdir: ")
            .map(|t| t.trim_end_matches(['\n', '\r']))
            .filter(|t| !t.is_empty() && !t.contains(['\n', '\0']))
            .ok_or_else(|| unsafe_link("is not a gitfile git can read"))?;
        wt.join(target)
    };
    let real = |p: &Path| {
        crate::sys::paths::canonicalize(p).map_err(|e| {
            unsafe_link(&format!(
                "leads to {}, which cannot be resolved: {e}",
                p.display()
            ))
        })
    };
    let dir = real(&dir)?;
    let common = match read_small(&dir.join("commondir"))? {
        Some(t) => {
            let t = String::from_utf8(t)
                .map_err(|_| unsafe_link("leads to a commondir git cannot read"))?;
            real(&dir.join(t.trim_end_matches(['\n', '\r'])))?
        }
        None => dir.clone(),
    };
    Ok(Some((dir, common)))
}

// writes are guarded only inside a .git tree, so a git dir anywhere else (a synced bare repository) is never used
fn in_git_class(dir: &Path) -> Result<(), GitError> {
    let real = crate::sys::paths::canonicalize(dir)
        .map_err(|e| exit_err(format!("cannot resolve {}: {e}", dir.display())))?;
    if real
        .components()
        .any(|c| c.as_os_str().to_str().is_some_and(gitguard::is_dotgit))
    {
        return Ok(());
    }
    Err(exit_err(format!(
        "the git directory {} is not inside a .git directory, and others can write this project; proj will not \
         run git here",
        real.display()
    )))
}

fn safe_name(kind: &str, name: &str) -> Result<(), GitError> {
    if name.is_empty() || name.starts_with('-') || name.chars().any(char::is_control) {
        return Err(exit_err(format!(
            "the {kind} name {name:?} is not safe to pass to git"
        )));
    }
    Ok(())
}

// the synchronous side: one git repository, one command at a time
pub struct Git {
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    git_dir: Option<PathBuf>,
    common_dir: Option<PathBuf>,
    // the work tree's top, found only in a shared tree, where git is pointed at the checked dirs
    top: Option<PathBuf>,
    ssh_batch: Option<bool>,
    shared: Option<bool>,
    // the config guard's verdict and the read filter overrides for the request being handled
    guarded: Option<Result<(), GitError>>,
    neutral: Option<Result<Vec<String>, GitError>>,
}

impl Git {
    pub fn new(root: PathBuf) -> Self {
        Self::with_cancel(root, Arc::default())
    }

    pub fn with_cancel(root: PathBuf, cancel: Arc<AtomicBool>) -> Self {
        Self {
            root,
            cancel,
            git_dir: None,
            common_dir: None,
            top: None,
            ssh_batch: None,
            shared: None,
            guarded: None,
            neutral: None,
        }
    }

    // refused in a shared tree whose config fails the guard; reads switch off the repo's filter drivers
    fn cmd(&mut self, mode: Mode, args: &[&str]) -> Result<Command, GitError> {
        self.cmd_with(mode, args, &[])
    }

    // cmd with extra global options before the subcommand
    fn cmd_with(
        &mut self,
        mode: Mode,
        args: &[&str],
        extra: &[String],
    ) -> Result<Command, GitError> {
        let guard = match &self.guarded {
            Some(g) => g.clone(),
            None => self.guard_config(),
        };
        self.guarded = Some(guard.clone());
        guard?;
        let mut pre = if mode == Mode::Read {
            let pre = match &self.neutral {
                Some(p) => p.clone(),
                None => self
                    .local_filters()
                    .iter()
                    .try_fold(Vec::new(), |mut v, n| {
                        v.extend(neutral_filter(n)?);
                        Ok(v)
                    }),
            };
            self.neutral = Some(pre.clone());
            pre?
        } else {
            Vec::new()
        };
        pre.extend_from_slice(extra);
        Ok(self.base_cmd(mode, args, &pre))
    }

    fn base_cmd(&mut self, mode: Mode, args: &[&str], pre: &[String]) -> Command {
        let shared = self.shared();
        let repo = match (&self.git_dir, &self.common_dir, &self.top) {
            (Some(dir), Some(common), Some(top)) if shared => {
                Some((dir.clone(), common.clone(), top.clone()))
            }
            _ => None,
        };
        let root = self.root.clone();
        self.repo_cmd(
            &root,
            repo.as_ref()
                .map(|(d, c, t)| (d.as_path(), c.as_path(), t.as_path())),
            mode,
            args,
            pre,
        )
    }

    // in a shared tree `repo` names exactly the repository whose config was checked
    fn repo_cmd(
        &mut self,
        cwd: &Path,
        repo: Option<(&Path, &Path, &Path)>,
        mode: Mode,
        args: &[&str],
        pre: &[String],
    ) -> Command {
        let shared = self.shared();
        let mut c = Command::new("git");
        c.arg("--no-pager").arg("-C").arg(cwd);
        if let Some((dir, common, top)) = repo {
            c.arg("--git-dir")
                .arg(dir)
                .arg("--work-tree")
                .arg(top)
                .env("GIT_COMMON_DIR", common);
        }
        c.args(["-c", "core.quotePath=false"]);
        if shared {
            for kv in SHARED_CONFIG {
                c.args(["-c", kv]);
            }
        }
        // reads run nothing the repository names; write hooks run only in a private tree, never in a shared one
        if mode == Mode::Read {
            c.args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "log.showSignature=false",
            ]);
        }
        c.args(pre);
        let argv = no_diff_drivers(args);
        c.args(if shared { no_submodules(argv) } else { argv })
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("GIT_LITERAL_PATHSPECS", "1");
        match mode {
            // a partial clone fetches a missing object over the network, which only Net may do
            Mode::Read => {
                c.env("GIT_OPTIONAL_LOCKS", "0")
                    .env("GIT_NO_LAZY_FETCH", "1");
            }
            Mode::Write | Mode::Net => {
                c.env("GIT_EDITOR", "true")
                    .env("GIT_SEQUENCE_EDITOR", "true")
                    .env("GIT_MERGE_AUTOEDIT", "no");
            }
        }
        // stash -u cleans untracked files through internal pathspecs that literal mode breaks
        if args.first() == Some(&"stash") {
            c.env_remove("GIT_LITERAL_PATHSPECS");
        }
        if mode == Mode::Net && self.wants_batch_ssh() {
            c.env("GIT_SSH_COMMAND", SSH_BATCH);
        }
        c
    }

    // a passphrase prompt must fail fast instead of reading the tty, unless the user set their own ssh command
    fn wants_batch_ssh(&mut self) -> bool {
        if let Some(b) = self.ssh_batch {
            return b;
        }
        let own = std::env::var_os("GIT_SSH_COMMAND").is_some_and(|v| !v.is_empty())
            || self
                .probe(&["config", "--get", "core.sshCommand"])
                .is_ok_and(|o| !o.out().trim().is_empty());
        self.ssh_batch = Some(!own);
        !own
    }

    // git that only reads configuration or locates the repository, which runs nothing the repository names
    fn probe(&mut self, args: &[&str]) -> Result<Output, GitError> {
        let mut c = self.base_cmd(Mode::Read, args, &[]);
        let o = self.exec(Mode::Read, &mut c, None)?;
        if o.code == 0 {
            Ok(o)
        } else {
            Err(failure(&o, Mode::Read))
        }
    }

    fn shared(&mut self) -> bool {
        if let Some(s) = self.shared {
            return s;
        }
        let s = shared_tree(&self.root);
        self.shared = Some(s);
        s
    }

    // common dir holds the repository config, git dir the worktree config; a shared tree also needs the work tree top
    fn discover(&mut self) -> Result<(PathBuf, PathBuf), GitError> {
        if let (Some(common), Some(dir)) = (&self.common_dir, &self.git_dir) {
            return Ok((common.clone(), dir.clone()));
        }
        let shared = self.shared();
        let mut args = vec!["rev-parse", "--absolute-git-dir", "--git-common-dir"];
        if shared {
            args.push("--show-toplevel");
        }
        let o = self.probe(&args)?;
        let out = o.out();
        let mut lines = out.lines();
        let mut next = || {
            lines
                .next()
                .ok_or_else(|| exit_err("git did not say where the repository is"))
        };
        let dir = PathBuf::from(next()?);
        let common = self.root.join(next()?);
        if shared {
            self.top = Some(PathBuf::from(next()?));
        }
        self.common_dir = Some(common.clone());
        self.git_dir = Some(dir.clone());
        Ok((common, dir))
    }

    fn config_dirs(&mut self) -> Option<(PathBuf, PathBuf)> {
        self.discover().ok()
    }

    // config must pass the guest-write guard before any git runs; read again each time since it can change mid-session
    fn guard_config(&mut self) -> Result<(), GitError> {
        if !self.shared() {
            return Ok(());
        }
        let (common, dir) = self.discover()?;
        in_git_class(&common)?;
        in_git_class(&dir)?;
        let mut budget = WALK_BUDGET;
        git_dir_safe(&self.root, &common, 0, &mut budget)?;
        if dir != common {
            config_file_safe(&self.root, &dir.join("config.worktree"))?;
        }
        let top = self
            .top
            .clone()
            .ok_or_else(|| exit_err("git did not say where the work tree is"))?;
        self.guard_gitlinks(&top, None, 0, &mut budget)
    }

    // git follows every submodule's .git (directory or gitfile) anywhere, so each must be in the git class and pass the guard
    fn guard_gitlinks(
        &mut self,
        top: &Path,
        repo: Option<(&Path, &Path)>,
        depth: usize,
        budget: &mut usize,
    ) -> Result<(), GitError> {
        if depth > MODULES_DEPTH {
            return Err(exit_err(format!(
                "the submodules under {} nest too deep for proj to check",
                top.display()
            )));
        }
        for link in self.gitlinks(top, repo)? {
            let wt = top.join(link);
            let Some((dir, common)) = work_tree_git_dirs(&wt)? else {
                continue;
            };
            in_git_class(&dir)?;
            in_git_class(&common)?;
            git_dir_safe(&self.root, &common, 0, budget)?;
            if dir != common {
                git_dir_safe(&self.root, &dir, 0, budget)?;
            }
            self.guard_gitlinks(&wt, Some((&dir, &common)), depth + 1, budget)?;
        }
        Ok(())
    }

    // submodule paths from the index, relative to top; `repo` None is the repository proj runs in
    fn gitlinks(
        &mut self,
        top: &Path,
        repo: Option<(&Path, &Path)>,
    ) -> Result<Vec<PathBuf>, GitError> {
        let top_arg = top.to_string_lossy().into_owned();
        let args = ["ls-files", "-z", "--stage", "--full-name", "--", &top_arg];
        let mut c = match repo {
            None => self.base_cmd(Mode::Read, &args, &[]),
            Some((dir, common)) => {
                self.repo_cmd(top, Some((dir, common, top)), Mode::Read, &args, &[])
            }
        };
        let o = self.exec(Mode::Read, &mut c, None)?;
        if o.code != 0 {
            return Err(failure(&o, Mode::Read));
        }
        Ok(o.stdout
            .split(|&b| b == 0)
            .filter_map(|rec| {
                let tab = rec.iter().position(|&b| b == b'\t')?;
                rec.starts_with(b"160000 ")
                    .then(|| crate::sys::paths::from_bytes(&rec[tab + 1..]).map(PathBuf::from))
                    .flatten()
            })
            .collect())
    }

    fn local_filters(&mut self) -> Vec<String> {
        match self.probe(&["config", "--list", "-z", "--show-scope", "--includes"]) {
            Ok(o) => repo_filters(&o.stdout),
            Err(_) => Vec::new(),
        }
    }

    fn exec(
        &self,
        mode: Mode,
        cmd: &mut Command,
        stdin: Option<Vec<u8>>,
    ) -> Result<Output, GitError> {
        self.cancel.store(false, Ordering::Relaxed);
        let limit = (mode == Mode::Read).then_some(exec::READ_TIMEOUT);
        exec::run(cmd, stdin, limit, &self.cancel)
    }

    fn ok(
        &mut self,
        mode: Mode,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> Result<Output, GitError> {
        let mut c = self.cmd(mode, args)?;
        let o = self.exec(mode, &mut c, stdin)?;
        if o.code == 0 {
            Ok(o)
        } else {
            Err(failure(&o, mode))
        }
    }

    fn done(
        &mut self,
        op: &'static str,
        mode: Mode,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> Result<GitResp, GitError> {
        let o = self.ok(mode, args, stdin)?;
        Ok(GitResp::Done {
            op,
            out: o.combined(),
        })
    }

    fn git_dir(&mut self) -> Option<PathBuf> {
        self.config_dirs().map(|(_, dir)| dir)
    }

    fn repo_op(&mut self) -> Option<RepoOp> {
        let dir = self.git_dir()?;
        let has = |n: &str| dir.join(n).exists();
        if has("rebase-merge") || has("rebase-apply") {
            Some(RepoOp::Rebase)
        } else if has("MERGE_HEAD") {
            Some(RepoOp::Merge)
        } else if has("CHERRY_PICK_HEAD") {
            Some(RepoOp::CherryPick)
        } else if has("REVERT_HEAD") {
            Some(RepoOp::Revert)
        } else if has("BISECT_LOG") {
            Some(RepoOp::Bisect)
        } else {
            None
        }
    }

    fn status(&mut self) -> Result<Status, GitError> {
        let args = [
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=normal",
        ];
        let mut c = self.cmd(Mode::Read, &args)?;
        c.env("LC_ALL", "C");
        let o = self.exec(Mode::Read, &mut c, None)?;
        if o.code != 0 {
            return Err(failure(&o, Mode::Read));
        }
        let mut st = status::parse(&o.stdout);
        st.op = self.repo_op();
        st.counts = LineCounts {
            staged: self.numstat(true),
            unstaged: self.numstat(false),
        };
        st.fetched = self.last_fetch();
        Ok(st)
    }

    // line counts are a nicety: a failure leaves them empty instead of failing the status
    fn numstat(&mut self, cached: bool) -> BTreeMap<String, (u32, u32)> {
        let mut args = vec!["diff", "--numstat", "-z"];
        if cached {
            args.push("--cached");
        }
        self.ok(Mode::Read, &args, None)
            .map(|o| status::parse_numstat(&o.stdout))
            .unwrap_or_default()
    }

    // the time of FETCH_HEAD, which every fetch and pull rewrites
    fn last_fetch(&mut self) -> Option<i64> {
        let (common, dir) = self.config_dirs()?;
        [dir.join("FETCH_HEAD"), common.join("FETCH_HEAD")]
            .iter()
            .find_map(|p| {
                let t = std::fs::metadata(p).ok()?.modified().ok()?;
                let secs = t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                i64::try_from(secs).ok()
            })
    }

    fn diff(&mut self, path: &str, staged: bool, untracked: bool) -> Result<FileDiff, GitError> {
        if untracked && path.ends_with('/') {
            return Ok(FileDiff {
                path: path.to_owned(),
                untracked: true,
                note: Some("untracked directory".to_owned()),
                ..FileDiff::default()
            });
        }
        let o = if untracked {
            let args = [
                "diff",
                "--no-index",
                "--no-color",
                "--no-ext-diff",
                "-U3",
                "--",
                "/dev/null",
                path,
            ];
            let mut c = self.cmd(Mode::Read, &args)?;
            let o = self.exec(Mode::Read, &mut c, None)?;
            // exit 1 only says the sides differ
            if o.code > 1 {
                return Err(failure(&o, Mode::Read));
            }
            o
        } else {
            let mut args = vec!["diff", "--no-color", "--no-ext-diff", "-U3"];
            if staged {
                args.push("--cached");
            }
            args.extend(["--", path]);
            self.ok(Mode::Read, &args, None)?
        };
        let mut f = patch::parse(&o.out())
            .into_iter()
            .next()
            .unwrap_or_else(|| FileDiff {
                note: Some("no changes".to_owned()),
                ..FileDiff::default()
            });
        if f.path.is_empty() {
            f.path = path.to_owned();
        }
        f.staged = staged;
        f.untracked = untracked;
        Ok(f)
    }

    // a branch named like an option is refused; uses the full ref since --short yields heads/<b> when a tag <b> exists
    fn current_branch(&mut self) -> Result<Option<String>, GitError> {
        let o = match self.ok(Mode::Read, &["symbolic-ref", "-q", "HEAD"], None) {
            Ok(o) => o,
            Err(GitError::Exit { code: 1, text }) if text.trim().is_empty() => return Ok(None),
            Err(e) => return Err(e),
        };
        let full = o.out().trim().to_owned();
        if full.is_empty() {
            return Ok(None);
        }
        let b = full
            .strip_prefix("refs/heads/")
            .filter(|b| !b.is_empty())
            .ok_or_else(|| exit_err(format!("HEAD points at {full}, which is not a branch")))?;
        safe_name("branch", b)?;
        Ok(Some(b.to_owned()))
    }

    fn remote_names(&mut self) -> Result<Vec<String>, GitError> {
        let o = self.ok(Mode::Read, &["remote"], None)?;
        Ok(o.out()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    // origin, or else the first remote; a remote named like an option is refused, since repository config names it
    fn pick_remote(names: &[String]) -> Result<Option<String>, GitError> {
        let Some(name) = names.iter().find(|n| *n == "origin").or(names.first()) else {
            return Ok(None);
        };
        safe_name("remote", name)?;
        Ok(Some(name.clone()))
    }

    fn remote_name(&mut self) -> Result<Option<String>, GitError> {
        let names = self.remote_names()?;
        Self::pick_remote(&names)
    }

    // no url when git cannot list the remotes, as before; an unsafe remote name is still reported
    fn remote_url(&mut self) -> Result<Option<String>, GitError> {
        let names = self.remote_names().unwrap_or_default();
        let Some(name) = Self::pick_remote(&names)? else {
            return Ok(None);
        };
        let Ok(o) = self.ok(Mode::Read, &["remote", "get-url", EOO, &name], None) else {
            return Ok(None);
        };
        let url = o.out().trim().to_owned();
        Ok((!url.is_empty()).then_some(url))
    }

    fn need_remote(&mut self) -> Result<String, GitError> {
        self.remote_name()?
            .ok_or_else(|| exit_err("this repository has no remote"))
    }

    fn config_value(&mut self, key: &str) -> Result<Option<String>, GitError> {
        match self.ok(Mode::Read, &["config", "--get", key], None) {
            Ok(o) => {
                let v = o.out().trim_end_matches('\n').to_owned();
                Ok((!v.is_empty()).then_some(v))
            }
            Err(GitError::Exit { code: 1, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    // a remote that repository config names: it must be a configured remote, not a url or path, and safe to pass
    fn known_remote(&mut self, name: String) -> Result<String, GitError> {
        safe_name("remote", &name)?;
        if self.remote_names()?.contains(&name) {
            Ok(name)
        } else {
            Err(exit_err(format!("'{name}' is not a configured remote")))
        }
    }

    // where git would push branch: its push remote, the default push remote, its upstream's remote, else origin
    fn push_remote(&mut self, branch: &str) -> Result<String, GitError> {
        let keys = [
            format!("branch.{branch}.pushRemote"),
            "remote.pushDefault".to_owned(),
            format!("branch.{branch}.remote"),
        ];
        for key in keys {
            if let Some(r) = self.config_value(&key)? {
                return self.known_remote(r);
            }
        }
        self.need_remote()
    }

    // the remote and remote branch that branch tracks
    fn upstream_of(&mut self, branch: &str) -> Result<Option<(String, String)>, GitError> {
        let remote = self.config_value(&format!("branch.{branch}.remote"))?;
        let merge = self.config_value(&format!("branch.{branch}.merge"))?;
        let (Some(remote), Some(merge)) = (remote, merge) else {
            return Ok(None);
        };
        let remote = self.known_remote(remote)?;
        let name = merge.strip_prefix("refs/heads/").ok_or_else(|| {
            exit_err(format!(
                "the upstream of '{branch}' is {merge}, which is not a branch"
            ))
        })?;
        self.valid_ref(name)?;
        Ok(Some((remote, name.to_owned())))
    }

    // shared trees name refs on the command line, never from remote.<name>.push or .fetch, which others can write
    fn net_args(&mut self, req: &GitReq) -> Result<Vec<String>, GitError> {
        let shared = self.shared();
        let own = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        Ok(match req {
            GitReq::Push { set_upstream: true } => {
                let remote = self.need_remote()?;
                let branch = self
                    .current_branch()?
                    .ok_or_else(|| exit_err("HEAD is detached, there is no branch to push"))?;
                let spec = if shared {
                    format!("refs/heads/{branch}:refs/heads/{branch}")
                } else {
                    branch
                };
                own(&["push", "-u", EOO, &remote, &spec])
            }
            GitReq::Push { .. } if shared => {
                let branch = self
                    .current_branch()?
                    .ok_or_else(|| exit_err("HEAD is detached, there is no branch to push"))?;
                let remote = self.push_remote(&branch)?;
                own(&[
                    "push",
                    EOO,
                    &remote,
                    &format!("refs/heads/{branch}:refs/heads/{branch}"),
                ])
            }
            GitReq::Push { .. } => own(&["push"]),
            GitReq::Pull if shared => {
                let branch = self
                    .current_branch()?
                    .ok_or_else(|| exit_err("HEAD is detached, there is no branch to pull into"))?;
                let (remote, up) = self.upstream_of(&branch)?.ok_or_else(|| {
                    exit_err(format!(
                        "the branch '{branch}' has no upstream to pull from"
                    ))
                })?;
                own(&[
                    "pull",
                    "--refmap=",
                    EOO,
                    &remote,
                    &format!("+refs/heads/{up}:refs/remotes/{remote}/{up}"),
                ])
            }
            GitReq::Pull => own(&["pull"]),
            GitReq::Fetch if shared => {
                let tracked = match self.current_branch()? {
                    Some(b) => self.upstream_of(&b)?.map(|(r, _)| r),
                    None => None,
                };
                let remote = match tracked {
                    Some(r) => r,
                    None => self.need_remote()?,
                };
                let spec = format!("+refs/heads/*:refs/remotes/{remote}/*");
                own(&["fetch", "--prune", "--refmap=", EOO, &remote, &spec])
            }
            GitReq::Fetch => own(&["fetch", "--prune"]),
            other => {
                return Err(exit_err(format!(
                    "{} does not talk to a remote",
                    op_name(other)
                )));
            }
        })
    }

    // shared trees clear branch.<current>.mergeoptions, which merge and pull would read; needs EMPTY_ENV set to ""
    fn no_merge_options(&mut self) -> Result<Vec<String>, GitError> {
        if !self.shared() {
            return Ok(Vec::new());
        }
        Ok(self
            .current_branch()?
            .map(|b| vec![format!("--config-env=branch.{b}.mergeoptions={EMPTY_ENV}")])
            .unwrap_or_default())
    }

    // done for a command that may merge
    fn done_merging(
        &mut self,
        op: &'static str,
        mode: Mode,
        args: &[&str],
    ) -> Result<GitResp, GitError> {
        let extra = self.no_merge_options()?;
        let mut c = self.cmd_with(mode, args, &extra)?;
        c.env(EMPTY_ENV, "");
        let o = self.exec(mode, &mut c, None)?;
        if o.code != 0 {
            return Err(failure(&o, mode));
        }
        Ok(GitResp::Done {
            op,
            out: o.combined(),
        })
    }

    fn net(&mut self, req: &GitReq) -> Result<GitResp, GitError> {
        let args = self.net_args(req)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let op = op_name(req);
        if *req == GitReq::Pull {
            self.done_merging(op, Mode::Net, &args)
        } else {
            self.done(op, Mode::Net, &args, None)
        }
    }

    fn valid_ref(&mut self, name: &str) -> Result<(), GitError> {
        if name.is_empty() || name.starts_with('-') {
            return Err(exit_err(format!("invalid branch name '{name}'")));
        }
        self.ok(Mode::Read, &["check-ref-format", "--branch", name], None)
            .map(|_| ())
            .map_err(|_| exit_err(format!("invalid branch name '{name}'")))
    }

    fn safe_rev(rev: &str) -> Result<(), GitError> {
        if rev.is_empty() || rev.starts_with('-') {
            return Err(exit_err(format!("invalid revision '{rev}'")));
        }
        Ok(())
    }

    fn paths_call(
        &mut self,
        op: &'static str,
        head: &[&str],
        paths: &[String],
    ) -> Result<GitResp, GitError> {
        let mut out = String::new();
        for chunk in paths.chunks(PATHS_PER_CALL) {
            let mut args: Vec<&str> = head.to_vec();
            args.push("--");
            args.extend(chunk.iter().map(String::as_str));
            out = self.ok(Mode::Write, &args, None)?.combined();
        }
        Ok(GitResp::Done { op, out })
    }

    fn unstage(&mut self, paths: &[String]) -> Result<GitResp, GitError> {
        for chunk in paths.chunks(PATHS_PER_CALL) {
            let mut args = vec!["restore", "--staged", "--"];
            args.extend(chunk.iter().map(String::as_str));
            if let Err(first) = self.ok(Mode::Write, &args, None) {
                // no commit yet, or git older than 2.23
                let mut alt = vec!["reset", "-q", "--"];
                alt.extend(chunk.iter().map(String::as_str));
                if self.ok(Mode::Write, &alt, None).is_err() {
                    return Err(first);
                }
            }
        }
        Ok(GitResp::Done {
            op: "unstage",
            out: String::new(),
        })
    }

    fn commit(&mut self, message: &str, amend: bool, signoff: bool) -> Result<GitResp, GitError> {
        let mut args = vec!["commit"];
        if amend {
            args.push("--amend");
        }
        if signoff {
            args.push("--signoff");
        }
        let reuse = amend && message.trim().is_empty();
        if reuse {
            args.push("--no-edit");
        } else if message.trim().is_empty() {
            return Err(exit_err("the commit message is empty"));
        } else {
            args.extend(["-F", "-"]);
        }
        let stdin = (!reuse).then(|| message.as_bytes().to_vec());
        self.done("commit", Mode::Write, &args, stdin)
    }

    fn log(&mut self, skip: usize, limit: usize) -> Result<GitResp, GitError> {
        let skip_arg = format!("--skip={skip}");
        let n_arg = format!("-n{limit}");
        let args = [
            "log",
            "--graph",
            "--color=never",
            "--date-order",
            skip_arg.as_str(),
            n_arg.as_str(),
            log::LOG_FORMAT,
        ];
        match self.ok(Mode::Read, &args, None) {
            Ok(o) => {
                let rows = log::parse_log(&o.out());
                let commits = rows.iter().filter(|r| r.is_commit()).count();
                Ok(GitResp::Log(rows, commits >= limit))
            }
            Err(GitError::Exit { text, .. }) if text.contains("does not have any commits") => {
                Ok(GitResp::Log(Vec::new(), false))
            }
            Err(e) => Err(e),
        }
    }

    fn show_files(&mut self, args: &[&str]) -> Result<GitResp, GitError> {
        let o = self.ok(Mode::Read, args, None)?;
        Ok(GitResp::Show(patch::parse(&o.out())))
    }

    fn checkout_pr(&mut self, number: u64, branch: &str) -> Result<GitResp, GitError> {
        self.valid_ref(branch)?;
        let remote = self.need_remote()?;
        let pr = format!("pull/{number}/head");
        // in a shared tree remote.<name>.fetch, which others can write, never maps the fetched refs
        let refmap: &[&str] = if self.shared() { &["--refmap="] } else { &[] };
        if self.current_branch()?.as_deref() == Some(branch) {
            let args = [
                &["pull", "--ff-only"][..],
                refmap,
                &[EOO, remote.as_str(), pr.as_str()],
            ]
            .concat();
            return self.done_merging("checkout-pr", Mode::Net, &args);
        }
        // no force: an existing local branch that has moved on is reported, never overwritten
        let spec = format!("{pr}:{branch}");
        let args = [
            &["fetch"][..],
            refmap,
            &[EOO, remote.as_str(), spec.as_str()],
        ]
        .concat();
        match self.ok(Mode::Net, &args, None) {
            Ok(_) => {}
            Err(GitError::Exit { text, .. })
                if text.contains("non-fast-forward") || text.contains("[rejected]") =>
            {
                return Err(exit_err(format!(
                    "the local branch '{branch}' has commits that are not in pull request #{number}; \
                     rename or delete it to check out the pull request"
                )));
            }
            Err(e) => return Err(e),
        }
        self.done("checkout-pr", Mode::Write, &["switch", EOO, branch], None)
    }

    fn apply_suggestion(
        &mut self,
        path: &str,
        start: u32,
        end: u32,
        lines: &[String],
        expect: &[String],
    ) -> Result<GitResp, GitError> {
        suggest::check_path(path).map_err(exit_err)?;
        let text = std::fs::read_to_string(self.root.join(path))
            .map_err(|e| exit_err(format!("cannot read {path}: {e}")))?;
        let patch =
            suggest::build_patch(path, &text, start, end, lines, expect).map_err(exit_err)?;
        self.done(
            "suggestion",
            Mode::Write,
            &["apply", "--recount", "--whitespace=nowarn", "-"],
            Some(patch.into_bytes()),
        )
    }

    fn dispatch(&mut self, req: GitReq) -> Result<GitResp, GitError> {
        match req {
            GitReq::Status => self.status().map(GitResp::Status),
            GitReq::Diff {
                path,
                staged,
                untracked,
            } => self.diff(&path, staged, untracked).map(GitResp::Diff),
            GitReq::Stage { paths } => self.paths_call("stage", &["add"], &paths),
            GitReq::Unstage { paths } => self.unstage(&paths),
            GitReq::Discard { paths, untracked } if untracked => {
                self.paths_call("discard", &["clean", "-f", "-d"], &paths)
            }
            GitReq::Discard { paths, .. } => self.paths_call("discard", &["restore"], &paths),
            GitReq::ApplyPatch {
                patch,
                cached,
                reverse,
            } => {
                let mut args = vec!["apply", "--recount", "--whitespace=nowarn"];
                if cached {
                    args.push("--cached");
                }
                if reverse {
                    args.push("--reverse");
                }
                args.push("-");
                self.done("apply", Mode::Write, &args, Some(patch.into_bytes()))
            }
            GitReq::ApplySuggestion {
                path,
                start,
                end,
                lines,
                expect,
            } => self.apply_suggestion(&path, start, end, &lines, &expect),
            GitReq::Commit {
                message,
                amend,
                signoff,
            } => self.commit(&message, amend, signoff),
            GitReq::Branches => {
                let args = [
                    "for-each-ref",
                    log::REF_FORMAT,
                    "refs/heads",
                    "refs/remotes",
                ];
                let o = self.ok(Mode::Read, &args, None)?;
                Ok(GitResp::Branches(log::parse_refs(&o.out())))
            }
            GitReq::Switch { name } => {
                self.valid_ref(&name)?;
                self.done("switch", Mode::Write, &["switch", EOO, &name], None)
            }
            GitReq::CreateBranch { name, from } => {
                self.valid_ref(&name)?;
                let mut args = vec!["switch", "-c", name.as_str()];
                if let Some(f) = from.as_deref() {
                    Self::safe_rev(f)?;
                    args.extend([EOO, f]);
                }
                self.done("branch", Mode::Write, &args, None)
            }
            GitReq::DeleteBranch { name, force } => {
                Self::safe_rev(&name)?;
                let flag = if force { "-D" } else { "-d" };
                self.done(
                    "delete-branch",
                    Mode::Write,
                    &["branch", flag, EOO, &name],
                    None,
                )
            }
            GitReq::RenameBranch { from, to } => {
                Self::safe_rev(&from)?;
                self.valid_ref(&to)?;
                self.done(
                    "rename-branch",
                    Mode::Write,
                    &["branch", "-m", EOO, &from, &to],
                    None,
                )
            }
            GitReq::SetUpstream { branch, upstream } => {
                Self::safe_rev(&branch)?;
                match upstream.as_deref() {
                    Some(u) => {
                        Self::safe_rev(u)?;
                        let flag = format!("--set-upstream-to={u}");
                        self.done(
                            "upstream",
                            Mode::Write,
                            &["branch", &flag, EOO, &branch],
                            None,
                        )
                    }
                    None => self.done(
                        "upstream",
                        Mode::Write,
                        &["branch", "--unset-upstream", EOO, &branch],
                        None,
                    ),
                }
            }
            GitReq::MergeBranch { name } => {
                Self::safe_rev(&name)?;
                self.done_merging(
                    "merge-branch",
                    Mode::Write,
                    &["merge", "--no-edit", EOO, &name],
                )
            }
            GitReq::Rebase { onto } => {
                Self::safe_rev(&onto)?;
                self.done("rebase", Mode::Write, &["rebase", EOO, &onto], None)
            }
            GitReq::Log { skip, limit } => self.log(skip, limit),
            GitReq::Show { rev } => {
                Self::safe_rev(&rev)?;
                let args = [
                    "show",
                    "--no-color",
                    "--no-ext-diff",
                    "-U3",
                    "--format=commit %H%nAuthor: %an <%ae>%nDate:   %ad%n%n%B",
                    "--date=format:%Y-%m-%d %H:%M",
                    EOO,
                    rev.as_str(),
                ];
                self.show_files(&args)
            }
            GitReq::StashList => {
                let o = self.ok(Mode::Read, &["stash", "list", log::STASH_FORMAT], None)?;
                Ok(GitResp::Stashes(log::parse_stashes(&o.out())))
            }
            GitReq::StashPush {
                message,
                include_untracked,
            } => {
                let mut args = vec!["stash", "push"];
                if include_untracked {
                    args.push("-u");
                }
                if let Some(m) = message.as_deref().filter(|m| !m.trim().is_empty()) {
                    args.extend(["-m", m]);
                }
                self.done("stash", Mode::Write, &args, None)
            }
            GitReq::StashApply { index, pop } => {
                let name = format!("stash@{{{index}}}");
                let verb = if pop { "pop" } else { "apply" };
                let op = if pop { "stash-pop" } else { "stash-apply" };
                self.done(op, Mode::Write, &["stash", verb, EOO, &name], None)
            }
            GitReq::StashDrop { index } => {
                let name = format!("stash@{{{index}}}");
                self.done(
                    "stash-drop",
                    Mode::Write,
                    &["stash", "drop", EOO, &name],
                    None,
                )
            }
            GitReq::StashShow { index } => {
                let name = format!("stash@{{{index}}}");
                self.show_files(&[
                    "stash",
                    "show",
                    "-p",
                    "--no-color",
                    "--no-ext-diff",
                    "-U3",
                    EOO,
                    &name,
                ])
            }
            GitReq::Pull | GitReq::Push { .. } | GitReq::Fetch => self.net(&req),
            GitReq::CheckoutPr { number, branch } => self.checkout_pr(number, &branch),
            GitReq::Remote => self.remote_url().map(GitResp::Remote),
            GitReq::Cancel => {
                self.cancel.store(true, Ordering::Relaxed);
                Ok(GitResp::Done {
                    op: "cancel",
                    out: String::new(),
                })
            }
        }
    }

    pub fn handle(&mut self, req: GitReq) -> GitResp {
        let op = op_name(&req);
        self.guarded = None;
        self.neutral = None;
        self.git_dir = None;
        self.common_dir = None;
        self.top = None;
        match self.dispatch(req) {
            Ok(r) => r,
            Err(e) => fail(op, e),
        }
    }
}

// requests of these kinds are replaced by a newer one while they wait
fn replaceable(r: &GitReq) -> bool {
    matches!(
        r,
        GitReq::Status
            | GitReq::Diff { .. }
            | GitReq::Branches
            | GitReq::StashList
            | GitReq::Show { .. }
            | GitReq::StashShow { .. }
            | GitReq::Remote
    )
}

#[derive(Default)]
struct QState {
    items: VecDeque<(u64, GitReq)>,
    closed: bool,
}

#[derive(Default)]
struct Queue {
    st: Mutex<QState>,
    cv: Condvar,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QState> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // false when the queue is full of requests that must not be dropped
    fn push(&self, generation: u64, req: GitReq) -> bool {
        let mut g = self.lock();
        if replaceable(&req) {
            let d = std::mem::discriminant(&req);
            g.items.retain(|(_, q)| std::mem::discriminant(q) != d);
        }
        if g.items.len() >= QUEUE_MAX {
            match g.items.iter().position(|(_, q)| replaceable(q)) {
                Some(i) => {
                    g.items.remove(i);
                }
                None => return false,
            }
        }
        g.items.push_back((generation, req));
        self.cv.notify_one();
        true
    }

    fn pop(&self) -> Option<(u64, GitReq)> {
        let mut g = self.lock();
        loop {
            if let Some(i) = g.items.pop_front() {
                return Some(i);
            }
            if g.closed {
                return None;
            }
            g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }
}

// one serial git thread per repository; results go to the app as `Data::Git(generation, resp)`
pub struct Worker {
    queue: Arc<Queue>,
    cancel: Arc<AtomicBool>,
    out: Sender<Data>,
}

impl Worker {
    pub fn spawn(root: PathBuf, out: Sender<Data>) -> io::Result<Self> {
        let queue = Arc::new(Queue::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let (q, c, tx) = (queue.clone(), cancel.clone(), out.clone());
        thread::Builder::new()
            .name("proj-git".into())
            .spawn(move || {
                let mut git = Git::with_cancel(root, c);
                while let Some((generation, req)) = q.pop() {
                    let resp = git.handle(req);
                    if tx.send(Data::Git(generation, resp)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { queue, cancel, out })
    }

    pub fn send(&self, generation: u64, req: GitReq) {
        if req == GitReq::Cancel {
            self.cancel.store(true, Ordering::Relaxed);
            return;
        }
        let op = op_name(&req);
        if !self.queue.push(generation, req) {
            let err = GitError::Spawn("too many git operations are waiting".to_owned());
            let _ = self
                .out
                .try_send(Data::Git(generation, GitResp::Failed { op, err }));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.queue.close();
    }
}

#[cfg(test)]
mod tests {
    use super::patch::Dir;
    use super::*;
    use std::{collections::BTreeSet, fs, path::Path, sync::atomic::AtomicU32, time::Duration};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("proj-git-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn have_git() -> bool {
        let ok = Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("git is not installed: test skipped");
        }
        ok
    }

    fn g(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn init(dir: &Path) {
        g(dir, &["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "Tester"),
            ("user.email", "t@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
            ("core.hooksPath", ".git/hooks"),
        ] {
            g(dir, &["config", k, v]);
        }
    }

    fn write(dir: &Path, name: &str, text: &str) {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn commit_all(dir: &Path, msg: &str) {
        g(dir, &["add", "-A"]);
        g(dir, &["commit", "-q", "-m", msg]);
    }

    fn repo(tag: &str) -> (Tmp, Git) {
        let t = Tmp::new(tag);
        init(&t.0);
        let git = Git::new(t.0.clone());
        (t, git)
    }

    fn status(git: &mut Git) -> Status {
        match git.handle(GitReq::Status) {
            GitResp::Status(s) => s,
            other => panic!("{other:?}"),
        }
    }

    fn diff(git: &mut Git, path: &str, staged: bool, untracked: bool) -> FileDiff {
        match git.handle(GitReq::Diff {
            path: path.into(),
            staged,
            untracked,
        }) {
            GitResp::Diff(d) => d,
            other => panic!("{other:?}"),
        }
    }

    fn done(r: GitResp) -> String {
        match r {
            GitResp::Done { out, .. } => out,
            other => panic!("{other:?}"),
        }
    }

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    // a program that leaves a mark when git runs it
    fn marker_program(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
        let mark = dir.join(format!("{name}.ran"));
        let prog = dir.join(name);
        fs::write(
            &prog,
            format!("#!/bin/sh\ntouch '{}'\ncat\n", mark.display()),
        )
        .unwrap();
        crate::sys::chmod(&prog, 0o755).unwrap();
        (prog, mark)
    }

    #[cfg(unix)]
    #[test]
    fn reads_run_no_filter_or_signature_program_the_repository_names() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("planted-filter");
        let bin = Tmp::new("planted-bin");
        write(&t.0, "f.txt", "hello\n");
        commit_all(&t.0, "one");
        let (clean, clean_ran) = marker_program(&bin.0, "clean");
        let (gpg, gpg_ran) = marker_program(&bin.0, "gpg");
        let clean = clean.display().to_string();
        let gpg = gpg.display().to_string();
        for (k, v) in [
            ("filter.evil.clean", clean.as_str()),
            ("filter.evil.smudge", clean.as_str()),
            ("filter.evil.required", "true"),
            ("gpg.program", gpg.as_str()),
            ("log.showSignature", "true"),
        ] {
            g(&t.0, &["config", k, v]);
        }
        write(&t.0, ".gitattributes", "* filter=evil\n");
        let tree = g(&t.0, &["rev-parse", "HEAD^{tree}"]);
        let head = g(&t.0, &["rev-parse", "HEAD"]);
        let signed = format!(
            "tree {}\nparent {}\nauthor T <t@example.com> 1700000000 +0000\n\
             committer T <t@example.com> 1700000000 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n \
             iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n\nsigned\n",
            tree.trim(),
            head.trim()
        );
        let mut hash = Command::new("git")
            .arg("-C")
            .arg(&t.0)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut hash.stdin.take().unwrap(), signed.as_bytes()).unwrap();
        let sha = String::from_utf8(hash.wait_with_output().unwrap().stdout).unwrap();
        g(&t.0, &["update-ref", "refs/heads/main", sha.trim()]);
        write(&t.0, "f.txt", "hello\nworld\n");

        // the plain git cli runs both, so the planted config is live
        g(&t.0, &["diff"]);
        g(&t.0, &["log", "-1"]);
        assert!(clean_ran.exists() && gpg_ran.exists());
        fs::remove_file(&clean_ran).unwrap();
        fs::remove_file(&gpg_ran).unwrap();

        let d = diff(&mut git, "f.txt", false, false);
        assert!(!d.hunks.is_empty(), "{d:?}");
        assert!(!status(&mut git).unstaged.is_empty());
        assert!(
            matches!(git.handle(GitReq::Log { skip: 0, limit: 5 }), GitResp::Log(rows, _) if !rows.is_empty())
        );
        assert!(matches!(
            git.handle(GitReq::Show { rev: "HEAD".into() }),
            GitResp::Show(_)
        ));
        assert!(!clean_ran.exists(), "a clean filter ran");
        assert!(!gpg_ran.exists(), "gpg.program ran");
    }

    #[test]
    fn a_shared_tree_with_unsafe_config_runs_no_git() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("shared");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        // what git init and a clone write passes the guard; the test helper's own hook and signing keys do not
        for k in ["core.hooksPath", "commit.gpgsign"] {
            g(&t.0, &["config", "--unset", k]);
        }
        git.shared = Some(true);
        assert!(status(&mut git).unstaged.is_empty());
        let bin = Tmp::new("shared-bin");
        let (mon, mon_ran) = marker_program(&bin.0, "fsmonitor");
        let mon = mon.display().to_string();
        for (k, v) in [("core.fsmonitor", mon.as_str()), ("alias.st", "!true")] {
            g(&t.0, &["config", k, v]);
            for req in [
                GitReq::Status,
                GitReq::Stage {
                    paths: vec!["a.txt".into()],
                },
            ] {
                match git.handle(req) {
                    GitResp::Failed { err, .. } => {
                        assert!(err.to_string().contains("will not run git here"), "{err}");
                    }
                    other => panic!("{k}: {other:?}"),
                }
            }
            g(&t.0, &["config", "--unset", k]);
        }
        assert!(!mon_ran.exists());
        assert!(status(&mut git).unstaged.is_empty());
        // a tree nobody else writes keeps the user's own config
        git.shared = Some(false);
        g(&t.0, &["config", "alias.st", "!true"]);
        assert!(status(&mut git).unstaged.is_empty());
    }

    #[test]
    fn filter_names_come_from_repository_scopes_only() {
        let listing = b"global\0filter.lfs.clean\ngit-lfs clean\0local\0filter.evil.clean\nx\0\
            local\0filter.evil.smudge\nx\0worktree\0filter.a.b.process\ny\0local\0core.bare\nfalse\0\
            local\0filter.bare\0";
        assert_eq!(
            repo_filters(listing),
            vec!["evil".to_owned(), "a.b".to_owned()]
        );
        assert_eq!(
            neutral_filter("a.b").unwrap(),
            [
                "-c",
                "filter.a.b.clean=",
                "-c",
                "filter.a.b.smudge=",
                "-c",
                "filter.a.b.process=",
                "-c",
                "filter.a.b.required=false"
            ]
        );
        assert!(neutral_filter("x=y").is_err());
    }

    #[test]
    fn status_reports_staged_unstaged_and_untracked() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("status");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        write(&t.0, "a.txt", "2\n");
        write(&t.0, "b.txt", "new\n");
        g(&t.0, &["add", "b.txt"]);
        write(&t.0, "c.txt", "loose\n");
        let st = status(&mut git);
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.staged.len(), 1);
        assert_eq!(
            (st.staged[0].path.as_str(), st.staged[0].code),
            ("b.txt", 'A')
        );
        assert_eq!(
            (st.unstaged[0].path.as_str(), st.unstaged[0].code),
            ("a.txt", 'M')
        );
        assert_eq!(st.untracked, vec!["c.txt"]);
        assert_eq!(st.upstream, None);
        assert_eq!(st.op, None);
        assert_eq!(st.dirty(), 3);
    }

    #[test]
    fn a_directory_that_is_not_a_repository_answers_not_a_repo() {
        if !have_git() {
            return;
        }
        let t = Tmp::new("norepo");
        let mut git = Git::new(t.0.clone());
        assert_eq!(git.handle(GitReq::Status), GitResp::NotRepo);
    }

    #[cfg(unix)]
    #[test]
    fn stage_and_unstage_files_including_before_the_first_commit() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("stage");
        write(&t.0, "my file.txt", "x\n");
        write(&t.0, "*.txt", "glob\n");
        done(git.handle(GitReq::Stage {
            paths: vec!["my file.txt".into()],
        }));
        assert_eq!(
            g(&t.0, &["diff", "--cached", "--name-only"]).trim(),
            "my file.txt"
        );
        done(git.handle(GitReq::Unstage {
            paths: vec!["my file.txt".into()],
        }));
        assert_eq!(g(&t.0, &["diff", "--cached", "--name-only"]).trim(), "");
        // a literal pathspec must not expand
        done(git.handle(GitReq::Stage {
            paths: vec!["*.txt".into()],
        }));
        assert_eq!(
            g(&t.0, &["diff", "--cached", "--name-only"]).trim(),
            "*.txt"
        );
    }

    #[test]
    fn staging_one_hunk_of_two_leaves_the_other_unstaged() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("hunk");
        let base = numbered(40);
        write(&t.0, "f.txt", &base);
        commit_all(&t.0, "init");
        write(
            &t.0,
            "f.txt",
            &base
                .replace("line 2\n", "two\n")
                .replace("line 38\n", "thirty-eight\n"),
        );
        let d = diff(&mut git, "f.txt", false, false);
        assert_eq!(d.hunks.len(), 2);
        let p = patch::build_hunk(&d, 0, Dir::Forward).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: p,
            cached: true,
            reverse: false,
        }));
        let staged = g(&t.0, &["diff", "--cached"]);
        assert!(
            staged.contains("+two") && !staged.contains("thirty-eight"),
            "{staged}"
        );
        let rest = g(&t.0, &["diff"]);
        assert!(
            rest.contains("+thirty-eight") && !rest.contains("+two"),
            "{rest}"
        );
        let sd = diff(&mut git, "f.txt", true, false);
        assert!(sd.staged);
        let un = patch::build_hunk(&sd, 0, Dir::Reverse).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: un,
            cached: true,
            reverse: true,
        }));
        assert_eq!(g(&t.0, &["diff", "--cached"]).trim(), "");
    }

    #[test]
    fn staging_selected_lines_of_a_mixed_hunk() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("lines");
        write(&t.0, "f.txt", "k1\nd1\nd2\nk2\n");
        commit_all(&t.0, "init");
        write(&t.0, "f.txt", "k1\na1\na2\nk2\n");
        let d = diff(&mut git, "f.txt", false, false);
        let sel: BTreeSet<usize> = [1, 3].into();
        let p = patch::build(&d, 0, Some(&sel), Dir::Forward).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: p,
            cached: true,
            reverse: false,
        }));
        assert_eq!(g(&t.0, &["show", ":f.txt"]), "k1\nd2\na1\nk2\n");
        assert_eq!(
            fs::read_to_string(t.0.join("f.txt")).unwrap(),
            "k1\na1\na2\nk2\n"
        );
        let sd = diff(&mut git, "f.txt", true, false);
        let sel: BTreeSet<usize> = sd.hunks[0]
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.text == "a1")
            .map(|(i, _)| i)
            .collect();
        let un = patch::build(&sd, 0, Some(&sel), Dir::Reverse).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: un,
            cached: true,
            reverse: true,
        }));
        assert_eq!(g(&t.0, &["show", ":f.txt"]), "k1\nd2\nk2\n");
    }

    #[test]
    fn discarding_a_hunk_restores_only_that_hunk() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("discard");
        let base = numbered(40);
        write(&t.0, "f.txt", &base);
        commit_all(&t.0, "init");
        write(
            &t.0,
            "f.txt",
            &base
                .replace("line 2\n", "two\n")
                .replace("line 38\n", "thirty-eight\n"),
        );
        let d = diff(&mut git, "f.txt", false, false);
        let p = patch::build_hunk(&d, 0, Dir::Reverse).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: p,
            cached: false,
            reverse: true,
        }));
        let now = fs::read_to_string(t.0.join("f.txt")).unwrap();
        assert!(
            now.contains("line 2\n") && now.contains("thirty-eight\n"),
            "{now}"
        );
    }

    #[test]
    fn crlf_files_without_a_final_newline_stage_cleanly() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("crlf");
        fs::write(t.0.join("w.txt"), b"a\r\nb").unwrap();
        commit_all(&t.0, "init");
        fs::write(t.0.join("w.txt"), b"a\r\nc").unwrap();
        let d = diff(&mut git, "w.txt", false, false);
        let p = patch::build_hunk(&d, 0, Dir::Forward).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: p,
            cached: true,
            reverse: false,
        }));
        assert_eq!(g(&t.0, &["diff"]).trim(), "");
        assert_eq!(g(&t.0, &["show", ":w.txt"]), "a\r\nc");
    }

    #[test]
    fn an_untracked_file_diffs_as_all_additions_and_stages_by_patch() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("untracked");
        write(&t.0, "seed.txt", "s\n");
        commit_all(&t.0, "init");
        write(&t.0, "n.txt", "one\ntwo\n");
        let d = diff(&mut git, "n.txt", false, true);
        assert!(d.untracked && d.is_new_file());
        assert_eq!((d.added, d.removed), (2, 0));
        let p = patch::build_hunk(&d, 0, Dir::Forward).unwrap();
        done(git.handle(GitReq::ApplyPatch {
            patch: p,
            cached: true,
            reverse: false,
        }));
        assert_eq!(g(&t.0, &["show", ":n.txt"]), "one\ntwo\n");
        let dir = t.0.join("sub");
        fs::create_dir_all(&dir).unwrap();
        write(&dir, "x.txt", "x\n");
        let dd = diff(&mut git, "sub/", false, true);
        assert_eq!(dd.note.as_deref(), Some("untracked directory"));
    }

    #[test]
    fn commit_uses_the_message_from_stdin_and_amend_rewrites_it() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("commit");
        write(&t.0, "a.txt", "1\n");
        g(&t.0, &["add", "a.txt"]);
        done(git.handle(GitReq::Commit {
            message: "subject\n\nbody line\n".into(),
            amend: false,
            signoff: true,
        }));
        let msg = g(&t.0, &["log", "-1", "--format=%B"]);
        assert!(
            msg.starts_with("subject\n\nbody line\n") && msg.contains("Signed-off-by: Tester"),
            "{msg}"
        );
        done(git.handle(GitReq::Commit {
            message: "better".into(),
            amend: true,
            signoff: false,
        }));
        assert_eq!(g(&t.0, &["log", "-1", "--format=%s"]).trim(), "better");
        assert_eq!(g(&t.0, &["rev-list", "--count", "HEAD"]).trim(), "1");
        done(git.handle(GitReq::Commit {
            message: String::new(),
            amend: true,
            signoff: false,
        }));
        assert_eq!(g(&t.0, &["log", "-1", "--format=%s"]).trim(), "better");
        match git.handle(GitReq::Commit {
            message: "  ".into(),
            amend: false,
            signoff: false,
        }) {
            GitResp::Failed { op: "commit", .. } => {}
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_pre_commit_hook_is_reported_and_nothing_is_committed() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("hook");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        let before = g(&t.0, &["rev-parse", "HEAD"]);
        let hook = t.0.join(".git/hooks/pre-commit");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\necho hook says no >&2\nexit 1\n").unwrap();
        crate::sys::chmod(&hook, 0o755).unwrap();
        write(&t.0, "a.txt", "2\n");
        g(&t.0, &["add", "a.txt"]);
        match git.handle(GitReq::Commit {
            message: "x".into(),
            amend: false,
            signoff: false,
        }) {
            GitResp::Failed {
                op: "commit",
                err: GitError::Exit { text, .. },
            } => assert!(text.contains("hook says no"), "{text}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(g(&t.0, &["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn an_index_lock_is_reported_and_left_alone_while_reads_still_work() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("lock");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        write(&t.0, "a.txt", "2\n");
        let lock = t.0.join(".git/index.lock");
        fs::write(&lock, "").unwrap();
        match git.handle(GitReq::Stage {
            paths: vec!["a.txt".into()],
        }) {
            GitResp::Failed {
                op: "stage",
                err: GitError::Locked(_),
            } => {}
            other => panic!("{other:?}"),
        }
        assert!(lock.exists());
        assert_eq!(status(&mut git).unstaged.len(), 1);
        assert!(lock.exists());
    }

    #[test]
    fn branches_create_switch_and_delete() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("branch");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        done(git.handle(GitReq::CreateBranch {
            name: "feat".into(),
            from: None,
        }));
        write(&t.0, "b.txt", "2\n");
        commit_all(&t.0, "on feat");
        done(git.handle(GitReq::Switch {
            name: "main".into(),
        }));
        let GitResp::Branches(bs) = git.handle(GitReq::Branches) else {
            panic!("no branches")
        };
        assert_eq!(
            bs.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            vec!["main", "feat"]
        );
        assert!(bs[0].current && !bs[1].current);
        match git.handle(GitReq::DeleteBranch {
            name: "feat".into(),
            force: false,
        }) {
            GitResp::Failed {
                err: GitError::Exit { text, .. },
                ..
            } => assert!(text.contains("not fully merged"), "{text}"),
            other => panic!("{other:?}"),
        }
        done(git.handle(GitReq::DeleteBranch {
            name: "feat".into(),
            force: true,
        }));
        done(git.handle(GitReq::CreateBranch {
            name: "from-main".into(),
            from: Some("main".into()),
        }));
        for bad in ["-x", "", "a b", "x..y"] {
            assert!(
                matches!(
                    git.handle(GitReq::CreateBranch {
                        name: bad.into(),
                        from: None
                    }),
                    GitResp::Failed { .. }
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn branches_carry_the_tip_subject_and_rename_keeps_the_commits() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("rename");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "first commit");
        g(&t.0, &["switch", "-q", "-c", "old"]);
        write(&t.0, "b.txt", "2\n");
        commit_all(&t.0, "work on old");
        let tip = g(&t.0, &["rev-parse", "old"]);
        g(&t.0, &["switch", "-q", "main"]);
        let GitResp::Branches(bs) = git.handle(GitReq::Branches) else {
            panic!("no branches")
        };
        let subjects: Vec<(&str, &str)> = bs
            .iter()
            .map(|b| (b.name.as_str(), b.subject.as_str()))
            .collect();
        assert_eq!(
            subjects,
            vec![("main", "first commit"), ("old", "work on old")]
        );
        done(git.handle(GitReq::RenameBranch {
            from: "old".into(),
            to: "new".into(),
        }));
        assert_eq!(g(&t.0, &["rev-parse", "new"]), tip);
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&t.0)
                .args(["rev-parse", "--verify", "-q", "old"])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        );
        for bad in ["-x", "a b", "x..y"] {
            assert!(
                matches!(
                    git.handle(GitReq::RenameBranch {
                        from: "new".into(),
                        to: bad.into()
                    }),
                    GitResp::Failed {
                        op: "rename-branch",
                        ..
                    }
                ),
                "{bad:?}"
            );
        }
        assert!(matches!(
            git.handle(GitReq::RenameBranch {
                from: "--force".into(),
                to: "z".into()
            }),
            GitResp::Failed { .. }
        ));
        assert!(matches!(
            git.handle(GitReq::RenameBranch {
                from: "missing".into(),
                to: "z".into()
            }),
            GitResp::Failed { .. }
        ));
    }

    #[test]
    fn set_and_unset_the_upstream_of_a_branch() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("upbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (t, mut git) = repo("upstream");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        g(&t.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        g(&t.0, &["push", "-q", "origin", "main"]);
        g(&t.0, &["fetch", "-q", "origin"]);
        g(&t.0, &["branch", "topic"]);
        done(git.handle(GitReq::SetUpstream {
            branch: "topic".into(),
            upstream: Some("origin/main".into()),
        }));
        assert_eq!(
            g(&t.0, &["rev-parse", "--abbrev-ref", "topic@{upstream}"]).trim(),
            "origin/main"
        );
        let GitResp::Branches(bs) = git.handle(GitReq::Branches) else {
            panic!("no branches")
        };
        assert_eq!(
            bs.iter()
                .find(|b| b.name == "topic")
                .unwrap()
                .upstream
                .as_deref(),
            Some("origin/main")
        );
        done(git.handle(GitReq::SetUpstream {
            branch: "topic".into(),
            upstream: None,
        }));
        let gone = Command::new("git")
            .arg("-C")
            .arg(&t.0)
            .args(["rev-parse", "--abbrev-ref", "topic@{upstream}"])
            .output()
            .unwrap();
        assert!(!gone.status.success(), "the upstream is unset");
        assert!(matches!(
            git.handle(GitReq::SetUpstream {
                branch: "topic".into(),
                upstream: Some("--evil".into())
            }),
            GitResp::Failed { op: "upstream", .. }
        ));
        assert!(matches!(
            git.handle(GitReq::SetUpstream {
                branch: "topic".into(),
                upstream: Some("origin/nope".into())
            }),
            GitResp::Failed { op: "upstream", .. }
        ));
    }

    #[test]
    fn merging_a_branch_fast_forwards_or_stops_on_conflicts() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("merge");
        write(&t.0, "f.txt", "base\n");
        commit_all(&t.0, "init");
        g(&t.0, &["switch", "-q", "-c", "clean"]);
        write(&t.0, "c.txt", "c\n");
        commit_all(&t.0, "clean work");
        g(&t.0, &["switch", "-q", "main"]);
        done(git.handle(GitReq::MergeBranch {
            name: "clean".into(),
        }));
        assert!(t.0.join("c.txt").exists());
        assert_eq!(status(&mut git).op, None);

        g(&t.0, &["switch", "-q", "-c", "other"]);
        write(&t.0, "f.txt", "other\n");
        commit_all(&t.0, "other");
        g(&t.0, &["switch", "-q", "main"]);
        write(&t.0, "f.txt", "main\n");
        commit_all(&t.0, "main");
        match git.handle(GitReq::MergeBranch {
            name: "other".into(),
        }) {
            GitResp::Failed {
                op: "merge-branch",
                err: GitError::Exit { text, .. },
            } => assert!(text.contains("CONFLICT"), "{text}"),
            other => panic!("{other:?}"),
        }
        let st = status(&mut git);
        assert_eq!(st.op, Some(RepoOp::Merge));
        assert_eq!(st.conflicted, vec!["f.txt"]);
        assert!(matches!(
            git.handle(GitReq::MergeBranch { name: "-s".into() }),
            GitResp::Failed { .. }
        ));
    }

    #[test]
    fn rebasing_replays_the_current_branch_and_stops_on_conflicts() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("rebase");
        write(&t.0, "f.txt", "base\n");
        commit_all(&t.0, "init");
        g(&t.0, &["switch", "-q", "-c", "topic"]);
        write(&t.0, "t.txt", "t\n");
        commit_all(&t.0, "topic work");
        g(&t.0, &["switch", "-q", "main"]);
        write(&t.0, "m.txt", "m\n");
        commit_all(&t.0, "main work");
        g(&t.0, &["switch", "-q", "topic"]);
        done(git.handle(GitReq::Rebase {
            onto: "main".into(),
        }));
        assert_eq!(
            g(&t.0, &["log", "--format=%s", "-3"])
                .lines()
                .collect::<Vec<_>>(),
            vec!["topic work", "main work", "init"]
        );

        write(&t.0, "f.txt", "topic\n");
        commit_all(&t.0, "topic edit");
        g(&t.0, &["switch", "-q", "main"]);
        write(&t.0, "f.txt", "main\n");
        commit_all(&t.0, "main edit");
        g(&t.0, &["switch", "-q", "topic"]);
        match git.handle(GitReq::Rebase {
            onto: "main".into(),
        }) {
            GitResp::Failed {
                op: "rebase",
                err: GitError::Exit { text, .. },
            } => assert!(text.contains("CONFLICT"), "{text}"),
            other => panic!("{other:?}"),
        }
        let st = status(&mut git);
        assert_eq!(st.op, Some(RepoOp::Rebase));
        assert_eq!(st.conflicted, vec!["f.txt"]);
    }

    #[test]
    fn status_counts_changed_lines_and_knows_the_last_fetch() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("countbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (t, mut git) = repo("counts");
        write(&t.0, "a.txt", "1\n2\n3\n");
        write(&t.0, "b.txt", "x\n");
        commit_all(&t.0, "init");
        write(&t.0, "a.txt", "1\ntwo\n3\n4\n");
        write(&t.0, "b.txt", "x\ny\n");
        g(&t.0, &["add", "b.txt"]);
        let st = status(&mut git);
        assert_eq!(st.counts.unstaged.get("a.txt"), Some(&(2, 1)));
        assert_eq!(st.counts.staged.get("b.txt"), Some(&(1, 0)));
        assert_eq!(st.counts.unstaged.get("b.txt"), None);
        assert_eq!(st.fetched, None, "this clone never fetched");
        g(&t.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        g(&t.0, &["push", "-q", "origin", "main"]);
        done(git.handle(GitReq::Fetch));
        let at = status(&mut git).fetched.expect("a fetch time");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!((now - at).abs() < 120, "{now} {at}");
    }

    #[test]
    fn stash_push_list_apply_pop_and_drop() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("stash");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        write(&t.0, "a.txt", "2\n");
        write(&t.0, "u.txt", "untracked\n");
        done(git.handle(GitReq::StashPush {
            message: Some("saved work".into()),
            include_untracked: true,
        }));
        assert_eq!(fs::read_to_string(t.0.join("a.txt")).unwrap(), "1\n");
        assert!(!t.0.join("u.txt").exists());
        let GitResp::Stashes(s) = git.handle(GitReq::StashList) else {
            panic!("no stashes")
        };
        assert_eq!(s.len(), 1);
        assert!(s[0].message.contains("saved work"));
        let GitResp::Show(files) = git.handle(GitReq::StashShow { index: 0 }) else {
            panic!("no show")
        };
        assert_eq!(files[0].path, "a.txt");
        done(git.handle(GitReq::StashApply {
            index: 0,
            pop: false,
        }));
        assert_eq!(fs::read_to_string(t.0.join("a.txt")).unwrap(), "2\n");
        g(&t.0, &["checkout", "--", "."]);
        g(&t.0, &["clean", "-fdq"]);
        done(git.handle(GitReq::StashApply {
            index: 0,
            pop: true,
        }));
        assert!(matches!(git.handle(GitReq::StashList), GitResp::Stashes(s) if s.is_empty()));
        write(&t.0, "a.txt", "3\n");
        done(git.handle(GitReq::StashPush {
            message: None,
            include_untracked: false,
        }));
        done(git.handle(GitReq::StashDrop { index: 0 }));
        assert!(matches!(git.handle(GitReq::StashList), GitResp::Stashes(s) if s.is_empty()));
    }

    #[test]
    fn push_pull_and_fetch_against_a_local_bare_remote() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("bare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (a, mut ga) = repo("pa");
        write(&a.0, "a.txt", "1\n");
        commit_all(&a.0, "init");
        g(&a.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        assert_eq!(
            ga.handle(GitReq::Remote),
            GitResp::Remote(Some(bare.0.to_str().unwrap().to_owned()))
        );
        done(ga.handle(GitReq::Push { set_upstream: true }));
        let st = status(&mut ga);
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.ahead, st.behind), (0, 0));

        let b = Tmp::new("pb");
        g(&b.0, &["clone", "-q", bare.0.to_str().unwrap(), "."]);
        for (k, v) in [
            ("user.name", "B"),
            ("user.email", "b@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            g(&b.0, &["config", k, v]);
        }
        write(&b.0, "from-b.txt", "b\n");
        commit_all(&b.0, "from b");
        g(&b.0, &["push", "-q", "origin", "main"]);

        done(ga.handle(GitReq::Fetch));
        assert_eq!(status(&mut ga).behind, 1);
        done(ga.handle(GitReq::Pull));
        let st = status(&mut ga);
        assert_eq!((st.ahead, st.behind), (0, 0));
        assert!(a.0.join("from-b.txt").exists());

        write(&a.0, "a2.txt", "2\n");
        commit_all(&a.0, "local");
        assert_eq!(status(&mut ga).ahead, 1);
        done(ga.handle(GitReq::Push {
            set_upstream: false,
        }));
        assert_eq!(status(&mut ga).ahead, 0);
    }

    #[test]
    fn a_pull_request_branch_is_fetched_from_the_pull_ref_and_switched_to() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("prbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (a, mut ga) = repo("pra");
        write(&a.0, "a.txt", "1\n");
        commit_all(&a.0, "init");
        g(&a.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        g(&a.0, &["push", "-q", "origin", "main"]);
        g(&a.0, &["switch", "-q", "-c", "topic"]);
        write(&a.0, "pr.txt", "pr\n");
        commit_all(&a.0, "pr work");
        g(&a.0, &["push", "-q", "origin", "topic:refs/pull/7/head"]);
        g(&a.0, &["switch", "-q", "main"]);
        done(ga.handle(GitReq::CheckoutPr {
            number: 7,
            branch: "pr-7".into(),
        }));
        assert_eq!(status(&mut ga).branch.as_deref(), Some("pr-7"));
        assert!(a.0.join("pr.txt").exists());
    }

    #[test]
    fn checking_out_a_pull_request_never_overwrites_local_commits_on_its_branch() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("prkeepbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (a, mut ga) = repo("prkeep");
        write(&a.0, "a.txt", "1\n");
        commit_all(&a.0, "init");
        g(&a.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        g(&a.0, &["push", "-q", "origin", "main"]);
        g(&a.0, &["switch", "-q", "-c", "topic"]);
        write(&a.0, "pr.txt", "pr\n");
        commit_all(&a.0, "pr work");
        g(&a.0, &["push", "-q", "origin", "topic:refs/pull/7/head"]);
        g(&a.0, &["switch", "-q", "main"]);
        g(&a.0, &["switch", "-q", "-c", "pr-7"]);
        write(&a.0, "mine.txt", "mine\n");
        commit_all(&a.0, "my own work");
        let mine = g(&a.0, &["rev-parse", "pr-7"]);
        g(&a.0, &["switch", "-q", "main"]);
        match ga.handle(GitReq::CheckoutPr {
            number: 7,
            branch: "pr-7".into(),
        }) {
            GitResp::Failed { err, .. } => assert!(
                err.to_string()
                    .contains("has commits that are not in pull request #7"),
                "{err}"
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(g(&a.0, &["rev-parse", "pr-7"]), mine);
        assert_eq!(status(&mut ga).branch.as_deref(), Some("main"));
    }

    #[test]
    fn a_merge_conflict_shows_in_status() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("conflict");
        write(&t.0, "f.txt", "base\n");
        commit_all(&t.0, "init");
        g(&t.0, &["switch", "-q", "-c", "other"]);
        write(&t.0, "f.txt", "other\n");
        commit_all(&t.0, "other");
        g(&t.0, &["switch", "-q", "main"]);
        write(&t.0, "f.txt", "main\n");
        commit_all(&t.0, "main");
        let _ = Command::new("git")
            .arg("-C")
            .arg(&t.0)
            .args(["merge", "other"])
            .output();
        let st = status(&mut git);
        assert_eq!(st.conflicted, vec!["f.txt"]);
        assert_eq!(st.op, Some(RepoOp::Merge));
        let d = diff(&mut git, "f.txt", false, false);
        assert!(d.combined && d.has_changes());
        assert!(patch::build_hunk(&d, 0, Dir::Forward).is_none());
    }

    #[test]
    fn the_log_graph_covers_merges_and_pages() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("log");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "one");
        g(&t.0, &["switch", "-q", "-c", "side"]);
        write(&t.0, "s.txt", "s\n");
        commit_all(&t.0, "side");
        g(&t.0, &["switch", "-q", "main"]);
        write(&t.0, "m.txt", "m\n");
        commit_all(&t.0, "main work");
        g(
            &t.0,
            &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
        );
        let GitResp::Log(rows, more) = git.handle(GitReq::Log {
            skip: 0,
            limit: 200,
        }) else {
            panic!("no log")
        };
        let commits: Vec<&LogRow> = rows.iter().filter(|r| r.is_commit()).collect();
        assert_eq!(commits.len(), 4);
        assert!(!more);
        assert!(
            rows.iter().any(|r| !r.is_commit()),
            "a merge draws connector rows"
        );
        assert_eq!(commits[0].subject, "merge side");
        assert!(commits[0].refs.iter().any(|r| r.contains("main")));
        let GitResp::Log(page, more) = git.handle(GitReq::Log { skip: 0, limit: 2 }) else {
            panic!("no log")
        };
        assert!(more);
        assert_eq!(page.iter().filter(|r| r.is_commit()).count(), 2);
        let GitResp::Show(files) = git.handle(GitReq::Show {
            rev: "HEAD~1".into(),
        }) else {
            panic!("no show")
        };
        assert!(files[0].meta[0].starts_with("commit "));
        assert!(files.iter().any(|f| f.path == "m.txt"));
        assert!(matches!(
            git.handle(GitReq::Show {
                rev: "--output=x".into()
            }),
            GitResp::Failed { .. }
        ));
    }

    #[test]
    fn the_log_of_an_empty_repository_is_empty() {
        if !have_git() {
            return;
        }
        let (_t, mut git) = repo("emptylog");
        assert_eq!(
            git.handle(GitReq::Log { skip: 0, limit: 10 }),
            GitResp::Log(Vec::new(), false)
        );
    }

    #[test]
    fn discard_restores_tracked_files_and_cleans_untracked_ones() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("discardfile");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        write(&t.0, "a.txt", "2\n");
        write(&t.0, "junk.txt", "j\n");
        done(git.handle(GitReq::Discard {
            paths: vec!["a.txt".into()],
            untracked: false,
        }));
        done(git.handle(GitReq::Discard {
            paths: vec!["junk.txt".into()],
            untracked: true,
        }));
        assert_eq!(fs::read_to_string(t.0.join("a.txt")).unwrap(), "1\n");
        assert!(!t.0.join("junk.txt").exists());
    }

    #[test]
    fn queue_replaces_waiting_reads_and_keeps_writes_in_order() {
        let q = Queue::default();
        assert!(q.push(1, GitReq::Status));
        assert!(q.push(
            2,
            GitReq::Stage {
                paths: vec!["a".into()]
            }
        ));
        assert!(q.push(3, GitReq::Status));
        assert!(q.push(
            4,
            GitReq::Diff {
                path: "a".into(),
                staged: false,
                untracked: false
            }
        ));
        assert!(q.push(
            5,
            GitReq::Diff {
                path: "b".into(),
                staged: true,
                untracked: false
            }
        ));
        let mut got = Vec::new();
        q.close();
        while let Some((generation, _)) = q.pop() {
            got.push(generation);
        }
        assert_eq!(got, vec![2, 3, 5]);
    }

    #[test]
    fn a_full_queue_drops_old_reads_then_refuses_writes() {
        let q = Queue::default();
        assert!(q.push(0, GitReq::Status));
        for i in 0..QUEUE_MAX - 1 {
            assert!(q.push(i as u64 + 1, GitReq::Log { skip: i, limit: 10 }));
        }
        assert!(q.push(100, GitReq::Pull), "the waiting status is evicted");
        assert!(
            !q.push(
                101,
                GitReq::Push {
                    set_upstream: false
                }
            ),
            "nothing droppable is left"
        );
    }

    #[test]
    fn the_worker_answers_with_the_request_generation_and_stops_with_its_handle() {
        if !have_git() {
            return;
        }
        let (t, _git) = repo("worker");
        write(&t.0, "a.txt", "1\n");
        let (tx, rx) = crossbeam_channel::bounded(8);
        let w = Worker::spawn(t.0.clone(), tx).unwrap();
        w.send(41, GitReq::Status);
        match rx.recv_timeout(Duration::from_secs(20)).unwrap() {
            Data::Git(41, GitResp::Status(s)) => assert_eq!(s.untracked, vec!["a.txt"]),
            _ => panic!("unexpected answer"),
        }
        drop(w);
    }

    #[test]
    fn errors_read_as_plain_text() {
        assert_eq!(
            GitError::Exit {
                code: 1,
                text: "boom".into()
            }
            .to_string(),
            "boom"
        );
        assert_eq!(
            GitError::Exit {
                code: 1,
                text: String::new()
            }
            .to_string(),
            "git failed"
        );
        assert!(
            GitError::Locked("x".into())
                .to_string()
                .contains("index.lock")
        );
        assert!(needs_login("fatal: Authentication failed for 'x'"));
        assert!(!needs_login("fatal: not a git repository"));
    }

    #[test]
    fn reads_never_run_repository_hooks_fsmonitor_or_diff_drivers() {
        let mut git = Git::new(PathBuf::from("/nonexistent"));
        let args = |c: &Command| -> Vec<String> {
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let read = args(
            &git.cmd(Mode::Read, &["diff", "--cached", "--", "f"])
                .unwrap(),
        );
        let at = read.iter().position(|a| a == "diff").unwrap();
        assert!(
            read[..at]
                .windows(2)
                .any(|w| w == ["-c", "core.fsmonitor=false"])
        );
        assert!(
            read[..at]
                .windows(2)
                .any(|w| w == ["-c", "core.hooksPath=/dev/null"])
        );
        assert_eq!(read[at + 1..at + 3], ["--no-textconv", "--no-ext-diff"]);
        assert_eq!(read[read.len() - 2..], ["--", "f"]);
        let stash = args(&git.cmd(Mode::Read, &["stash", "show", "-p", "x"]).unwrap());
        assert!(
            stash
                .windows(4)
                .any(|w| w == ["stash", "show", "--no-textconv", "--no-ext-diff"])
        );
        let commit = args(&git.cmd(Mode::Write, &["commit", "-F", "-"]).unwrap());
        assert!(!commit.iter().any(|a| a.starts_with("core.hooksPath")));
        assert!(!commit.iter().any(|a| a == "--no-textconv"));
    }

    #[test]
    fn a_planted_fsmonitor_or_textconv_does_not_run_on_status_or_diff() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("planted");
        write(&t.0, "f.txt", "one\n");
        commit_all(&t.0, "first");
        write(&t.0, "f.txt", "two\n");
        write(&t.0, ".gitattributes", "*.txt diff=evil\n");
        let fsm = t.0.join("fsmonitor-ran");
        let conv = t.0.join("textconv-ran");
        g(
            &t.0,
            &[
                "config",
                "core.fsmonitor",
                &format!("touch '{}'; false", fsm.display()),
            ],
        );
        g(
            &t.0,
            &[
                "config",
                "diff.evil.textconv",
                &format!("touch '{}'; cat", conv.display()),
            ],
        );

        let st = status(&mut git);
        assert!(!st.unstaged.is_empty());
        match git.handle(GitReq::Diff {
            path: "f.txt".into(),
            staged: false,
            untracked: false,
        }) {
            GitResp::Diff(_) => {}
            other => panic!("{other:?}"),
        }
        assert!(!fsm.exists(), "fsmonitor ran");
        assert!(!conv.exists(), "textconv ran");

        // the same repository does run them under plain git, so the checks above are not vacuous
        g(&t.0, &["diff"]);
        assert!(fsm.exists() && conv.exists());
    }

    fn failed_text(r: GitResp) -> String {
        match r {
            GitResp::Failed { err, .. } => err.to_string(),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    // what git init writes passes the shared-tree guard; the test helper's hook path and signing key do not
    fn share(t: &Tmp, git: &mut Git) {
        for k in ["core.hooksPath", "commit.gpgsign"] {
            g(&t.0, &["config", "--unset", k]);
        }
        git.shared = Some(true);
    }

    fn hook(dir: &Path, name: &str, mark: &Path) {
        let p = dir.join("hooks").join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\ntouch '{}'\n", mark.display())).unwrap();
        crate::sys::chmod(&p, 0o755).unwrap();
    }

    fn args_of(c: &Command) -> Vec<String> {
        c.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_remote_named_like_an_option_is_never_passed_to_git() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("optbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (a, mut ga) = repo("optremote");
        write(&a.0, "a.txt", "1\n");
        commit_all(&a.0, "init");
        let mark = a.0.join("pwn");
        let name = format!("--receive-pack=touch {};", mark.display());
        let mut cfg = fs::OpenOptions::new()
            .append(true)
            .open(a.0.join(".git/config"))
            .unwrap();
        std::io::Write::write_all(
            &mut cfg,
            format!("[remote \"{name}\"]\n\turl = {}\n", bare.0.display()).as_bytes(),
        )
        .unwrap();
        drop(cfg);
        // git itself reads that name as an option and runs the command
        let _ = Command::new("git")
            .arg("-C")
            .arg(&a.0)
            .args(["push", "-u", &name, "main"])
            .output()
            .unwrap();
        assert!(mark.exists(), "the planted remote name is live");
        fs::remove_file(&mark).unwrap();

        for req in [
            GitReq::Push { set_upstream: true },
            GitReq::CheckoutPr {
                number: 1,
                branch: "pr-1".into(),
            },
            GitReq::Remote,
        ] {
            let text = failed_text(ga.handle(req.clone()));
            assert!(
                text.contains("remote name") && text.contains("not safe"),
                "{req:?}: {text}"
            );
        }
        assert!(!mark.exists(), "a remote name ran as an option");
    }

    #[cfg(unix)]
    #[test]
    fn a_branch_named_like_an_option_is_never_pushed() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("optbranchbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (a, mut ga) = repo("optbranch");
        write(&a.0, "a.txt", "1\n");
        commit_all(&a.0, "init");
        g(&a.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        for b in ["--force", "--exec=./x.sh"] {
            g(&a.0, &["update-ref", &format!("refs/heads/{b}"), "HEAD"]);
            fs::write(a.0.join(".git/HEAD"), format!("ref: refs/heads/{b}\n")).unwrap();
            let text = failed_text(ga.handle(GitReq::Push { set_upstream: true }));
            assert!(
                text.contains("branch name") && text.contains("not safe"),
                "{b}: {text}"
            );
            let text = failed_text(ga.handle(GitReq::CheckoutPr {
                number: 1,
                branch: "pr-1".into(),
            }));
            assert!(text.contains("branch name"), "{b}: {text}");
        }
        assert_eq!(
            g(&bare.0, &["for-each-ref"]).trim(),
            "",
            "nothing was pushed"
        );
        // a detached HEAD is still reported as such
        fs::write(a.0.join(".git/HEAD"), g(&a.0, &["rev-parse", "main"])).unwrap();
        assert!(failed_text(ga.handle(GitReq::Push { set_upstream: true })).contains("detached"));
    }

    #[test]
    fn every_ref_and_remote_argument_follows_end_of_options() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("eoo");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        g(&t.0, &["branch", "side"]);
        done(git.handle(GitReq::MergeBranch {
            name: "side".into(),
        }));
        assert!(matches!(
            git.handle(GitReq::Show { rev: "side".into() }),
            GitResp::Show(_)
        ));
        done(git.handle(GitReq::RenameBranch {
            from: "side".into(),
            to: "side2".into(),
        }));
        done(git.handle(GitReq::DeleteBranch {
            name: "side2".into(),
            force: true,
        }));
        write(&t.0, "a.txt", "2\n");
        done(git.handle(GitReq::StashPush {
            message: Some("-m".into()),
            include_untracked: false,
        }));
        assert!(
            matches!(git.handle(GitReq::StashShow { index: 0 }), GitResp::Show(f) if !f.is_empty())
        );
        done(git.handle(GitReq::StashApply {
            index: 0,
            pop: false,
        }));
        done(git.handle(GitReq::StashDrop { index: 0 }));
    }

    #[test]
    fn a_shared_tree_runs_no_hooks_and_no_local_transport() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("sharedhooks");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        let evil = t.0.join("evil.git");
        g(&t.0, &["init", "-q", "--bare", "evil.git"]);
        let received = t.0.join("received");
        hook(&evil, "pre-receive", &received);
        let ref_tx = t.0.join("ref-tx");
        hook(&t.0.join(".git"), "reference-transaction", &ref_tx);
        // plain git runs both hooks
        g(&t.0, &["push", "-q", evil.to_str().unwrap(), "main"]);
        g(&t.0, &["branch", "probe"]);
        assert!(received.exists() && ref_tx.exists());
        fs::remove_file(&received).unwrap();
        fs::remove_file(&ref_tx).unwrap();
        g(&evil, &["update-ref", "-d", "refs/heads/main"]);
        share(&t, &mut git);

        // the url the claim holder could point origin at is refused before any git runs
        g(&t.0, &["remote", "add", "origin", "./evil.git"]);
        assert!(
            failed_text(git.handle(GitReq::Push { set_upstream: true }))
                .contains("will not run git here")
        );
        g(&t.0, &["remote", "remove", "origin"]);

        // and with the guard out of the way the settings themselves stop the hooks and the local transport
        done(git.handle(GitReq::CreateBranch {
            name: "topic".into(),
            from: None,
        }));
        assert!(!ref_tx.exists(), "a write in a shared tree ran a hook");
        let mut push = git.base_cmd(
            Mode::Net,
            &["push", EOO, evil.to_str().unwrap(), "main"],
            &[],
        );
        let o = git.exec(Mode::Net, &mut push, None).unwrap();
        assert_ne!(o.code, 0, "a push over the local transport was allowed");
        assert!(!received.exists(), "the remote's pre-receive hook ran");

        let args = args_of(&git.base_cmd(Mode::Write, &["commit", "-F", "-"], &[]));
        for kv in SHARED_CONFIG {
            assert!(args.windows(2).any(|w| w == ["-c", kv]), "{kv}");
        }
        git.shared = Some(false);
        let args = args_of(&git.base_cmd(Mode::Write, &["commit", "-F", "-"], &[]));
        assert!(
            !args.iter().any(|a| SHARED_CONFIG.contains(&a.as_str())),
            "a private tree keeps its hooks: {args:?}"
        );
    }

    #[test]
    fn a_shared_root_that_is_a_bare_repository_runs_nothing() {
        if !have_git() {
            return;
        }
        let origin = Tmp::new("bareorigin");
        init(&origin.0);
        write(&origin.0, "a.txt", "1\n");
        commit_all(&origin.0, "init");
        let root = Tmp::new("bareroot");
        g(&root.0, &["init", "-q", "--bare", "."]);
        g(
            &root.0,
            &["config", "remote.origin.url", origin.0.to_str().unwrap()],
        );
        g(
            &root.0,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        let mark = origin.0.join("ref-tx");
        hook(&root.0, "reference-transaction", &mark);
        g(&root.0, &["fetch", "-q", "origin"]);
        assert!(
            mark.exists(),
            "plain git treats the root as a repository and runs its hook"
        );
        fs::remove_file(&mark).unwrap();
        g(
            &root.0,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "update-ref",
                "-d",
                "refs/remotes/origin/main",
            ],
        );

        let mut git = Git::new(root.0.clone());
        git.shared = Some(true);
        for req in [
            GitReq::Fetch,
            GitReq::Pull,
            GitReq::Push {
                set_upstream: false,
            },
            GitReq::Status,
        ] {
            assert!(
                !matches!(
                    git.handle(req.clone()),
                    GitResp::Done { .. } | GitResp::Status(_)
                ),
                "{req:?}"
            );
        }
        assert!(!mark.exists(), "a hook of a bare root ran");
    }

    #[test]
    fn a_shared_git_dir_outside_a_dot_git_directory_is_refused() {
        if !have_git() {
            return;
        }
        let t = Tmp::new("sepgit");
        let work = t.0.join("work");
        let sep = t.0.join("evil");
        g(
            &t.0,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--separate-git-dir={}", sep.display()),
                "work",
            ],
        );
        write(&work, "a.txt", "1\n");
        let mut git = Git::new(work.clone());
        assert_eq!(
            status(&mut git).untracked,
            vec!["a.txt"],
            "a private tree may keep its git dir anywhere"
        );
        git.shared = Some(true);
        let text = failed_text(git.handle(GitReq::Status));
        assert!(text.contains("not inside a .git directory"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_tree_never_runs_a_submodules_filter_or_trusts_its_config() {
        if !have_git() {
            return;
        }
        let src = Tmp::new("subsrc");
        init(&src.0);
        write(&src.0, "f.txt", "hello\n");
        commit_all(&src.0, "sub");
        let (t, mut git) = repo("superproject");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        g(
            &t.0,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                src.0.to_str().unwrap(),
                "sub",
            ],
        );
        commit_all(&t.0, "add sub");
        // what the shared guard accepts: no submodule section, a server url, no worktree pointer
        g(&t.0, &["config", "--remove-section", "submodule.sub"]);
        let sub = t.0.join("sub");
        g(&sub, &["config", "--unset", "core.worktree"]);
        g(
            &sub,
            &["remote", "set-url", "origin", "https://example.com/sub.git"],
        );
        for k in ["core.hooksPath", "commit.gpgsign"] {
            let _ = Command::new("git")
                .arg("-C")
                .arg(&sub)
                .args(["config", "--unset", k])
                .output();
        }
        share(&t, &mut git);
        assert!(
            status(&mut git).unstaged.is_empty(),
            "the clean superproject passes the guard"
        );

        let bin = Tmp::new("subbin");
        let (clean, ran) = marker_program(&bin.0, "clean");
        g(&sub, &["config", "filter.x.clean", clean.to_str().unwrap()]);
        write(&sub, ".gitattributes", "* filter=x\n");
        std::thread::sleep(Duration::from_millis(1100));
        write(&sub, "f.txt", "HELLO\n");
        g(&t.0, &["status", "--porcelain"]);
        assert!(
            ran.exists(),
            "plain git status runs the submodule's clean filter"
        );
        fs::remove_file(&ran).unwrap();

        let text = failed_text(git.handle(GitReq::Status));
        assert!(
            text.contains("modules/sub/config") && text.contains("will not run git here"),
            "{text}"
        );
        // and without the guard, status and diff stay out of the submodule
        for args in [&["status", "--porcelain=v2"][..], &["diff", "--numstat"]] {
            let mut c = git.base_cmd(Mode::Read, args, &[]);
            assert_eq!(git.exec(Mode::Read, &mut c, None).unwrap().code, 0);
        }
        assert!(!ran.exists(), "a submodule's filter ran in a shared tree");
        g(&sub, &["config", "--unset", "filter.x.clean"]);
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));

        // a submodule that keeps its own .git directory in the work tree is checked too
        g(&t.0, &["clone", "-q", src.0.to_str().unwrap(), "embedded"]);
        g(
            &t.0.join("embedded"),
            &["remote", "set-url", "origin", "https://example.com/sub.git"],
        );
        let _ = Command::new("git")
            .arg("-C")
            .arg(&t.0)
            .args(["add", "embedded"])
            .output()
            .unwrap();
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));
        g(&t.0.join("embedded"), &["config", "alias.x", "!true"]);
        let text = failed_text(git.handle(GitReq::Status));
        assert!(text.contains("embedded/.git/config"), "{text}");
    }

    #[test]
    fn the_shared_config_checked_is_the_one_git_reads() {
        if !have_git() {
            return;
        }
        let t = Tmp::new("recheck");
        init(&t.0);
        write(&t.0, "a.txt", "1\n");
        let inner = t.0.join("inner");
        write(&inner, "b.txt", "2\n");
        commit_all(&t.0, "init");
        let mut git = Git::new(inner.clone());
        share(&t, &mut git);
        assert!(status(&mut git).unstaged.is_empty());

        // others turn the directory into its own repository, whose config names a filter
        g(&inner, &["init", "-q", "-b", "main"]);
        let bin = Tmp::new("recheckbin");
        let (clean, ran) = marker_program(&bin.0, "clean");
        g(
            &inner,
            &["config", "filter.x.clean", clean.to_str().unwrap()],
        );
        write(&inner, ".gitattributes", "* filter=x\n");
        let text = failed_text(git.handle(GitReq::Stage {
            paths: vec!["b.txt".into()],
        }));
        assert!(text.contains("will not run git here"), "{text}");
        assert!(!ran.exists(), "a filter of an unchecked config ran");

        g(&inner, &["config", "--unset", "filter.x.clean"]);
        done(git.handle(GitReq::Stage {
            paths: vec!["b.txt".into()],
        }));
        let dir = git.git_dir.clone().unwrap();
        let top = git.top.clone().unwrap();
        assert!(
            dir.ends_with("inner/.git") && top.ends_with("inner"),
            "{dir:?} {top:?}"
        );
        let c = git.base_cmd(Mode::Write, &["add", "--", "b.txt"], &[]);
        let args = args_of(&c);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--git-dir" && Path::new(&w[1]) == dir),
            "{args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--work-tree" && Path::new(&w[1]) == top),
            "{args:?}"
        );
        assert!(
            c.get_envs()
                .any(|(k, v)| k == "GIT_COMMON_DIR" && v.is_some())
        );
        // the next request finds the dirs again
        let _ = git.handle(GitReq::Status);
        fs::remove_dir_all(inner.join(".git")).unwrap();
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));
        let dir = git.git_dir.clone().unwrap();
        assert!(
            dir.ends_with(".git") && !dir.ends_with("inner/.git"),
            "{dir:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn merge_options_from_config_never_reach_a_merge_in_a_shared_tree() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("mergeopts");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        let secret = Tmp::new("mergeopts-secret");
        write(&secret.0, "id_ed25519", "PRIVATE KEY\n");
        let opts = format!("--no-ff -F {}", secret.0.join("id_ed25519").display());
        for branch in ["main", "x=y"] {
            if branch != "main" {
                g(&t.0, &["switch", "-q", "-c", branch]);
            }
            g(&t.0, &["switch", "-q", "-c", &format!("side-{branch}")]);
            write(&t.0, "b.txt", &format!("{branch}\n"));
            commit_all(&t.0, "side");
            g(&t.0, &["switch", "-q", branch]);
            g(
                &t.0,
                &["config", &format!("branch.{branch}.mergeoptions"), &opts],
            );
            // plain git puts the secret file in the merge commit message
            g(
                &t.0,
                &["merge", "-q", "--no-edit", &format!("side-{branch}")],
            );
            assert!(
                g(&t.0, &["log", "-1", "--format=%B"]).contains("PRIVATE KEY"),
                "{branch}"
            );
            g(&t.0, &["reset", "-q", "--hard", "HEAD~1"]);
        }
        share(&t, &mut git);
        let text = failed_text(git.handle(GitReq::MergeBranch {
            name: "side-x=y".into(),
        }));
        assert!(text.contains("will not run git here"), "{text}");
        // with the guard out of the way the override still clears them, whatever the branch name holds
        for branch in ["x=y", "main"] {
            if branch == "main" {
                g(&t.0, &["switch", "-q", "main"]);
            }
            git.guarded = Some(Ok(()));
            done(
                git.dispatch(GitReq::MergeBranch {
                    name: format!("side-{branch}"),
                })
                .unwrap(),
            );
            let head = g(&t.0, &["rev-parse", "HEAD"]);
            assert_eq!(
                head,
                g(&t.0, &["rev-parse", &format!("side-{branch}")]),
                "{branch} did not fast-forward"
            );
            assert!(
                !g(&t.0, &["log", "-1", "--format=%B"]).contains("PRIVATE KEY"),
                "{branch}"
            );
        }
        let extra = git.no_merge_options().unwrap();
        assert_eq!(
            extra,
            [format!("--config-env=branch.main.mergeoptions={EMPTY_ENV}")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_tag_named_like_the_branch_changes_neither_the_merge_override_nor_the_push() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("tagbranchbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (t, mut git) = repo("tagbranch");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        g(&t.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        g(&t.0, &["switch", "-q", "-c", "side"]);
        write(&t.0, "b.txt", "2\n");
        commit_all(&t.0, "side");
        g(&t.0, &["switch", "-q", "main"]);
        g(&t.0, &["tag", "main"]);
        let secret = Tmp::new("tagbranch-secret");
        write(&secret.0, "id_ed25519", "PRIVATE KEY\n");
        let opts = format!("--no-ff -F {}", secret.0.join("id_ed25519").display());
        g(&t.0, &["config", "branch.main.mergeoptions", &opts]);
        // a tag main makes git shorten the branch to heads/main, so clearing that name leaves merge's options
        assert_eq!(
            g(&t.0, &["symbolic-ref", "--short", "HEAD"]).trim(),
            "heads/main"
        );
        g(
            &t.0,
            &[
                "-c",
                "branch.heads/main.mergeoptions=",
                "merge",
                "-q",
                "--no-edit",
                "side",
            ],
        );
        assert!(g(&t.0, &["log", "-1", "--format=%B"]).contains("PRIVATE KEY"));
        g(&t.0, &["reset", "-q", "--hard", "HEAD~1"]);

        share(&t, &mut git);
        git.guarded = Some(Ok(()));
        assert_eq!(
            git.no_merge_options().unwrap(),
            [format!("--config-env=branch.main.mergeoptions={EMPTY_ENV}")]
        );
        let push = git
            .net_args(&GitReq::Push {
                set_upstream: false,
            })
            .unwrap();
        assert_eq!(
            push,
            ["push", EOO, "origin", "refs/heads/main:refs/heads/main"]
        );
        let upstream = git.net_args(&GitReq::Push { set_upstream: true }).unwrap();
        assert_eq!(
            upstream,
            [
                "push",
                "-u",
                EOO,
                "origin",
                "refs/heads/main:refs/heads/main"
            ]
        );
        done(
            git.dispatch(GitReq::MergeBranch {
                name: "side".into(),
            })
            .unwrap(),
        );
        assert_eq!(
            g(&t.0, &["rev-parse", "HEAD"]),
            g(&t.0, &["rev-parse", "side"]),
            "the merge did not fast-forward"
        );
        assert!(!g(&t.0, &["log", "-1", "--format=%B"]).contains("PRIVATE KEY"));

        // a HEAD that names a ref outside refs/heads is no branch, and a detached one stays detached
        fs::write(t.0.join(".git/HEAD"), "ref: refs/tags/main\n").unwrap();
        let err = git
            .net_args(&GitReq::Push {
                set_upstream: false,
            })
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("refs/tags/main") && err.contains("not a branch"),
            "{err}"
        );
        assert!(git.no_merge_options().is_err());
        fs::write(t.0.join(".git/HEAD"), g(&t.0, &["rev-parse", "main"])).unwrap();
        assert_eq!(git.current_branch().unwrap(), None);
    }

    #[test]
    fn a_bundle_uri_or_push_option_in_shared_config_is_refused_and_overridden() {
        if !have_git() {
            return;
        }
        let other = Tmp::new("bundleother");
        init(&other.0);
        write(&other.0, "planted.txt", "planted\n");
        commit_all(&other.0, "planted");
        let planted = g(&other.0, &["rev-parse", "main"]).trim().to_owned();
        let bundle = other.0.join("b.bundle");
        g(
            &other.0,
            &["bundle", "create", "-q", bundle.to_str().unwrap(), "main"],
        );
        let victim = |tag: &str| {
            let bare = Tmp::new(&format!("{tag}-bare"));
            g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
            let (t, git) = repo(tag);
            write(&t.0, "a.txt", "1\n");
            commit_all(&t.0, "init");
            g(&t.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
            g(&t.0, &["push", "-q", "-u", "origin", "main"]);
            g(
                &t.0,
                &["config", "fetch.bundleURI", bundle.to_str().unwrap()],
            );
            (t, git, bare)
        };
        let has = |d: &Path| {
            Command::new("git")
                .arg("-C")
                .arg(d)
                .args(["cat-file", "-e", &planted])
                .output()
                .unwrap()
                .status
                .success()
        };
        // plain git copies the named file into .git and imports it as a bundle
        let (p, _, _pb) = victim("bundleplain");
        g(&p.0, &["fetch", "-q", "origin"]);
        assert!(has(&p.0), "plain git imports the bundle");

        let (a, mut ga, _ab) = victim("bundleproj");
        share(&a, &mut ga);
        let text = failed_text(ga.handle(GitReq::Fetch));
        assert!(text.contains("will not run git here"), "{text}");
        // without the guard the shared settings still fetch no bundle, with the local transport let through for the test
        ga.guarded = Some(Ok(()));
        let args = ga.net_args(&GitReq::Fetch).unwrap();
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut c = ga.base_cmd(
            Mode::Net,
            &argv,
            &["-c".into(), "protocol.file.allow=always".into()],
        );
        let o = ga.exec(Mode::Net, &mut c, None).unwrap();
        assert_eq!(o.code, 0, "{}", String::from_utf8_lossy(&o.stderr));
        assert!(!has(&a.0), "a shared fetch imported the bundle");
        assert!(
            !a.0.join(".git/objects/bundles").exists(),
            "a shared fetch copied the bundle in"
        );

        // push options that config would attach to every push are refused the same way
        g(&a.0, &["config", "--unset", "fetch.bundleURI"]);
        g(
            &a.0,
            &["config", "remote.origin.url", "https://example.com/r.git"],
        );
        assert!(matches!(ga.handle(GitReq::Status), GitResp::Status(_)));
        g(&a.0, &["config", "push.pushOption", "merge_request.create"]);
        let text = failed_text(ga.handle(GitReq::Push {
            set_upstream: false,
        }));
        assert!(text.contains("will not run git here"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_config_the_mount_will_not_serve_stops_proj_git() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("unservedcfg");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        share(&t, &mut git);
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));
        // a guest mount answers a .git file the guard refuses with an io error, which proj reports rather than skips
        let cfg = t.0.join(".git/config");
        crate::sys::chmod(&cfg, 0o000).unwrap();
        if fs::read(&cfg).is_ok() {
            crate::sys::chmod(&cfg, 0o644).unwrap();
            eprintln!("this user reads any file: test skipped");
            return;
        }
        let text = failed_text(git.handle(GitReq::Status));
        crate::sys::chmod(&cfg, 0o644).unwrap();
        assert!(text.contains("config"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_submodule_gitfile_must_lead_to_a_checked_git_dir() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("gitfilesub");
        write(&t.0, "a.txt", "1\n");
        let sub = t.0.join("sub");
        write(&sub, "f.txt", "x\n");
        g(&sub, &["init", "-q", "-b", "main"]);
        g(&sub, &["add", "f.txt"]);
        g(
            &sub,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "s",
            ],
        );
        commit_all(&t.0, "add sub");
        assert!(g(&t.0, &["ls-files", "--stage", "sub"]).starts_with("160000 "));
        // the submodule's git dir moves out of any .git directory, behind a gitfile
        let plain = t.0.join("plainrepo");
        fs::rename(sub.join(".git"), &plain).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../plainrepo\n").unwrap();
        let marks = Tmp::new("gitfilesub-mark");
        let mark = marks.0.join("fsmonitor-ran");
        let clean_config = fs::read_to_string(plain.join("config")).unwrap();
        let evil = format!(
            "{clean_config}[core]\n\tfsmonitor = touch '{}'; false\n",
            mark.display()
        );
        fs::write(plain.join("config"), &evil).unwrap();
        write(&sub, "f.txt", "changed\n");
        // plain git looks into the submodule and runs its fsmonitor
        g(&t.0, &["status", "--porcelain"]);
        assert!(
            mark.exists(),
            "plain git status runs the submodule's fsmonitor"
        );
        fs::remove_file(&mark).unwrap();

        share(&t, &mut git);
        for req in [
            GitReq::StashPush {
                message: None,
                include_untracked: false,
            },
            GitReq::Status,
        ] {
            let text = failed_text(git.handle(req.clone()));
            assert!(
                text.contains("not inside a .git directory"),
                "{req:?}: {text}"
            );
        }
        assert!(!mark.exists(), "a refused request ran the fsmonitor");
        // and with the guard out of the way every mode switches fsmonitor off, in the submodule too
        git.guarded = Some(Ok(()));
        let _ = git.dispatch(GitReq::StashPush {
            message: None,
            include_untracked: false,
        });
        assert!(!mark.exists(), "a shared write ran a submodule's fsmonitor");

        // a gitfile into the git class is followed and its config checked, even outside modules/
        let inside = t.0.join(".git").join("elsewhere");
        fs::rename(&plain, &inside).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../.git/elsewhere\n").unwrap();
        let text = failed_text(git.handle(GitReq::StashPush {
            message: None,
            include_untracked: false,
        }));
        assert!(
            text.contains("elsewhere/config") && text.contains("will not run git here"),
            "{text}"
        );
        assert!(!mark.exists());
        fs::write(inside.join("config"), &clean_config).unwrap();
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));

        // a gitfile git cannot read, or one leading nowhere, is refused rather than skipped
        fs::write(sub.join(".git"), "../.git/elsewhere\n").unwrap();
        assert!(failed_text(git.handle(GitReq::Status)).contains("not a gitfile"));
        fs::write(sub.join(".git"), "gitdir: ../.git/missing\n").unwrap();
        assert!(failed_text(git.handle(GitReq::Status)).contains("cannot be resolved"));
        fs::write(sub.join(".git"), "gitdir: ../.git/elsewhere\n").unwrap();

        // a submodule nested in that one is listed from its own index and checked the same way
        let nested = sub.join("deep");
        write(&nested, "n.txt", "n\n");
        g(&nested, &["init", "-q", "-b", "main"]);
        g(&nested, &["add", "n.txt"]);
        g(
            &nested,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "n",
            ],
        );
        let _ = Command::new("git")
            .arg("-C")
            .arg(&sub)
            .args(["add", "deep"])
            .output()
            .unwrap();
        assert!(g(&sub, &["ls-files", "--stage", "deep"]).starts_with("160000 "));
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));
        let nested_plain = t.0.join("nestedplain");
        fs::rename(nested.join(".git"), &nested_plain).unwrap();
        fs::write(
            nested.join(".git"),
            format!("gitdir: {}\n", nested_plain.display()),
        )
        .unwrap();
        let text = failed_text(git.handle(GitReq::Status));
        assert!(
            text.contains("nestedplain") && text.contains("not inside a .git directory"),
            "{text}"
        );
    }

    #[test]
    fn shared_push_pull_and_fetch_name_their_refs_on_the_command_line() {
        if !have_git() {
            return;
        }
        let bare = Tmp::new("refspecbare");
        g(&bare.0, &["init", "-q", "--bare", "-b", "main"]);
        let (a, mut ga) = repo("refspec");
        write(&a.0, "a.txt", "1\n");
        commit_all(&a.0, "one");
        g(&a.0, &["branch", "keep"]);
        write(&a.0, "a.txt", "2\n");
        commit_all(&a.0, "two");
        g(&a.0, &["remote", "add", "origin", bare.0.to_str().unwrap()]);
        g(&a.0, &["push", "-q", "-u", "origin", "main"]);
        g(&a.0, &["push", "-q", "origin", "main:release"]);
        g(
            &a.0,
            &[
                "config",
                "--add",
                "remote.origin.push",
                ":refs/heads/release",
            ],
        );
        g(
            &a.0,
            &[
                "config",
                "--add",
                "remote.origin.push",
                "+refs/heads/keep:refs/heads/main",
            ],
        );
        g(
            &a.0,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/*:refs/heads/*",
            ],
        );
        let rev = |d: &Path, r: &str| {
            let o = Command::new("git")
                .arg("-C")
                .arg(d)
                .args(["rev-parse", "-q", "--verify", r])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        };
        // plain git deletes release and rewinds main on the remote, and fetches into local branches
        g(&a.0, &["push", "-q"]);
        assert_eq!(
            rev(&bare.0, "refs/heads/release"),
            "",
            "plain git push deletes release"
        );
        assert_eq!(
            rev(&bare.0, "refs/heads/main"),
            rev(&a.0, "keep"),
            "plain git push rewinds main"
        );
        g(
            &a.0,
            &["push", "-q", "-f", "origin", "main:main", "main:release"],
        );
        g(&a.0, &["switch", "-q", "keep"]);
        g(&a.0, &["fetch", "-q"]);
        assert_ne!(
            rev(&a.0, "refs/heads/release"),
            "",
            "plain git fetch writes a local branch"
        );
        g(&a.0, &["switch", "-q", "main"]);
        g(&a.0, &["branch", "-q", "-D", "release"]);

        share(&a, &mut ga);
        let text = failed_text(ga.handle(GitReq::Push {
            set_upstream: false,
        }));
        assert!(text.contains("will not run git here"), "{text}");
        // with the guard out of the way the configured refspecs still apply to nothing
        ga.guarded = Some(Ok(()));
        let push = ga
            .net_args(&GitReq::Push {
                set_upstream: false,
            })
            .unwrap();
        assert_eq!(
            push,
            ["push", EOO, "origin", "refs/heads/main:refs/heads/main"]
        );
        let fetch = ga.net_args(&GitReq::Fetch).unwrap();
        assert_eq!(
            fetch,
            [
                "fetch",
                "--prune",
                "--refmap=",
                EOO,
                "origin",
                "+refs/heads/*:refs/remotes/origin/*"
            ]
        );
        let pull = ga.net_args(&GitReq::Pull).unwrap();
        assert_eq!(
            pull,
            [
                "pull",
                "--refmap=",
                EOO,
                "origin",
                "+refs/heads/main:refs/remotes/origin/main"
            ]
        );
        let upstream = ga.net_args(&GitReq::Push { set_upstream: true }).unwrap();
        assert_eq!(
            upstream,
            [
                "push",
                "-u",
                EOO,
                "origin",
                "refs/heads/main:refs/heads/main"
            ]
        );
        // run as proj builds them, with the local transport a shared tree refuses let through for the test
        let run = |args: &[String]| {
            let o = Command::new("git")
                .arg("-C")
                .arg(&a.0)
                .args(["-c", "protocol.file.allow=always"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        write(&a.0, "a.txt", "3\n");
        commit_all(&a.0, "three");
        run(&push);
        assert_eq!(
            rev(&bare.0, "refs/heads/main"),
            rev(&a.0, "main"),
            "main was pushed"
        );
        assert_ne!(
            rev(&bare.0, "refs/heads/release"),
            "",
            "release survived the push"
        );
        run(&fetch);
        assert_eq!(
            rev(&a.0, "refs/heads/release"),
            "",
            "fetch wrote a local branch"
        );
        assert_eq!(
            rev(&a.0, "refs/remotes/origin/release"),
            rev(&bare.0, "refs/heads/release")
        );
        assert_eq!(
            rev(&a.0, "keep"),
            rev(&a.0, "main~2"),
            "fetch moved a local branch"
        );
        run(&pull);
        assert_eq!(
            rev(&a.0, "refs/heads/release"),
            "",
            "pull wrote a local branch"
        );
        // a private tree keeps git's own defaults
        ga.shared = Some(false);
        assert_eq!(
            ga.net_args(&GitReq::Push {
                set_upstream: false
            })
            .unwrap(),
            ["push"]
        );
        assert_eq!(ga.net_args(&GitReq::Pull).unwrap(), ["pull"]);
        assert_eq!(ga.net_args(&GitReq::Fetch).unwrap(), ["fetch", "--prune"]);
    }

    #[test]
    fn reads_never_fetch_the_missing_objects_of_a_partial_clone() {
        if !have_git() {
            return;
        }
        let src = Tmp::new("lazysrc");
        init(&src.0);
        write(&src.0, "f.txt", "hello\n");
        commit_all(&src.0, "one");
        g(&src.0, &["config", "uploadpack.allowFilter", "true"]);
        let url = format!("file://{}", src.0.display());
        let clone = |tag: &str| {
            let c = Tmp::new(tag);
            g(
                &c.0,
                &[
                    "clone",
                    "-q",
                    "--no-checkout",
                    "--filter=blob:none",
                    &url,
                    ".",
                ],
            );
            c
        };
        let missing = |d: &Path| {
            g(d, &["rev-list", "--objects", "--missing=print", "HEAD"])
                .lines()
                .filter(|l| l.starts_with('?'))
                .count()
        };
        // plain git fetches the missing blob over the network to show the commit
        let a = clone("lazya");
        assert_eq!(missing(&a.0), 1);
        g(&a.0, &["show", "HEAD"]);
        assert_eq!(missing(&a.0), 0, "plain git show lazy-fetches");

        let b = clone("lazyb");
        let mut git = Git::new(b.0.clone());
        let _ = git.handle(GitReq::Show { rev: "HEAD".into() });
        let _ = git.handle(GitReq::Diff {
            path: "f.txt".into(),
            staged: true,
            untracked: false,
        });
        assert_eq!(missing(&b.0), 1, "a read fetched over the network");
        let c = git.cmd(Mode::Read, &["show", "HEAD"]).unwrap();
        assert!(
            c.get_envs()
                .any(|(k, v)| k == "GIT_NO_LAZY_FETCH" && v == Some(std::ffi::OsStr::new("1")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_shared_guard_never_follows_links_or_walks_past_its_budget() {
        if !have_git() {
            return;
        }
        let (t, mut git) = repo("walk");
        write(&t.0, "a.txt", "1\n");
        commit_all(&t.0, "init");
        share(&t, &mut git);
        let modules = t.0.join(".git/modules");
        fs::create_dir_all(&modules).unwrap();
        crate::sys::symlink("/", modules.join("x")).unwrap();
        // git itself never walks there, so plain git is unaffected
        g(&t.0, &["status", "--porcelain"]);
        let text = failed_text(git.handle(GitReq::Status));
        assert!(
            text.contains("symbolic link") && text.contains("modules/x"),
            "{text}"
        );
        fs::remove_file(modules.join("x")).unwrap();
        assert!(matches!(git.handle(GitReq::Status), GitResp::Status(_)));

        for i in 0..40 {
            fs::create_dir_all(modules.join(format!("n{i}/step"))).unwrap();
        }
        let dotgit = t.0.join(".git");
        let mut budget = 30;
        let text = git_dir_safe(&t.0, &dotgit, 0, &mut budget)
            .unwrap_err()
            .to_string();
        assert!(
            text.contains("more than") && text.contains("entries"),
            "{text}"
        );
        let mut budget = WALK_BUDGET;
        git_dir_safe(&t.0, &dotgit, 0, &mut budget).unwrap();
        assert!(budget < WALK_BUDGET - 80);

        // a fifo where a config belongs is refused without blocking
        let fifo = modules.join("n0/step/config");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let text = failed_text(git.handle(GitReq::Status));
        assert!(text.contains("not a regular file"), "{text}");
    }
}
