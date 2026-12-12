// the gh cli as a backend: `gh api` and `gh api graphql` for JSON, `gh run` for logs and re-runs
use super::github::{
    Q_CURRENT, Q_DETAIL, Q_LIST, create_body, error_message, graphql_data, merge_body,
    parse_detail, parse_rest_pr, parse_summary, review_body, search_text, with_fields,
};
use super::hub::{ACCEPT_JSON, Method, Transport};
use super::model::RunAct;
use super::{
    Backend, Forge, ForgeError, MergeHow, NewPr, PrDetail, PrFilter, PrSummary, R, RemoteUrl,
    ReviewKind,
};
use crate::git::{GitError, exec};
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const CALL_TIMEOUT: Duration = Duration::from_secs(45);
const API_VERSION: &str = "2022-11-28";
const SIGN_IN: &str = "run gh auth login, or set GH_TOKEN";

// what `gh` is on this machine
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detect {
    Missing,
    // installed, but not signed in to the host; carries the gh version
    SignedOut(String),
    Ready(String),
}

impl Detect {
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Missing => None,
            Self::SignedOut(v) | Self::Ready(v) => Some(v),
        }
    }
}

// `gh version 2.40.1 (2024-01-09)` to `2.40.1`
pub fn parse_version(text: &str) -> Option<String> {
    let line = text.lines().find(|l| l.starts_with("gh version "))?;
    line.split_whitespace().nth(2).map(str::to_owned)
}

fn base_command(program: &OsStr, root: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(root)
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_SPINNER_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .env("PAGER", "cat")
        .env_remove("CLICOLOR_FORCE");
    c
}

// is gh installed, and does `gh auth status --hostname` accept the host; never prints or reads a token
pub fn detect(program: &OsStr, host: &str, root: &Path) -> Detect {
    let no = AtomicBool::new(false);
    let mut v = base_command(program, root);
    v.arg("--version");
    let version = match exec::run(&mut v, None, Some(PROBE_TIMEOUT), &no) {
        Ok(o) if o.code == 0 => parse_version(&o.out()).unwrap_or_else(|| "unknown".to_owned()),
        _ => return Detect::Missing,
    };
    let mut a = base_command(program, root);
    a.args(["auth", "status", "--hostname", host]);
    match exec::run(&mut a, None, Some(PROBE_TIMEOUT), &no) {
        Ok(o) if o.code == 0 => Detect::Ready(version),
        _ => Detect::SignedOut(version),
    }
}

fn map_exec(e: GitError) -> ForgeError {
    match e {
        GitError::Spawn(m) => ForgeError::Transport(format!("cannot run gh: {m}")),
        GitError::Timeout => ForgeError::Transport("gh did not answer in time".to_owned()),
        GitError::Cancelled => ForgeError::Transport("cancelled".to_owned()),
        other => ForgeError::Transport(other.to_string()),
    }
}

fn http_code(text: &str) -> Option<u16> {
    let at = text.find("HTTP ")? + 5;
    text[at..].get(..3)?.parse().ok()
}

fn failure(o: &exec::Output) -> ForgeError {
    let err = o.err();
    let low = err.to_lowercase();
    if low.contains("gh auth login")
        || low.contains("not logged in")
        || low.contains("authentication required")
    {
        return ForgeError::NoToken(SIGN_IN.to_owned());
    }
    let body = o.out();
    let msg = if body.trim_start().starts_with('{') {
        error_message(&body)
    } else {
        let first = err
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        if first.is_empty() {
            format!("gh failed (exit {})", o.code)
        } else {
            first.chars().take(300).collect()
        }
    };
    match http_code(&err) {
        Some(code) => ForgeError::Http(code, msg),
        None => ForgeError::Transport(msg),
    }
}

pub struct GhCli {
    program: OsString,
    root: PathBuf,
    remote: RemoteUrl,
    cancel: Arc<AtomicBool>,
}

