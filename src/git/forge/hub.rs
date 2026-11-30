// issues, workflow runs, releases and review threads on top of any `Transport`
use super::model::*;
use super::parse::*;
use super::{ForgeError, ForgeResp, R, RemoteUrl};
use serde_json::{Value, json};

pub const ACCEPT_JSON: &str = "application/vnd.github+json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
        }
    }
}

// how requests reach GitHub: the REST/GraphQL client or the gh cli
pub trait Transport {
    fn repo(&self) -> &RemoteUrl;
    fn graphql(&self, query: &str, vars: Value) -> R<Value>;
    // `path` is relative to the API root, e.g. `repos/o/r/issues`
    fn rest(&self, method: Method, path: &str, accept: &str, body: Option<&Value>) -> R<String>;

    fn job_log(&self, run: u64, job: u64, failed_only: bool) -> R<String> {
        let _ = (run, failed_only);
        let (o, r) = (&self.repo().owner, &self.repo().repo);
        self.rest(
            Method::Get,
            &format!("repos/{o}/{r}/actions/jobs/{job}/logs"),
            ACCEPT_JSON,
            None,
        )
    }

    fn run_act(&self, run: u64, act: RunAct) -> R<()> {
        let (o, r) = (&self.repo().owner, &self.repo().repo);
        let tail = match act {
            RunAct::Rerun => "rerun",
            RunAct::RerunFailed => "rerun-failed-jobs",
            RunAct::Cancel => "cancel",
        };
        let body = json!({});
        self.rest(
            Method::Post,
            &format!("repos/{o}/{r}/actions/runs/{run}/{tail}"),
            ACCEPT_JSON,
            Some(&body),
        )
        .map(|_| ())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubReq {
    Issues(IssueView),
    Issue(u64),
    Labels,
    IssueCreate(NewIssue),
    IssueComment {
        n: u64,
        body: String,
    },
    IssueState {
        n: u64,
        open: bool,
    },
    IssueAssign {
        n: u64,
        assign: bool,
    },
    IssueLabels {
        n: u64,
        add: Vec<String>,
        remove: Vec<String>,
    },
    // issues referenced by a pull request (closing references, `#n` in its text) and by the branch name
    Linked {
        pr: Option<u64>,
        branch: String,
    },
    Runs(RunScope),
    Run(u64),
    JobLog {
        run: u64,
        job: u64,
        failed_only: bool,
    },
    RunAct {
        run: u64,
        act: RunAct,
    },
    Releases,
    ReleaseCreate(NewRelease),
    Threads(u64),
    ThreadReply {
        thread: String,
        body: String,
    },
    ThreadResolve {
        thread: String,
        resolve: bool,
    },
    // stops the gh command that is running; handled by the worker and never queued
    Cancel,
}

impl HubReq {
    pub fn op(&self) -> &'static str {
        match self {
            Self::Issues(_) => "issues",
            Self::Issue(_) => "issue",
            Self::Labels => "labels",
            Self::IssueCreate(_) => "issue-create",
            Self::IssueComment { .. } => "issue-comment",
            Self::IssueState { .. } => "issue-state",
            Self::IssueAssign { .. } => "issue-assign",
            Self::IssueLabels { .. } => "issue-labels",
            Self::Linked { .. } => "linked",
            Self::Runs(_) => "runs",
            Self::Run(_) => "run",
            Self::JobLog { .. } => "log",
            Self::RunAct { .. } => "run-act",
            Self::Releases => "releases",
            Self::ReleaseCreate(_) => "release-create",
            Self::Threads(_) => "threads",
            Self::ThreadReply { .. } => "thread-reply",
            Self::ThreadResolve { .. } => "thread-resolve",
            Self::Cancel => "cancel",
        }
    }

    // true for requests that change something on GitHub
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Self::IssueCreate(_)
                | Self::IssueComment { .. }
                | Self::IssueState { .. }
                | Self::IssueAssign { .. }
                | Self::IssueLabels { .. }
                | Self::RunAct { .. }
                | Self::ReleaseCreate(_)
                | Self::ThreadReply { .. }
                | Self::ThreadResolve { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubResp {
    Issues(IssueView, Vec<IssueSummary>),
    Issue(IssueDetail),
    Labels(Vec<String>),
    IssueCreated(IssueSummary),
    Linked(Vec<IssueSummary>),
    Runs(RunScope, Vec<RunSummary>),
    Run(RunDetail),
    Log {
        run: u64,
        job: u64,
        lines: Vec<LogLine>,
        truncated: bool,
    },
    Releases(Vec<ReleaseSummary>),
    ReleaseCreated(ReleaseSummary),
    Threads(u64, Vec<Thread>),
    Done(&'static str),
    // the operation that failed and why
    Failed(&'static str, String),
}

const ISSUE_FIELDS: &str = "number title state url updatedAt author { login } comments { totalCount } \
labels(first: 10) { nodes { name } } assignees(first: 10) { nodes { login } }";

const Q_ISSUES: &str = "query($q: String!) { search(query: $q, type: ISSUE, first: 50) { nodes { ... on Issue { __FIELDS__ } } } }";

const Q_ISSUE: &str = "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) { \
issue(number: $n) { __FIELDS__ body comments(first: 100) { nodes { author { login } body createdAt } } } } }";

const Q_VIEWER: &str = "query { viewer { login } }";

const Q_CLOSING: &str = "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) { \
pullRequest(number: $n) { title body closingIssuesReferences(first: 20) { nodes { number } } } } }";

const Q_THREADS: &str = "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) { \
pullRequest(number: $n) { reviewThreads(first: 100) { nodes { id isResolved isOutdated path line startLine originalLine originalStartLine \
comments(first: 50) { nodes { author { login } body createdAt url diffHunk } } } } } } }";

const M_REPLY: &str = "mutation($t: ID!, $b: String!) { addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $t, body: $b}) { comment { id } } }";
const M_RESOLVE: &str =
    "mutation($t: ID!) { resolveReviewThread(input: {threadId: $t}) { thread { id } } }";
const M_UNRESOLVE: &str =
    "mutation($t: ID!) { unresolveReviewThread(input: {threadId: $t}) { thread { id } } }";

fn with_fields(q: &str) -> String {
    q.replace("__FIELDS__", ISSUE_FIELDS)
}

// percent-encodes everything but unreserved characters
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn issue_search(owner: &str, repo: &str, v: IssueView) -> String {
    format!(
        "repo:{owner}/{repo} is:issue{} sort:updated-desc",
        v.qualifiers().unwrap_or(" is:open")
    )
}

pub fn runs_path(owner: &str, repo: &str, scope: &RunScope, per_page: u32) -> String {
    let mut p = format!("repos/{owner}/{repo}/actions/runs?per_page={per_page}");
    if let RunScope::Branch(b) = scope {
        p.push_str("&branch=");
        p.push_str(&enc(b));
    }
    p
}

pub fn issue_body(n: &NewIssue) -> Value {
    let mut v = json!({ "title": n.title, "body": n.body });
    if !n.labels.is_empty() {
        v["labels"] = json!(n.labels);
    }
    v
}

pub fn release_body(n: &NewRelease) -> Value {
    json!({
        "tag_name": n.tag,
        "target_commitish": n.target,
        "name": n.title,
        "body": n.notes,
        "draft": n.draft,
        "prerelease": n.prerelease,
    })
}

fn path(t: &dyn Transport, tail: &str) -> String {
    format!("repos/{}/{}{tail}", t.repo().owner, t.repo().repo)
}

fn not_found(what: String) -> ForgeError {
    ForgeError::Http(404, what)
}

fn viewer(t: &dyn Transport) -> R<String> {
    let d = t.graphql(Q_VIEWER, json!({}))?;
    d["viewer"]["login"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ForgeError::Decode("GitHub did not say who you are".to_owned()))
}

fn vars(t: &dyn Transport, n: u64) -> Value {
    json!({ "o": t.repo().owner, "r": t.repo().repo, "n": n })
}

// the assignees and labels an issue has now
fn issue_sets(t: &dyn Transport, n: u64) -> R<(Vec<String>, Vec<String>)> {
    let q = "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) { issue(number: $n) { \
assignees(first: 30) { nodes { login } } labels(first: 100) { nodes { name } } } } }";
    let d = t.graphql(q, vars(t, n))?;
    let i = &d["repository"]["issue"];
    if i.is_null() {
        return Err(not_found(format!("issue #{n} was not found")));
    }
    Ok((
        names(&i["assignees"]["nodes"], "login"),
        names(&i["labels"]["nodes"], "name"),
    ))
}

fn linked(t: &dyn Transport, pr: Option<u64>, branch: &str) -> R<Vec<IssueSummary>> {
    let mut nums: Vec<u64> = Vec::new();
    if let Some(n) = pr {
        let d = t.graphql(Q_CLOSING, vars(t, n))?;
        let p = &d["repository"]["pullRequest"];
        if let Some(a) = p["closingIssuesReferences"]["nodes"].as_array() {
            nums.extend(a.iter().filter_map(|x| x["number"].as_u64()));
        }
        let text = format!(
            "{}\n{}",
            p["title"].as_str().unwrap_or(""),
            p["body"].as_str().unwrap_or("")
        );
        nums.extend(body_issue_refs(&text));
    }
    nums.extend(branch_issue_numbers(branch));
    let mut seen: Vec<u64> = Vec::new();
    for n in nums {
        if !seen.contains(&n) && Some(n) != pr {
            seen.push(n);
        }
    }
    seen.truncate(10);
    if seen.is_empty() {
        return Ok(Vec::new());
    }
    let aliases: Vec<String> = seen
        .iter()
        .map(|n| format!("i{n}: issue(number: {n}) {{ {ISSUE_FIELDS} }}"))
        .collect();
    let q = format!(
        "query($o: String!, $r: String!) {{ repository(owner: $o, name: $r) {{ {} }} }}",
        aliases.join(" ")
    );
    let d = t.graphql(&q, json!({ "o": t.repo().owner, "r": t.repo().repo }))?;
    let mut out: Vec<IssueSummary> = d["repository"]
        .as_object()
        .map(|m| m.values().filter_map(parse_issue).collect())
        .unwrap_or_default();
    out.sort_by_key(|i| i.number);
    Ok(out)
}

fn run(t: &dyn Transport, req: HubReq) -> R<HubResp> {
    match req {
        HubReq::Issues(v) => {
            let q = issue_search(&t.repo().owner, &t.repo().repo, v);
            let d = t.graphql(&with_fields(Q_ISSUES), json!({ "q": q }))?;
            let list = d["search"]["nodes"]
                .as_array()
                .map(|a| a.iter().filter_map(parse_issue).collect())
                .unwrap_or_default();
            Ok(HubResp::Issues(v, list))
        }
        HubReq::Issue(n) => {
            let d = t.graphql(&with_fields(Q_ISSUE), vars(t, n))?;
            parse_issue_detail(&d)
                .map(HubResp::Issue)
                .ok_or_else(|| not_found(format!("issue #{n} was not found")))
        }
        HubReq::Labels => {
            let text = t.rest(
                Method::Get,
                &path(t, "/labels?per_page=100"),
                ACCEPT_JSON,
                None,
            )?;
            Ok(HubResp::Labels(parse_labels(&text)?))
        }
        HubReq::IssueCreate(n) => {
            let text = t.rest(
                Method::Post,
                &path(t, "/issues"),
                ACCEPT_JSON,
                Some(&issue_body(&n)),
            )?;
            let v = decode(&text)?;
            parse_rest_issue(&v)
                .map(HubResp::IssueCreated)
                .ok_or_else(|| ForgeError::Decode("GitHub did not return the new issue".to_owned()))
        }
        HubReq::IssueComment { n, body } => {
            t.rest(
                Method::Post,
                &path(t, &format!("/issues/{n}/comments")),
                ACCEPT_JSON,
                Some(&json!({ "body": body })),
            )?;
            Ok(HubResp::Done("issue-comment"))
        }
        HubReq::IssueState { n, open } => {
            let state = if open { "open" } else { "closed" };
            t.rest(
                Method::Patch,
                &path(t, &format!("/issues/{n}")),
                ACCEPT_JSON,
                Some(&json!({ "state": state })),
            )?;
            Ok(HubResp::Done("issue-state"))
        }
        HubReq::IssueAssign { n, assign } => {
            let me = viewer(t)?;
            let (mut set, _) = issue_sets(t, n)?;
            set.retain(|l| *l != me);
            if assign {
                set.push(me);
            }
            t.rest(
                Method::Patch,
                &path(t, &format!("/issues/{n}")),
                ACCEPT_JSON,
                Some(&json!({ "assignees": set })),
            )?;
            Ok(HubResp::Done("issue-assign"))
        }
        HubReq::IssueLabels { n, add, remove } => {
            let (_, mut set) = issue_sets(t, n)?;
            set.retain(|l| !remove.contains(l));
            for a in add {
                if !set.contains(&a) {
                    set.push(a);
                }
            }
            t.rest(
                Method::Put,
                &path(t, &format!("/issues/{n}/labels")),
                ACCEPT_JSON,
                Some(&json!({ "labels": set })),
            )?;
            Ok(HubResp::Done("issue-labels"))
        }
        HubReq::Linked { pr, branch } => Ok(HubResp::Linked(linked(t, pr, &branch)?)),
        HubReq::Runs(scope) => {
            let p = runs_path(&t.repo().owner, &t.repo().repo, &scope, 30);
            let text = t.rest(Method::Get, &p, ACCEPT_JSON, None)?;
            Ok(HubResp::Runs(scope, parse_runs(&text)?))
        }
        HubReq::Run(id) => {
            let text = t.rest(
                Method::Get,
                &path(t, &format!("/actions/runs/{id}")),
                ACCEPT_JSON,
                None,
            )?;
            let run = parse_run(&decode(&text)?)
                .ok_or_else(|| not_found(format!("run {id} was not found")))?;
            let jobs = t.rest(
                Method::Get,
                &path(
                    t,
                    &format!("/actions/runs/{id}/jobs?per_page=100&filter=latest"),
                ),
                ACCEPT_JSON,
                None,
            )?;
            Ok(HubResp::Run(RunDetail {
                run,
                jobs: parse_jobs(&jobs)?,
            }))
        }
        HubReq::JobLog {
            run,
            job,
            failed_only,
        } => {
            let text = t.job_log(run, job, failed_only)?;
            let (lines, truncated) = parse_log(&text);
            Ok(HubResp::Log {
                run,
                job,
                lines,
                truncated,
            })
        }
        HubReq::RunAct { run, act } => {
            t.run_act(run, act)?;
            Ok(HubResp::Done("run-act"))
        }
        HubReq::Releases => {
            let text = t.rest(
                Method::Get,
                &path(t, "/releases?per_page=30"),
                ACCEPT_JSON,
                None,
            )?;
            Ok(HubResp::Releases(parse_releases(&text)?))
        }
        HubReq::ReleaseCreate(n) => {
            let text = t.rest(
                Method::Post,
                &path(t, "/releases"),
                ACCEPT_JSON,
                Some(&release_body(&n)),
            )?;
            let v = decode(&text)?;
            parse_release(&v)
                .map(HubResp::ReleaseCreated)
                .ok_or_else(|| {
                    ForgeError::Decode("GitHub did not return the new release".to_owned())
                })
        }
        HubReq::Threads(n) => {
            let d = t.graphql(Q_THREADS, vars(t, n))?;
            Ok(HubResp::Threads(n, parse_threads(&d)))
        }
        HubReq::ThreadReply { thread, body } => {
            t.graphql(M_REPLY, json!({ "t": thread, "b": body }))?;
            Ok(HubResp::Done("thread-reply"))
        }
        HubReq::ThreadResolve { thread, resolve } => {
            t.graphql(
                if resolve { M_RESOLVE } else { M_UNRESOLVE },
                json!({ "t": thread }),
            )?;
            Ok(HubResp::Done(if resolve {
                "thread-resolve"
            } else {
                "thread-unresolve"
            }))
        }
        HubReq::Cancel => Ok(HubResp::Done("cancel")),
    }
}

pub fn answer(t: &dyn Transport, req: HubReq) -> ForgeResp {
    let op = req.op();
    match run(t, req) {
        Ok(r) => ForgeResp::Hub(r),
        Err(ForgeError::NoToken(m)) => ForgeResp::NoForge(m),
        Err(e) => ForgeResp::Hub(HubResp::Failed(op, e.to_string())),
    }
}

// the newest run of a branch; None when it cannot be read, since this rides along with the pull request lookup
pub fn latest(t: &dyn Transport, branch: &str) -> Option<ForgeResp> {
    let p = runs_path(
        &t.repo().owner,
        &t.repo().repo,
        &RunScope::Branch(branch.to_owned()),
        1,
    );
    let text = t.rest(Method::Get, &p, ACCEPT_JSON, None).ok()?;
    Some(ForgeResp::Latest(
        parse_runs(&text).ok()?.into_iter().next(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    // answers by substring of the request path or query text
    pub struct Fake {
        pub repo: RemoteUrl,
        pub calls: RefCell<Vec<String>>,
        pub answers: Vec<(&'static str, String)>,
    }

    impl Fake {
        pub fn new(answers: Vec<(&'static str, String)>) -> Self {
            Self {
                repo: RemoteUrl {
                    host: "github.com".into(),
                    owner: "o".into(),
                    repo: "r".into(),
                },
                calls: RefCell::new(Vec::new()),
                answers,
            }
        }

        fn find(&self, key: &str) -> R<String> {
            self.answers
                .iter()
                .find(|(k, _)| key.contains(k))
                .map(|(_, v)| v.clone())
                .ok_or_else(|| ForgeError::Http(404, format!("no answer for {key}")))
        }
    }

    impl Transport for Fake {
        fn repo(&self) -> &RemoteUrl {
            &self.repo
        }

        fn graphql(&self, query: &str, vars: Value) -> R<Value> {
            self.calls
                .borrow_mut()
                .push(format!("graphql {query} {vars}"));
            let text = self.find(query)?;
            super::super::github::graphql_data(&text)
        }

        fn rest(&self, method: Method, p: &str, _accept: &str, body: Option<&Value>) -> R<String> {
            self.calls.borrow_mut().push(format!(
                "{} {p} {}",
                method.as_str(),
                body.map_or(String::new(), Value::to_string)
            ));
            self.find(p)
        }
    }

    #[test]
    fn paths_and_bodies_follow_the_rest_api() {
        assert_eq!(enc("feat/a b"), "feat%2Fa%20b");
        assert_eq!(
            runs_path("o", "r", &RunScope::Branch("feat/x".into()), 1),
            "repos/o/r/actions/runs?per_page=1&branch=feat%2Fx"
        );
        assert_eq!(
            runs_path("o", "r", &RunScope::Repo, 30),
            "repos/o/r/actions/runs?per_page=30"
        );
        assert_eq!(
            issue_search("o", "r", IssueView::Assigned),
            "repo:o/r is:issue is:open assignee:@me sort:updated-desc"
        );
        assert_eq!(
            issue_search("o", "r", IssueView::Closed),
            "repo:o/r is:issue is:closed sort:updated-desc"
        );
        let n = NewIssue {
            title: "T".into(),
            body: "B".into(),
            labels: vec![],
        };
        assert_eq!(issue_body(&n), json!({"title":"T","body":"B"}));
        let n = NewIssue {
            labels: vec!["bug".into()],
            ..n
        };
        assert_eq!(issue_body(&n)["labels"], json!(["bug"]));
        let r = NewRelease {
            tag: "v1".into(),
            title: "One".into(),
            notes: "n".into(),
            target: "abc".into(),
            draft: true,
            prerelease: false,
        };
        assert_eq!(
            release_body(&r),
            json!({"tag_name":"v1","target_commitish":"abc","name":"One","body":"n","draft":true,"prerelease":false})
        );
    }

    #[test]
    fn every_request_has_an_operation_name_and_writes_are_marked() {
        assert_eq!(HubReq::Runs(RunScope::Repo).op(), "runs");
        assert!(
            HubReq::IssueComment {
                n: 1,
                body: "x".into()
            }
            .is_write()
        );
        assert!(
            HubReq::RunAct {
                run: 1,
                act: RunAct::Cancel
            }
            .is_write()
        );
        assert!(!HubReq::Releases.is_write());
        assert!(!HubReq::Cancel.is_write());
    }

    #[test]
    fn issues_search_by_view_and_decode() {
        let data = r#"{"data":{"search":{"nodes":[{"number":3,"title":"t","state":"OPEN"},{}]}}}"#;
        let f = Fake::new(vec![("search(query", data.to_owned())]);
        let r = answer(&f, HubReq::Issues(IssueView::Mentioned));
        let ForgeResp::Hub(HubResp::Issues(v, list)) = r else {
            panic!("unexpected answer")
        };
        assert_eq!(
            (v, list.len(), list[0].number),
            (IssueView::Mentioned, 1, 3)
        );
        assert!(
            f.calls.borrow()[0].contains("repo:o/r is:issue is:open mentions:@me"),
            "{:?}",
            f.calls
        );
    }

    #[test]
    fn creating_an_issue_posts_to_the_issues_path() {
        let created =
            r#"{"number":9,"title":"T","state":"open","user":{"login":"zak"},"html_url":"h"}"#;
        let f = Fake::new(vec![("/issues", created.to_owned())]);
        let n = NewIssue {
            title: "T".into(),
            body: "B".into(),
            labels: vec!["bug".into()],
        };
        let r = answer(&f, HubReq::IssueCreate(n));
        assert!(
            matches!(r, ForgeResp::Hub(HubResp::IssueCreated(ref i)) if i.number == 9),
            "{r:?}"
        );
        assert_eq!(
            f.calls.borrow()[0],
            r#"POST repos/o/r/issues {"body":"B","labels":["bug"],"title":"T"}"#
        );
    }

    #[test]
    fn closing_and_commenting_use_patch_and_post() {
        let f = Fake::new(vec![("/issues/4", "{}".to_owned())]);
        assert_eq!(
            answer(&f, HubReq::IssueState { n: 4, open: false }),
            ForgeResp::Hub(HubResp::Done("issue-state"))
        );
        assert_eq!(
            answer(
                &f,
                HubReq::IssueComment {
                    n: 4,
                    body: "hi".into()
                }
            ),
            ForgeResp::Hub(HubResp::Done("issue-comment"))
        );
        let calls = f.calls.borrow();
        assert_eq!(calls[0], r#"PATCH repos/o/r/issues/4 {"state":"closed"}"#);
        assert_eq!(
            calls[1],
            r#"POST repos/o/r/issues/4/comments {"body":"hi"}"#
        );
    }

    #[test]
    fn assigning_yourself_replaces_the_assignee_set() {
        let sets = r#"{"data":{"repository":{"issue":{"assignees":{"nodes":[{"login":"bo"}]},"labels":{"nodes":[{"name":"bug"}]}}}}}"#;
        let f = Fake::new(vec![
            (
                "viewer",
                r#"{"data":{"viewer":{"login":"zak"}}}"#.to_owned(),
            ),
            ("assignees(first: 30)", sets.to_owned()),
            ("/issues/5", "{}".to_owned()),
        ]);
        answer(&f, HubReq::IssueAssign { n: 5, assign: true });
        assert!(
            f.calls
                .borrow()
                .last()
                .unwrap()
                .ends_with(r#"PATCH repos/o/r/issues/5 {"assignees":["bo","zak"]}"#)
        );
        answer(
            &f,
            HubReq::IssueAssign {
                n: 5,
                assign: false,
            },
        );
        assert!(
            f.calls
                .borrow()
                .last()
                .unwrap()
                .ends_with(r#"{"assignees":["bo"]}"#)
        );
    }

    #[test]
    fn editing_labels_adds_and_removes_against_the_current_set() {
        let sets = r#"{"data":{"repository":{"issue":{"assignees":{"nodes":[]},"labels":{"nodes":[{"name":"bug"},{"name":"p1"}]}}}}}"#;
        let f = Fake::new(vec![
            ("assignees(first: 30)", sets.to_owned()),
            ("/labels", "[]".to_owned()),
        ]);
        answer(
            &f,
            HubReq::IssueLabels {
                n: 2,
                add: vec!["docs".into(), "bug".into()],
                remove: vec!["p1".into()],
            },
        );
        assert_eq!(
            f.calls.borrow().last().unwrap(),
            r#"PUT repos/o/r/issues/2/labels {"labels":["bug","docs"]}"#
        );
    }

    #[test]
    fn linked_issues_come_from_closing_references_text_and_the_branch() {
        let closing = r#"{"data":{"repository":{"pullRequest":{"title":"Dial","body":"Fixes #12","closingIssuesReferences":{"nodes":[{"number":11}]}}}}}"#;
        let issues = r#"{"data":{"repository":{"i11":{"number":11,"title":"a","state":"OPEN"},"i12":null,"i7":{"number":7,"title":"b","state":"CLOSED"}}}}"#;
        let f = Fake::new(vec![
            ("closingIssuesReferences", closing.to_owned()),
            ("i11: issue", issues.to_owned()),
        ]);
        let r = answer(
            &f,
            HubReq::Linked {
                pr: Some(40),
                branch: "feat/7-dial".into(),
            },
        );
        let ForgeResp::Hub(HubResp::Linked(list)) = r else {
            panic!("unexpected answer")
        };
        assert_eq!(
            list.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![7, 11]
        );
        let calls = f.calls.borrow();
        assert!(
            calls[1].contains("i11: issue(number: 11)")
                && calls[1].contains("i12: issue")
                && calls[1].contains("i7: issue"),
            "{calls:?}"
        );
        drop(calls);
        let none = Fake::new(vec![]);
        assert_eq!(
            answer(
                &none,
                HubReq::Linked {
                    pr: None,
                    branch: "main".into()
                }
            ),
            ForgeResp::Hub(HubResp::Linked(Vec::new()))
        );
        assert!(none.calls.borrow().is_empty());
    }

    #[test]
    fn a_run_detail_reads_the_run_and_its_jobs() {
        let run =
            r#"{"id":9,"run_number":3,"name":"CI","status":"completed","conclusion":"success"}"#;
        let jobs = r#"{"jobs":[{"id":1,"name":"build","status":"completed","conclusion":"success","steps":[]}]}"#;
        let f = Fake::new(vec![
            ("/jobs?", jobs.to_owned()),
            ("/actions/runs/9", run.to_owned()),
        ]);
        let r = answer(&f, HubReq::Run(9));
        let ForgeResp::Hub(HubResp::Run(d)) = r else {
            panic!("unexpected answer")
        };
        assert_eq!((d.run.id, d.jobs.len()), (9, 1));
        assert_eq!(
            f.calls.borrow()[1],
            "GET repos/o/r/actions/runs/9/jobs?per_page=100&filter=latest "
        );
    }

    #[test]
    fn run_actions_post_to_the_matching_endpoint() {
        let f = Fake::new(vec![("/actions/runs/9/", "{}".to_owned())]);
        for (act, tail) in [
            (RunAct::Rerun, "rerun"),
            (RunAct::RerunFailed, "rerun-failed-jobs"),
            (RunAct::Cancel, "cancel"),
        ] {
            assert_eq!(
                answer(&f, HubReq::RunAct { run: 9, act }),
                ForgeResp::Hub(HubResp::Done("run-act"))
            );
            assert_eq!(
                f.calls.borrow().last().unwrap(),
                &format!("POST repos/o/r/actions/runs/9/{tail} {{}}")
            );
        }
    }

    #[test]
    fn a_job_log_is_decoded_without_ansi() {
        let f = Fake::new(vec![(
            "/jobs/4/logs",
            "2024-05-06T07:00:00Z \u{1b}[31mbad\u{1b}[0m\n".to_owned(),
        )]);
        let r = answer(
            &f,
            HubReq::JobLog {
                run: 9,
                job: 4,
                failed_only: false,
            },
        );
        let ForgeResp::Hub(HubResp::Log {
            lines, truncated, ..
        }) = r
        else {
            panic!("unexpected answer")
        };
        assert!(!truncated);
        assert_eq!(lines[0].text, "bad");
    }

    #[test]
    fn thread_operations_use_graphql_mutations() {
        let f = Fake::new(vec![("mutation", r#"{"data":{"x":{}}}"#.to_owned())]);
        assert_eq!(
            answer(
                &f,
                HubReq::ThreadReply {
                    thread: "T1".into(),
                    body: "ok".into()
                }
            ),
            ForgeResp::Hub(HubResp::Done("thread-reply"))
        );
        assert_eq!(
            answer(
                &f,
                HubReq::ThreadResolve {
                    thread: "T1".into(),
                    resolve: true
                }
            ),
            ForgeResp::Hub(HubResp::Done("thread-resolve"))
        );
        assert_eq!(
            answer(
                &f,
                HubReq::ThreadResolve {
                    thread: "T1".into(),
                    resolve: false
                }
            ),
            ForgeResp::Hub(HubResp::Done("thread-unresolve"))
        );
        let calls = f.calls.borrow();
        assert!(
            calls[0].contains(r#""b":"ok""#) && calls[0].contains(r#""t":"T1""#),
            "{calls:?}"
        );
    }

    #[test]
    fn failures_name_the_operation_and_a_missing_token_is_no_forge() {
        let f = Fake::new(vec![]);
        let r = answer(&f, HubReq::Releases);
        assert!(
            matches!(r, ForgeResp::Hub(HubResp::Failed("releases", _))),
            "{r:?}"
        );
        struct NoAuth(RemoteUrl);
        impl Transport for NoAuth {
            fn repo(&self) -> &RemoteUrl {
                &self.0
            }
            fn graphql(&self, _: &str, _: Value) -> R<Value> {
                Err(ForgeError::NoToken("sign in".into()))
            }
            fn rest(&self, _: Method, _: &str, _: &str, _: Option<&Value>) -> R<String> {
                Err(ForgeError::NoToken("sign in".into()))
            }
        }
        let n = NoAuth(RemoteUrl {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
        });
        assert_eq!(
            answer(&n, HubReq::Labels),
            ForgeResp::NoForge("sign in".into())
        );
        assert!(latest(&n, "main").is_none());
    }

    #[test]
    fn the_latest_run_is_the_first_of_the_branch() {
        let runs = r#"{"workflow_runs":[{"id":1,"run_number":5,"status":"queued"}]}"#;
        let f = Fake::new(vec![("actions/runs", runs.to_owned())]);
        let r = latest(&f, "feat/x").unwrap();
        assert!(
            matches!(r, ForgeResp::Latest(Some(ref run)) if run.id == 1 && run.status == RunStatus::Queued)
        );
        assert_eq!(
            f.calls.borrow()[0],
            "GET repos/o/r/actions/runs?per_page=1&branch=feat%2Fx "
        );
    }
}
