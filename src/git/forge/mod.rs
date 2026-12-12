// pull request forges; GitHub is the only adapter, the trait leaves room for others
pub mod gh;
pub mod github;
pub mod hub;
pub mod model;
pub mod parse;

use super::exec;
use crate::tui::app::msg::Data;
use crossbeam_channel::{Sender, bounded};
use hub::{HubReq, HubResp, Transport};
use model::RunSummary;
use std::{
    ffi::OsStr,
    fmt, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

const QUEUE: usize = 8;
const GH_TIMEOUT: Duration = Duration::from_secs(5);

pub type R<T> = Result<T, ForgeError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForgeError {
    // no credentials; the text says how to get some
    NoToken(String),
    Http(u16, String),
    Transport(String),
    Decode(String),
}

impl fmt::Display for ForgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoToken(t) | Self::Transport(t) | Self::Decode(t) => f.write_str(t),
            Self::Http(code, t) => write!(f, "{t} (HTTP {code})"),
        }
    }
}

impl std::error::Error for ForgeError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Approved,
    ChangesRequested,
    Required,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeable {
    Yes,
    No,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    Pass,
    Fail,
    Pending,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
    pub url: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChecksSummary {
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    pub skipped: u32,
}

impl ChecksSummary {
    pub fn of(checks: &[Check]) -> Self {
        let mut s = Self::default();
        for c in checks {
            match c.state {
                CheckState::Pass => s.passed += 1,
                CheckState::Fail => s.failed += 1,
                CheckState::Pending => s.pending += 1,
                CheckState::Skipped => s.skipped += 1,
            }
        }
        s
    }

    pub fn total(&self) -> u32 {
        self.passed + self.failed + self.pending + self.skipped
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrSummary {
    pub number: u64,
    pub title: String,
    pub state: PrState,
    pub draft: bool,
    pub author: String,
    pub head_ref: String,
    pub base_ref: String,
    pub head_sha: String,
    pub additions: u32,
    pub deletions: u32,
    pub decision: Decision,
    pub approvals: u32,
    pub comments: u32,
    pub mergeable: Mergeable,
    pub checks: ChecksSummary,
    // seconds since the epoch
    pub updated: i64,
    pub url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pub author: String,
    pub verdict: Verdict,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrFile {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeHow {
    Merge,
    Squash,
    Rebase,
}

impl MergeHow {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    pub const ALL: [Self; 3] = [Self::Merge, Self::Squash, Self::Rebase];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewKind {
    Approve,
    Comment,
    RequestChanges,
}

impl ReviewKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Comment => "comment",
            Self::RequestChanges => "request changes",
        }
    }

    pub const ALL: [Self; 3] = [Self::Approve, Self::Comment, Self::RequestChanges];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrDetail {
    pub summary: PrSummary,
    pub body: String,
    pub checks: Vec<Check>,
    pub reviews: Vec<Review>,
    pub files: Vec<PrFile>,
    pub merge_methods: Vec<MergeHow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPr {
    pub title: String,
    pub body: String,
    pub head: String,
    pub base: String,
    pub draft: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrStateFilter {
    #[default]
    Open,
    Closed,
    Merged,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrWho {
    #[default]
    Anyone,
    Mine,
    ReviewRequested,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrFilter {
    pub state: PrStateFilter,
    pub who: PrWho,
}

impl PrFilter {
    // what the list header says, e.g. "open · mine"
    pub fn label(&self) -> String {
        let state = match self.state {
            PrStateFilter::Open => "open",
            PrStateFilter::Closed => "closed",
            PrStateFilter::Merged => "merged",
            PrStateFilter::All => "all",
        };
        match self.who {
            PrWho::Anyone => state.to_owned(),
            PrWho::Mine => format!("{state} · mine"),
            PrWho::ReviewRequested => format!("{state} · review requested"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForgeReq {
    Current {
        branch: String,
    },
    List(PrFilter),
    Detail(u64),
    Create(NewPr),
    Merge {
        n: u64,
        how: MergeHow,
        sha: String,
    },
    Review {
        n: u64,
        kind: ReviewKind,
        body: String,
    },
    // the whole patch of a pull request
    Diff(u64),
    // re-runs the last current, list and detail requests
    Refresh,
    // issues, workflow runs, releases and review threads
    Hub(HubReq),
}

// which way requests reach GitHub
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    // the gh cli
    Gh,
    // proj's own REST and GraphQL client
    Rest,
}

// what the worker chose at start, for the UI and `proj doctor`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendInfo {
    pub backend: Backend,
    pub host: String,
    pub gh_version: Option<String>,
}

impl BackendInfo {
    // short text for panel titles: `gh 2.40.1` or `api`
    pub fn label(&self) -> String {
        match (self.backend, &self.gh_version) {
            (Backend::Gh, Some(v)) => format!("gh {v}"),
            (Backend::Gh, None) => "gh".to_owned(),
            (Backend::Rest, _) => "api".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForgeResp {
    Current(Option<PrSummary>),
    List(Vec<PrSummary>),
    Detail(PrDetail),
    Created(PrSummary),
    Diff(u64, String),
    Done(&'static str),
    // why there is no forge: no credentials or not a supported host
    NoForge(String),
    Failed(String),
    // sent once when the worker starts, before any answer
    Backend(BackendInfo),
    // the newest workflow run of the branch asked about by `Current`
    Latest(Option<RunSummary>),
    Hub(HubResp),
}

pub trait Forge: Send {
    // issues, runs, releases and threads; None for adapters without them
    fn transport(&self) -> Option<&dyn Transport> {
        None
    }

    fn backend(&self) -> Backend {
        Backend::Rest
    }

    fn current(&self, branch: &str) -> R<Option<PrSummary>>;
    fn list(&self, f: &PrFilter) -> R<Vec<PrSummary>>;
    fn detail(&self, n: u64) -> R<PrDetail>;
    fn create(&self, p: &NewPr) -> R<PrSummary>;
    fn merge(&self, n: u64, how: MergeHow, sha: &str) -> R<()>;
    fn review(&self, n: u64, k: ReviewKind, body: &str) -> R<()>;
    fn diff(&self, n: u64) -> R<String>;
    // the ref a pull request's head can be fetched from
    fn pr_ref(&self, n: u64) -> String {
        format!("pull/{n}/head")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteUrl {
    pub host: String,
    pub owner: String,
    pub repo: String,
}

// ssh `git@h:o/r.git`, `ssh://git@h[:port]/o/r.git`, `https://[user@]h/o/r(.git)`
pub fn parse_remote(url: &str) -> Option<RemoteUrl> {
    let url = url.trim();
    let (auth, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => {
            let (a, p) = url.split_once(':')?;
            if a.contains('/') {
                return None;
            }
            (a, p)
        }
    };
    let host = auth.rsplit('@').next()?;
    let host = host.split(':').next()?.to_ascii_lowercase();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut it = path.split('/');
    let (owner, repo) = (it.next()?, it.next()?);
    // both land in api paths and search queries, so nothing beyond a plain name gets through
    if it.next().is_some() || !host_name(&host) || !plain_name(owner) || !plain_name(repo) {
        return None;
    }
    let host = if host == "ssh.github.com" {
        "github.com".to_owned()
    } else {
        host
    };
    Some(RemoteUrl {
        host,
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

fn plain_name(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn host_name(h: &str) -> bool {
    !h.is_empty()
        && h.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn process_env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

// the enterprise host the user named for gh and its tokens
fn named_host(host: &str, env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("GH_HOST").is_some_and(|h| h.trim().eq_ignore_ascii_case(host))
}

pub fn pick(remote_url: &str) -> Option<Box<dyn Forge>> {
    pick_in(remote_url, &process_env)
}

// without gh to vouch for it, an enterprise host is only trusted when GH_HOST names it
fn pick_in(remote_url: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<Box<dyn Forge>> {
    let r = parse_remote(remote_url)?;
    (r.host == "github.com" || named_host(&r.host, env))
        .then(|| Box::new(github::GitHub::new(r)) as Box<dyn Forge>)
}

// like `pick`, but prefers the gh cli when it is installed and signed in to the host. runs gh, so call it off the UI thread
pub fn pick_with(
    remote_url: &str,
    root: &Path,
    program: &OsStr,
    cancel: Arc<AtomicBool>,
) -> Option<(Box<dyn Forge>, BackendInfo)> {
    pick_with_in(remote_url, root, program, cancel, &process_env)
}

fn pick_with_in(
    remote_url: &str,
    root: &Path,
    program: &OsStr,
    cancel: Arc<AtomicBool>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<(Box<dyn Forge>, BackendInfo)> {
    let r = parse_remote(remote_url)?;
    let trusted = r.host == "github.com" || named_host(&r.host, env);
    // gh is only asked about hosts that look like github; asking grants nothing unless gh is signed in there
    if !trusted && !r.host.contains("github") {
        return None;
    }
    let found = gh::detect(program, &r.host, root);
    let info = |backend| BackendInfo {
        backend,
        host: r.host.clone(),
        gh_version: found.version().map(str::to_owned),
    };
    if let gh::Detect::Ready(_) = &found {
        let i = info(Backend::Gh);
        let cli = gh::GhCli::new(program.to_owned(), root.to_owned(), r, cancel);
        return Some((Box::new(cli), i));
    }
    if !trusted {
        return None;
    }
    let i = info(Backend::Rest);
    Some((Box::new(github::GitHub::new(r)), i))
}

// a credential held in memory only; Debug never shows it
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    pub fn new(s: &str) -> Option<Self> {
        let s = s.trim();
        (!s.is_empty()).then(|| Self(s.to_owned()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

// a github.com token never goes to enterprise hosts; an enterprise token only to the GH_HOST host or one gh holds a login for
pub fn resolve_token(
    host: &str,
    env: &dyn Fn(&str) -> Option<String>,
    gh: &dyn Fn(&str) -> Option<String>,
) -> Option<Token> {
    let from_env = |vars: &[&str]| {
        vars.iter()
            .find_map(|v| env(v).and_then(|t| Token::new(&t)))
    };
    let from_gh = || gh(host).and_then(|t| Token::new(&t));
    if host == "github.com" {
        return from_env(&["GH_TOKEN", "GITHUB_TOKEN"]).or_else(from_gh);
    }
    let enterprise = ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"];
    if named_host(host, env) {
        return from_env(&enterprise).or_else(from_gh);
    }
    let signed_in = from_gh()?;
    Some(from_env(&enterprise).unwrap_or(signed_in))
}

pub fn gh_token(host: &str) -> Option<String> {
    let mut c = Command::new("gh");
    c.args(["auth", "token", "--hostname", host])
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1");
    let o = exec::run(&mut c, None, Some(GH_TIMEOUT), &AtomicBool::new(false)).ok()?;
    (o.code == 0).then(|| o.out().trim().to_owned())
}

// rfc 3339 `2024-05-06T07:08:09Z` to epoch seconds
pub fn parse_iso(s: &str) -> Option<i64> {
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.trim_end_matches('Z');
    let time = time.split(['+', '.']).next()?;
    let mut t = time.split(':').map(|p| p.parse::<i64>().ok());
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next().flatten().unwrap_or(0));
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

#[derive(Default)]
struct Memory {
    branch: Option<String>,
    filter: Option<PrFilter>,
    detail: Option<u64>,
}

fn wrap(r: R<ForgeResp>) -> ForgeResp {
    match r {
        Ok(x) => x,
        Err(ForgeError::NoToken(m)) => ForgeResp::NoForge(m),
        Err(e) => ForgeResp::Failed(e.to_string()),
    }
}

fn answer(f: &dyn Forge, mem: &mut Memory, req: ForgeReq) -> Vec<ForgeResp> {
    match req {
        ForgeReq::Current { branch } => {
            let r = wrap(f.current(&branch).map(ForgeResp::Current));
            let ok = matches!(r, ForgeResp::Current(_));
            let latest = if ok {
                f.transport().and_then(|t| hub::latest(t, &branch))
            } else {
                None
            };
            mem.branch = Some(branch);
            std::iter::once(r).chain(latest).collect()
        }
        ForgeReq::Hub(HubReq::Cancel) => Vec::new(),
        ForgeReq::Hub(h) => match f.transport() {
            Some(t) => vec![hub::answer(t, h)],
            None => vec![ForgeResp::NoForge(
                "this forge has no issues, actions or releases".to_owned(),
            )],
        },
        ForgeReq::List(filter) => {
            mem.filter = Some(filter);
            vec![wrap(f.list(&filter).map(ForgeResp::List))]
        }
        ForgeReq::Detail(n) => {
            mem.detail = Some(n);
            vec![wrap(f.detail(n).map(ForgeResp::Detail))]
        }
        ForgeReq::Create(p) => vec![wrap(f.create(&p).map(ForgeResp::Created))],
        ForgeReq::Merge { n, how, sha } => vec![wrap(
            f.merge(n, how, &sha).map(|()| ForgeResp::Done("merge")),
        )],
        ForgeReq::Review { n, kind, body } => {
            vec![wrap(
                f.review(n, kind, &body).map(|()| ForgeResp::Done("review")),
            )]
        }
        ForgeReq::Diff(n) => vec![wrap(f.diff(n).map(|t| ForgeResp::Diff(n, t)))],
        ForgeReq::Refresh => {
            let mut out = Vec::new();
            if let Some(b) = &mem.branch {
                out.extend(answer(
                    f,
                    &mut Memory::default(),
                    ForgeReq::Current { branch: b.clone() },
                ));
            }
            if let Some(filter) = mem.filter {
                out.push(wrap(f.list(&filter).map(ForgeResp::List)));
            }
            if let Some(n) = mem.detail {
                out.push(wrap(f.detail(n).map(ForgeResp::Detail)));
            }
            out
        }
    }
}

// one serial thread per repository; results go to the app as `Data::Forge(generation, resp)`
pub struct ForgeWorker {
    tx: Sender<(u64, ForgeReq)>,
    out: Sender<Data>,
    cancel: Arc<AtomicBool>,
}

impl ForgeWorker {
    // runs gh from the process's current directory; prefer `spawn_at` with the repository root
    pub fn spawn(remote_url: String, out: Sender<Data>) -> io::Result<Self> {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::spawn_at(remote_url, root, out)
    }

    // the backend (gh or the REST client) is chosen on the worker thread, which announces it first
    pub fn spawn_at(remote_url: String, root: PathBuf, out: Sender<Data>) -> io::Result<Self> {
        Self::spawn_gh(remote_url, root, OsStr::new("gh").to_owned(), out)
    }

    pub fn spawn_gh(
        remote_url: String,
        root: PathBuf,
        program: std::ffi::OsString,
        out: Sender<Data>,
    ) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        let why =
            format!("{remote_url} is not a GitHub remote, so pull requests are not available");
        Self::start(
            move || match pick_with(&remote_url, &root, &program, c) {
                Some((f, info)) => (Some(f), why, Some(info)),
                None => (None, why, None),
            },
            cancel,
            out,
        )
    }

    pub fn spawn_with(
        forge: Option<Box<dyn Forge>>,
        why: String,
        out: Sender<Data>,
    ) -> io::Result<Self> {
        Self::start(move || (forge, why, None), Arc::default(), out)
    }

    fn start(
        make: impl FnOnce() -> (Option<Box<dyn Forge>>, String, Option<BackendInfo>) + Send + 'static,
        cancel: Arc<AtomicBool>,
        out: Sender<Data>,
    ) -> io::Result<Self> {
        let (tx, rx) = bounded::<(u64, ForgeReq)>(QUEUE);
        let sink = out.clone();
        thread::Builder::new()
            .name("proj-forge".into())
            .spawn(move || {
                let (forge, why, info) = make();
                if let Some(i) = info
                    && sink.send(Data::Forge(0, ForgeResp::Backend(i))).is_err()
                {
                    return;
                }
                let mut mem = Memory::default();
                for (generation, req) in rx {
                    let resps = match &forge {
                        Some(f) => answer(f.as_ref(), &mut mem, req),
                        None => vec![ForgeResp::NoForge(why.clone())],
                    };
                    for r in resps {
                        if sink.send(Data::Forge(generation, r)).is_err() {
                            return;
                        }
                    }
                }
            })?;
        Ok(Self { tx, out, cancel })
    }

    pub fn send(&self, generation: u64, req: ForgeReq) {
        if req == ForgeReq::Hub(HubReq::Cancel) {
            self.cancel.store(true, Ordering::Relaxed);
            return;
        }
        if self.tx.try_send((generation, req)).is_err() {
            let busy = ForgeResp::Failed("too many forge requests are waiting".to_owned());
            let _ = self.out.try_send(Data::Forge(generation, busy));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashMap};

    fn url(s: &str) -> Option<(String, String, String)> {
        parse_remote(s).map(|r| (r.host, r.owner, r.repo))
    }

    fn t(h: &str, o: &str, r: &str) -> Option<(String, String, String)> {
        Some((h.into(), o.into(), r.into()))
    }

    #[test]
    fn remote_urls_parse_in_every_common_shape() {
        assert_eq!(
            url("git@github.com:acme/app.git"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("git@github.com:acme/app"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("https://github.com/acme/app.git"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("https://github.com/acme/app/"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("https://user:pw@GitHub.com/acme/app"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("ssh://git@github.com/acme/app.git"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("ssh://git@ssh.github.com:443/acme/app.git"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("git://github.com/acme/app.git"),
            t("github.com", "acme", "app")
        );
        assert_eq!(
            url("https://ghe.corp.example/acme/app.git"),
            t("ghe.corp.example", "acme", "app")
        );
    }

    #[test]
    fn local_paths_and_malformed_urls_do_not_parse() {
        for bad in [
            "/srv/git/app.git",
            "file:///srv/git/app.git",
            "",
            "https://github.com/acme",
            "https://github.com/a/b/c",
            "git@github.com:app",
        ] {
            assert_eq!(parse_remote(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_github_com_and_the_named_enterprise_host_get_an_adapter() {
        let none = env_of(&[]);
        assert!(pick_in("git@github.com:a/b.git", &none).is_some());
        assert!(pick_in("https://github.example.com/a/b", &none).is_none());
        assert!(pick_in("https://evil-github.example/a/b", &none).is_none());
        assert!(pick_in("git@gitlab.com:a/b.git", &none).is_none());
        assert!(pick_in("/tmp/bare", &none).is_none());
        let named = env_of(&[("GH_HOST", "GitHub.Example.com")]);
        assert!(pick_in("https://github.example.com/a/b", &named).is_some());
        assert!(pick_in("https://other.example/a/b", &named).is_none());
    }

    #[test]
    fn owner_and_repo_are_plain_names() {
        for bad in [
            "https://github.com/../r",
            "https://github.com/o/..",
            "https://github.com/./r",
            "https://github.com/o/r?x=1",
            "https://github.com/o/r#frag",
            "https://github.com/o%2F/r",
            "git@github.com:o/r is:public",
            "git@github.com:o/r+repo:x/y",
            "https://github.com/o/.git",
            "https://-oproxy/o/r",
            "https://gith ub.com/o/r",
        ] {
            assert_eq!(parse_remote(bad), None, "{bad}");
        }
        assert_eq!(
            url("git@github.com:my-org/my_repo.v2.git"),
            t("github.com", "my-org", "my_repo.v2")
        );
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn token_order_is_gh_token_then_github_token_then_the_gh_cli() {
        let gh_calls = RefCell::new(0);
        let gh = |_: &str| {
            *gh_calls.borrow_mut() += 1;
            Some("from-gh".to_owned())
        };
        let both = env_of(&[("GH_TOKEN", "a"), ("GITHUB_TOKEN", "b")]);
        assert_eq!(
            resolve_token("github.com", &both, &gh).unwrap().expose(),
            "a"
        );
        let second = env_of(&[("GITHUB_TOKEN", " b \n")]);
        assert_eq!(
            resolve_token("github.com", &second, &gh).unwrap().expose(),
            "b"
        );
        assert_eq!(*gh_calls.borrow(), 0);
        let none = env_of(&[("GH_TOKEN", "  ")]);
        assert_eq!(
            resolve_token("github.com", &none, &gh).unwrap().expose(),
            "from-gh"
        );
        assert_eq!(*gh_calls.borrow(), 1);
    }

    #[test]
    fn no_credentials_anywhere_means_no_token() {
        let none = env_of(&[]);
        assert!(resolve_token("github.com", &none, &|_| None).is_none());
        assert!(resolve_token("github.com", &none, &|_| Some(" \n".into())).is_none());
    }

    #[test]
    fn enterprise_hosts_ignore_the_github_com_token() {
        let env = env_of(&[
            ("GH_TOKEN", "dotcom"),
            ("GH_ENTERPRISE_TOKEN", "corp"),
            ("GH_HOST", "ghe.example"),
        ]);
        assert_eq!(
            resolve_token("ghe.example", &env, &|_| None)
                .unwrap()
                .expose(),
            "corp"
        );
        let only_dotcom = env_of(&[("GH_TOKEN", "dotcom"), ("GH_HOST", "ghe.example")]);
        assert!(resolve_token("ghe.example", &only_dotcom, &|_| None).is_none());
    }

    #[test]
    fn the_enterprise_token_only_goes_to_a_host_named_by_gh_host_or_signed_in_with_gh() {
        let env = env_of(&[
            ("GH_ENTERPRISE_TOKEN", "corp"),
            ("GITHUB_ENTERPRISE_TOKEN", "corp2"),
        ]);
        assert!(resolve_token("github.attacker.example", &env, &|_| None).is_none());
        assert!(resolve_token("ghe.example", &env, &|_| None).is_none());
        let gh_knows = |h: &str| (h == "ghe.example").then(|| "gh-corp".to_owned());
        assert_eq!(
            resolve_token("ghe.example", &env, &gh_knows)
                .unwrap()
                .expose(),
            "corp"
        );
        assert!(resolve_token("github.attacker.example", &env, &gh_knows).is_none());
        let only_gh = env_of(&[]);
        assert_eq!(
            resolve_token("ghe.example", &only_gh, &gh_knows)
                .unwrap()
                .expose(),
            "gh-corp"
        );
        let named = env_of(&[("GH_ENTERPRISE_TOKEN", "corp"), ("GH_HOST", "ghe.example")]);
        assert_eq!(
            resolve_token("ghe.example", &named, &|_| None)
                .unwrap()
                .expose(),
            "corp"
        );
        assert!(resolve_token("github.attacker.example", &named, &|_| None).is_none());
    }

    #[test]
    fn a_token_never_shows_in_debug_output() {
        let t = Token::new("ghp_secret123").unwrap();
        assert!(!format!("{t:?}").contains("secret"));
        assert!(!format!("{:?}", Some(&t)).contains("secret"));
    }

    #[test]
    fn iso_times_convert_to_epoch_seconds() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(parse_iso("2024-02-29T12:30:15Z"), Some(1_709_209_815));
        assert_eq!(parse_iso("2023-12-31T23:59:59+00:00"), Some(1_704_067_199));
        assert_eq!(parse_iso("junk"), None);
    }

    #[test]
    fn filter_labels_read_like_the_list_header() {
        assert_eq!(PrFilter::default().label(), "open");
        let f = PrFilter {
            state: PrStateFilter::Merged,
            who: PrWho::Mine,
        };
        assert_eq!(f.label(), "merged · mine");
        let f = PrFilter {
            state: PrStateFilter::Open,
            who: PrWho::ReviewRequested,
        };
        assert_eq!(f.label(), "open · review requested");
    }

    #[test]
    fn check_counts_add_up() {
        let c = |s| Check {
            name: "x".into(),
            state: s,
            url: None,
        };
        let sum = ChecksSummary::of(&[
            c(CheckState::Pass),
            c(CheckState::Pass),
            c(CheckState::Fail),
            c(CheckState::Pending),
            c(CheckState::Skipped),
        ]);
        assert_eq!(
            (
                sum.passed,
                sum.failed,
                sum.pending,
                sum.skipped,
                sum.total()
            ),
            (2, 1, 1, 1, 5)
        );
    }

    pub fn sample(n: u64) -> PrSummary {
        PrSummary {
            number: n,
            title: format!("pr {n}"),
            state: PrState::Open,
            draft: false,
            author: "ana".into(),
            head_ref: "feat".into(),
            base_ref: "main".into(),
            head_sha: "abc".into(),
            additions: 1,
            deletions: 2,
            decision: Decision::None,
            approvals: 0,
            comments: 0,
            mergeable: Mergeable::Unknown,
            checks: ChecksSummary::default(),
            updated: 0,
            url: format!("https://github.com/a/b/pull/{n}"),
        }
    }

    struct Fake {
        calls: RefCell<Vec<String>>,
        fail: bool,
    }

    impl Forge for Fake {
        fn current(&self, b: &str) -> R<Option<PrSummary>> {
            self.calls.borrow_mut().push(format!("current {b}"));
            if self.fail {
                return Err(ForgeError::NoToken("no token".into()));
            }
            Ok(Some(sample(1)))
        }
        fn list(&self, f: &PrFilter) -> R<Vec<PrSummary>> {
            self.calls.borrow_mut().push(format!("list {}", f.label()));
            Ok(vec![sample(1), sample(2)])
        }
        fn detail(&self, n: u64) -> R<PrDetail> {
            self.calls.borrow_mut().push(format!("detail {n}"));
            Err(ForgeError::Http(404, "not found".into()))
        }
        fn create(&self, _: &NewPr) -> R<PrSummary> {
            Ok(sample(9))
        }
        fn merge(&self, n: u64, how: MergeHow, sha: &str) -> R<()> {
            self.calls
                .borrow_mut()
                .push(format!("merge {n} {} {sha}", how.label()));
            Ok(())
        }
        fn review(&self, _: u64, _: ReviewKind, _: &str) -> R<()> {
            Ok(())
        }
        fn diff(&self, _: u64) -> R<String> {
            Ok("diff".into())
        }
    }

    #[test]
    fn answers_map_errors_to_no_forge_and_failed() {
        let f = Fake {
            calls: RefCell::new(Vec::new()),
            fail: true,
        };
        let mut mem = Memory::default();
        let r = answer(
            &f,
            &mut mem,
            ForgeReq::Current {
                branch: "feat".into(),
            },
        );
        assert_eq!(r, vec![ForgeResp::NoForge("no token".into())]);
        let r = answer(&f, &mut mem, ForgeReq::Detail(3));
        assert_eq!(r, vec![ForgeResp::Failed("not found (HTTP 404)".into())]);
        let r = answer(
            &f,
            &mut mem,
            ForgeReq::Merge {
                n: 3,
                how: MergeHow::Squash,
                sha: "abc".into(),
            },
        );
        assert_eq!(r, vec![ForgeResp::Done("merge")]);
        assert_eq!(f.calls.borrow().last().unwrap(), "merge 3 squash abc");
        assert_eq!(
            answer(&f, &mut mem, ForgeReq::Diff(3)),
            vec![ForgeResp::Diff(3, "diff".into())]
        );
    }

    #[test]
    fn refresh_repeats_what_was_asked_before() {
        let f = Fake {
            calls: RefCell::new(Vec::new()),
            fail: false,
        };
        let mut mem = Memory::default();
        assert!(answer(&f, &mut mem, ForgeReq::Refresh).is_empty());
        answer(
            &f,
            &mut mem,
            ForgeReq::Current {
                branch: "feat".into(),
            },
        );
        answer(&f, &mut mem, ForgeReq::List(PrFilter::default()));
        answer(&f, &mut mem, ForgeReq::Detail(2));
        f.calls.borrow_mut().clear();
        let r = answer(&f, &mut mem, ForgeReq::Refresh);
        assert_eq!(r.len(), 3);
        assert!(matches!(r[0], ForgeResp::Current(Some(_))));
        assert!(matches!(r[1], ForgeResp::List(ref l) if l.len() == 2));
        assert!(matches!(r[2], ForgeResp::Failed(_)));
        assert_eq!(
            *f.calls.borrow(),
            vec!["current feat", "list open", "detail 2"]
        );
    }

    #[test]
    fn a_remote_without_an_adapter_answers_no_forge_for_everything() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let w = ForgeWorker::spawn("/srv/git/app.git".into(), tx).unwrap();
        w.send(5, ForgeReq::List(PrFilter::default()));
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Data::Forge(5, ForgeResp::NoForge(why)) => assert!(why.contains("/srv/git/app.git")),
            _ => panic!("unexpected answer"),
        }
    }

    #[cfg(unix)]
    use gh::tests::{Dir, fake_gh};

    #[cfg(unix)]
    fn pick_of(program: &Path, d: &Dir) -> Option<(Box<dyn Forge>, BackendInfo)> {
        pick_with(
            "git@github.com:o/r.git",
            &d.0,
            program.as_os_str(),
            Arc::default(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_signed_in_gh_is_preferred_and_anything_else_falls_back_to_the_rest_client() {
        let d = Dir::new();
        let ready = fake_gh(&d, 0, &[]);
        let (f, info) = pick_of(&ready, &d).unwrap();
        assert_eq!(
            (f.backend(), info.backend, info.label().as_str()),
            (Backend::Gh, Backend::Gh, "gh 2.40.1")
        );
        assert!(f.transport().is_some());
        let d2 = Dir::new();
        let out = fake_gh(&d2, 1, &[]);
        let (f, info) = pick_of(&out, &d2).unwrap();
        assert_eq!(
            (
                f.backend(),
                info.label().as_str(),
                info.gh_version.as_deref()
            ),
            (Backend::Rest, "api", Some("2.40.1"))
        );
        assert!(f.transport().is_some());
        let (f, info) = pick_of(Path::new("proj-no-such-gh"), &d).unwrap();
        assert_eq!((f.backend(), info.gh_version), (Backend::Rest, None));
        assert!(
            pick_with(
                "git@gitlab.com:o/r.git",
                &d.0,
                OsStr::new("gh"),
                Arc::default()
            )
            .is_none()
        );
        assert_eq!(info.host, "github.com");
    }

    #[cfg(unix)]
    #[test]
    fn an_enterprise_host_needs_gh_signed_in_there_or_gh_host() {
        let none = env_of(&[]);
        let remote = "git@github.corp.example:o/r.git";
        let d = Dir::new();
        let ready = fake_gh(&d, 0, &[]);
        let (f, _) = pick_with_in(remote, &d.0, ready.as_os_str(), Arc::default(), &none).unwrap();
        assert_eq!(f.backend(), Backend::Gh);
        let d2 = Dir::new();
        let out = fake_gh(&d2, 1, &[]);
        assert!(pick_with_in(remote, &d2.0, out.as_os_str(), Arc::default(), &none).is_none());
        let named = env_of(&[("GH_HOST", "github.corp.example")]);
        let (f, _) = pick_with_in(remote, &d2.0, out.as_os_str(), Arc::default(), &named).unwrap();
        assert_eq!(f.backend(), Backend::Rest);
    }

    #[cfg(unix)]
    #[test]
    fn the_worker_announces_its_backend_first_and_answers_hub_requests_through_gh() {
        let d = Dir::new();
        let issues = r#"{"data":{"search":{"nodes":[{"number":2,"title":"t","state":"OPEN"}]}}}"#;
        let program = fake_gh(&d, 0, &[("graphql", issues)]);
        let (tx, rx) = crossbeam_channel::bounded(8);
        let w = ForgeWorker::spawn_gh(
            "git@github.com:o/r.git".into(),
            d.0.clone(),
            program.into_os_string(),
            tx,
        )
        .unwrap();
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Data::Forge(0, ForgeResp::Backend(i)) => assert_eq!(i.backend, Backend::Gh),
            _ => panic!("the backend comes first"),
        }
        w.send(3, ForgeReq::Hub(HubReq::Issues(model::IssueView::Open)));
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Data::Forge(3, ForgeResp::Hub(HubResp::Issues(_, l))) => assert_eq!(l.len(), 1),
            _ => panic!("unexpected answer"),
        }
        w.send(4, ForgeReq::Hub(HubReq::Cancel));
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "cancel is never queued and never answered"
        );
    }

    #[test]
    fn current_also_reports_the_latest_run_when_the_forge_has_a_transport() {
        struct T(RemoteUrl);
        impl Transport for T {
            fn repo(&self) -> &RemoteUrl {
                &self.0
            }
            fn graphql(&self, _: &str, _: serde_json::Value) -> R<serde_json::Value> {
                Ok(serde_json::json!({"repository":{"pullRequests":{"nodes":[]}}}))
            }
            fn rest(
                &self,
                _: hub::Method,
                _: &str,
                _: &str,
                _: Option<&serde_json::Value>,
            ) -> R<String> {
                Ok(r#"{"workflow_runs":[{"id":7,"status":"in_progress"}]}"#.to_owned())
            }
        }
        struct G(T);
        impl Forge for G {
            fn current(&self, b: &str) -> R<Option<PrSummary>> {
                self.0
                    .graphql("", serde_json::json!({ "b": b }))
                    .map(|_| None)
            }
            fn list(&self, _: &PrFilter) -> R<Vec<PrSummary>> {
                Ok(Vec::new())
            }
            fn detail(&self, _: u64) -> R<PrDetail> {
                Err(ForgeError::Http(404, "x".into()))
            }
            fn create(&self, _: &NewPr) -> R<PrSummary> {
                Err(ForgeError::Http(404, "x".into()))
            }
            fn merge(&self, _: u64, _: MergeHow, _: &str) -> R<()> {
                Ok(())
            }
            fn review(&self, _: u64, _: ReviewKind, _: &str) -> R<()> {
                Ok(())
            }
            fn diff(&self, _: u64) -> R<String> {
                Ok(String::new())
            }
            fn transport(&self) -> Option<&dyn Transport> {
                Some(&self.0)
            }
        }
        let g = G(T(RemoteUrl {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
        }));
        let mut mem = Memory::default();
        let r = answer(
            &g,
            &mut mem,
            ForgeReq::Current {
                branch: "feat".into(),
            },
        );
        assert_eq!(r.len(), 2);
        assert!(matches!(r[0], ForgeResp::Current(None)));
        assert!(matches!(&r[1], ForgeResp::Latest(Some(run)) if run.id == 7 && run.active()));
        let again = answer(&g, &mut mem, ForgeReq::Refresh);
        assert_eq!(again.len(), 2, "a refresh repeats the latest run lookup");
    }
}