impl GhCli {
    pub fn new(
        program: OsString,
        root: PathBuf,
        remote: RemoteUrl,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            program,
            root,
            remote,
            cancel,
        }
    }

    fn command(&self, args: &[String]) -> Command {
        let mut c = base_command(&self.program, &self.root);
        c.args(args).env(
            "GH_REPO",
            format!(
                "{}/{}/{}",
                self.remote.host, self.remote.owner, self.remote.repo
            ),
        );
        if self.remote.host != "github.com" {
            c.env("GH_HOST", &self.remote.host);
        }
        c
    }

    fn exec(&self, args: &[String], stdin: Option<Vec<u8>>) -> R<exec::Output> {
        let mut c = self.command(args);
        self.cancel.store(false, Ordering::Relaxed);
        exec::run(&mut c, stdin, Some(CALL_TIMEOUT), &self.cancel).map_err(map_exec)
    }

    // the arguments of `gh api`; a body travels on stdin
    pub fn api_args(&self, method: Method, path: &str, accept: &str, body: bool) -> Vec<String> {
        let mut a: Vec<String> = [
            "api",
            "--hostname",
            self.remote.host.as_str(),
            "-X",
            method.as_str(),
            "-H",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        a.push(format!("Accept: {accept}"));
        a.push("-H".to_owned());
        a.push(format!("X-GitHub-Api-Version: {API_VERSION}"));
        if body {
            a.extend(
                ["-H", "Content-Type: application/json", "--input", "-"]
                    .iter()
                    .map(|s| (*s).to_owned()),
            );
        }
        a.push(path.to_owned());
        a
    }

    fn api(
        &self,
        method: Method,
        path: &str,
        accept: &str,
        body: Option<&Value>,
    ) -> R<exec::Output> {
        let args = self.api_args(method, path, accept, body.is_some());
        self.exec(&args, body.map(|b| b.to_string().into_bytes()))
    }
}

impl Transport for GhCli {
    fn repo(&self) -> &RemoteUrl {
        &self.remote
    }

    fn graphql(&self, query: &str, vars: Value) -> R<Value> {
        let body = json!({ "query": query, "variables": vars });
        let o = self.api(Method::Post, "graphql", ACCEPT_JSON, Some(&body))?;
        let text = o.out();
        // gh exits 1 when the answer carries errors, but the body still holds the data
        if o.code != 0 && !text.trim_start().starts_with('{') {
            return Err(failure(&o));
        }
        graphql_data(&text)
    }

    fn rest(&self, method: Method, path: &str, accept: &str, body: Option<&Value>) -> R<String> {
        let o = self.api(method, path, accept, body)?;
        if o.code == 0 {
            Ok(o.out())
        } else {
            Err(failure(&o))
        }
    }

    fn job_log(&self, run: u64, job: u64, failed_only: bool) -> R<String> {
        let flag = if failed_only { "--log-failed" } else { "--log" };
        let args: Vec<String> = [
            "run",
            "view",
            &run.to_string(),
            "--job",
            &job.to_string(),
            flag,
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let o = self.exec(&args, None)?;
        if o.code == 0 {
            Ok(o.out())
        } else {
            Err(failure(&o))
        }
    }

    fn run_act(&self, run: u64, act: RunAct) -> R<()> {
        let id = run.to_string();
        let mut args: Vec<String> = vec!["run".to_owned()];
        match act {
            RunAct::Rerun => args.extend(["rerun".to_owned(), id]),
            RunAct::RerunFailed => args.extend(["rerun".to_owned(), id, "--failed".to_owned()]),
            RunAct::Cancel => args.extend(["cancel".to_owned(), id]),
        }
        let o = self.exec(&args, None)?;
        if o.code == 0 {
            Ok(())
        } else {
            Err(failure(&o))
        }
    }
}

impl Forge for GhCli {
    fn current(&self, branch: &str) -> R<Option<PrSummary>> {
        let vars = json!({ "o": self.remote.owner, "r": self.remote.repo, "b": branch });
        let data = self.graphql(&with_fields(Q_CURRENT), vars)?;
        Ok(data["repository"]["pullRequests"]["nodes"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(parse_summary))
    }

    fn list(&self, f: &PrFilter) -> R<Vec<PrSummary>> {
        let q = search_text(&self.remote.owner, &self.remote.repo, f);
        let data = self.graphql(&with_fields(Q_LIST), json!({ "q": q }))?;
        Ok(data["search"]["nodes"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_summary).collect())
            .unwrap_or_default())
    }

    fn detail(&self, n: u64) -> R<PrDetail> {
        let vars = json!({ "o": self.remote.owner, "r": self.remote.repo, "n": n });
        let data = self.graphql(&with_fields(Q_DETAIL), vars)?;
        parse_detail(&data)
            .ok_or_else(|| ForgeError::Http(404, format!("pull request #{n} was not found")))
    }

    fn create(&self, p: &NewPr) -> R<PrSummary> {
        let path = format!("repos/{}/{}/pulls", self.remote.owner, self.remote.repo);
        let text = self.rest(Method::Post, &path, ACCEPT_JSON, Some(&create_body(p)))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ForgeError::Decode(format!("unexpected GitHub response: {e}")))?;
        parse_rest_pr(&v).ok_or_else(|| {
            ForgeError::Decode("GitHub did not return the new pull request".to_owned())
        })
    }

    fn merge(&self, n: u64, how: MergeHow, sha: &str) -> R<()> {
        let path = format!(
            "repos/{}/{}/pulls/{n}/merge",
            self.remote.owner, self.remote.repo
        );
        self.rest(Method::Put, &path, ACCEPT_JSON, Some(&merge_body(how, sha)))
            .map(|_| ())
    }

    fn review(&self, n: u64, k: ReviewKind, body: &str) -> R<()> {
        let path = format!(
            "repos/{}/{}/pulls/{n}/reviews",
            self.remote.owner, self.remote.repo
        );
        self.rest(
            Method::Post,
            &path,
            ACCEPT_JSON,
            Some(&review_body(k, body)),
        )
        .map(|_| ())
    }

    fn diff(&self, n: u64) -> R<String> {
        let path = format!("repos/{}/{}/pulls/{n}", self.remote.owner, self.remote.repo);
        self.rest(Method::Get, &path, "application/vnd.github.v3.diff", None)
    }

    fn transport(&self) -> Option<&dyn Transport> {
        Some(self)
    }

    fn backend(&self) -> Backend {
        Backend::Gh
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::git::forge::{
        ForgeResp, PrStateFilter, PrWho,
        hub::{HubReq, HubResp, answer},
        model::IssueView,
    };
    use std::{fs, sync::atomic::AtomicU32};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    pub struct Dir(pub PathBuf);

    impl Default for Dir {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Dir {
        pub fn new() -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("proj-gh-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        pub fn log(&self) -> String {
            fs::read_to_string(self.0.join("log")).unwrap_or_default()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // fake `gh`: logs `args<TAB>stdin`, answers other calls with the first fixture whose pattern occurs in the args
    // a shell script standing in for gh, so only where scripts run as programs
    #[cfg(unix)]
    pub fn fake_gh(dir: &Dir, auth: i32, fixtures: &[(&str, &str)]) -> PathBuf {
        let mut arms = String::new();
        for (i, (pat, json)) in fixtures.iter().enumerate() {
            let f = dir.0.join(format!("fx{i}.json"));
            fs::write(&f, json).unwrap();
            arms.push_str(&format!("  *'{pat}'*) cat '{}'; exit 0;;\n", f.display()));
        }
        let script = format!(
            "#!/bin/sh\nbody=$(cat)\nprintf '%s\\t%s\\n' \"$*\" \"$body\" >> '{log}'\n\
             case \"$*\" in\n  '--version') echo 'gh version 2.40.1 (2024-01-09)'; exit 0;;\n  'auth status'*) exit {auth};;\n{arms}  *) echo 'gh: Not Found (HTTP 404)' >&2; exit 1;;\nesac\n",
            log = dir.0.join("log").display()
        );
        let p = dir.0.join("gh");
        fs::write(&p, script).unwrap();
        crate::sys::chmod(&p, 0o755).unwrap();
        p
    }

    pub fn remote() -> RemoteUrl {
        RemoteUrl {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
        }
    }

    fn cli(dir: &Dir, program: PathBuf) -> GhCli {
        GhCli::new(
            program.into_os_string(),
            dir.0.clone(),
            remote(),
            Arc::default(),
        )
    }

    #[test]
    fn versions_parse_from_the_first_line() {
        assert_eq!(
            parse_version("gh version 2.40.1 (2024-01-09)\nhttps://github.com/cli/cli\n")
                .as_deref(),
            Some("2.40.1")
        );
        assert_eq!(parse_version("nope"), None);
    }

    #[cfg(unix)]
    #[test]
    fn detection_tells_missing_signed_out_and_ready_apart() {
        let d = Dir::new();
        let ready = fake_gh(&d, 0, &[]);
        assert_eq!(
            detect(ready.as_os_str(), "github.com", &d.0),
            Detect::Ready("2.40.1".into())
        );
        assert!(
            d.log().contains("auth status --hostname github.com"),
            "{}",
            d.log()
        );
        let d2 = Dir::new();
        let out = fake_gh(&d2, 1, &[]);
        let r = detect(out.as_os_str(), "github.com", &d2.0);
        assert_eq!(r, Detect::SignedOut("2.40.1".into()));
        assert_eq!(r.version(), Some("2.40.1"));
        assert_eq!(
            detect(OsStr::new("proj-no-such-gh"), "github.com", &d.0),
            Detect::Missing
        );
    }

    #[test]
    fn api_arguments_name_the_host_method_headers_and_body() {
        let d = Dir::new();
        let c = cli(&d, PathBuf::from("gh"));
        assert_eq!(
            c.api_args(
                Method::Get,
                "repos/o/r/issues?state=open",
                ACCEPT_JSON,
                false
            ),
            [
                "api",
                "--hostname",
                "github.com",
                "-X",
                "GET",
                "-H",
                "Accept: application/vnd.github+json",
                "-H",
                "X-GitHub-Api-Version: 2022-11-28",
                "repos/o/r/issues?state=open"
            ]
        );
        let post = c.api_args(Method::Post, "graphql", ACCEPT_JSON, true);
        assert_eq!(
            &post[post.len() - 5..],
            [
                "-H",
                "Content-Type: application/json",
                "--input",
                "-",
                "graphql"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn graphql_goes_through_gh_api_with_the_body_on_stdin() {
        let d = Dir::new();
        let p = fake_gh(
            &d,
            0,
            &[("graphql", r#"{"data":{"viewer":{"login":"zak"}}}"#)],
        );
        let c = cli(&d, p);
        let data = c
            .graphql("query { viewer { login } }", json!({"a": 1}))
            .unwrap();
        assert_eq!(data["viewer"]["login"], "zak");
        let log = d.log();
        assert!(
            log.starts_with("api --hostname github.com -X POST"),
            "{log}"
        );
        assert!(log.contains("--input - graphql\t"), "{log}");
        assert!(
            log.contains(r#""query":"query { viewer { login } }""#)
                && log.contains(r#""variables":{"a":1}"#),
            "{log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rest_calls_use_the_path_and_report_failures_from_stderr() {
        let d = Dir::new();
        let p = fake_gh(&d, 0, &[("actions/runs", r#"{"workflow_runs":[]}"#)]);
        let c = cli(&d, p);
        assert_eq!(
            c.rest(
                Method::Get,
                "repos/o/r/actions/runs?per_page=1",
                ACCEPT_JSON,
                None
            )
            .unwrap(),
            r#"{"workflow_runs":[]}"#
        );
        let e = c
            .rest(Method::Get, "repos/o/r/nothing", ACCEPT_JSON, None)
            .unwrap_err();
        assert_eq!(e, ForgeError::Http(404, "gh: Not Found (HTTP 404)".into()));
    }

    #[cfg(unix)]
    #[test]
    fn logs_and_run_actions_use_the_porcelain_with_the_repo_in_the_environment() {
        let d = Dir::new();
        let p = fake_gh(
            &d,
            0,
            &[
                ("run view", "build\tTest\t2024-05-06T07:00:00Z hello\n"),
                ("run ", ""),
            ],
        );
        let c = cli(&d, p);
        assert!(c.job_log(9, 4, false).unwrap().contains("hello"));
        c.job_log(9, 4, true).unwrap();
        c.run_act(9, RunAct::RerunFailed).unwrap();
        c.run_act(9, RunAct::Rerun).unwrap();
        c.run_act(9, RunAct::Cancel).unwrap();
        let log = d.log();
        for want in [
            "run view 9 --job 4 --log\t",
            "run view 9 --job 4 --log-failed\t",
            "run rerun 9 --failed\t",
            "run rerun 9\t",
            "run cancel 9\t",
        ] {
            assert!(log.contains(want), "{want} in {log}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn hub_requests_run_through_gh_and_parse() {
        let d = Dir::new();
        let issues = r#"{"data":{"search":{"nodes":[{"number":2,"title":"t","state":"OPEN"}]}}}"#;
        let p = fake_gh(&d, 0, &[("graphql", issues)]);
        let c = cli(&d, p);
        let r = answer(&c, HubReq::Issues(IssueView::Open));
        assert!(
            matches!(r, ForgeResp::Hub(HubResp::Issues(_, ref l)) if l.len() == 1),
            "{r:?}"
        );
        assert!(d.log().contains("is:issue is:open sort:updated-desc"));
    }

    #[cfg(unix)]
    #[test]
    fn pull_request_lookups_use_the_same_queries() {
        let d = Dir::new();
        let list = r#"{"data":{"search":{"nodes":[{"number":4,"title":"t","state":"OPEN"}]}}}"#;
        let p = fake_gh(&d, 0, &[("graphql", list)]);
        let c = cli(&d, p);
        let f = PrFilter {
            state: PrStateFilter::Open,
            who: PrWho::Mine,
        };
        assert_eq!(c.list(&f).unwrap()[0].number, 4);
        assert!(d.log().contains("author:@me"));
        assert_eq!(c.backend(), Backend::Gh);
    }

    #[cfg(unix)]
    #[test]
    fn a_signed_out_gh_reports_no_token_and_a_graphql_error_body_is_still_read() {
        let o = |code, out: &str, err: &str| exec::Output {
            code,
            stdout: out.as_bytes().to_vec(),
            stderr: err.as_bytes().to_vec(),
        };
        assert_eq!(
            failure(&o(
                4,
                "",
                "To get started with GitHub CLI, please run:  gh auth login"
            )),
            ForgeError::NoToken(SIGN_IN.into())
        );
        assert_eq!(
            failure(&o(
                1,
                r#"{"message":"Validation Failed"}"#,
                "gh: Validation Failed (HTTP 422)"
            )),
            ForgeError::Http(422, "Validation Failed".into())
        );
        assert_eq!(
            failure(&o(1, "", "")),
            ForgeError::Transport("gh failed (exit 1)".into())
        );
        let d = Dir::new();
        let p = fake_gh(
            &d,
            0,
            &[(
                "graphql",
                r#"{"data":null,"errors":[{"message":"Bad things"}]}"#,
            )],
        );
        let c = cli(&d, p);
        assert_eq!(
            c.graphql("query { x }", json!({})).unwrap_err(),
            ForgeError::Http(200, "Bad things".into())
        );
    }

    #[test]
    fn a_missing_program_is_a_transport_error_and_tokens_are_never_in_the_arguments() {
        let d = Dir::new();
        let c = cli(&d, PathBuf::from("proj-no-such-gh"));
        assert!(
            matches!(c.rest(Method::Get, "x", ACCEPT_JSON, None), Err(ForgeError::Transport(m)) if m.contains("cannot run gh"))
        );
        let args = c.api_args(Method::Get, "x", ACCEPT_JSON, false).join(" ");
        assert!(!args.to_lowercase().contains("token") && !args.contains("Authorization"));
    }
}
