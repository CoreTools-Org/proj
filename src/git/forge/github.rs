use super::hub::{Method, Transport};
use super::{
    Check, CheckState, ChecksSummary, Decision, Forge, ForgeError, MergeHow, Mergeable, NewPr,
    PrDetail, PrFile, PrFilter, PrState, PrStateFilter, PrSummary, PrWho, R, RemoteUrl, Review,
    ReviewKind, Token, Verdict, gh_token, parse_iso, resolve_token,
};
use serde_json::{Value, json};
use std::{sync::OnceLock, time::Duration};
use ureq::{Agent, Body, http::Response};

const TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const NO_TOKEN: &str = "set GITHUB_TOKEN or run gh auth login";
const API_VERSION: &str = "2022-11-28";

const PR_FIELDS: &str = "number title state isDraft url updatedAt additions deletions headRefName baseRefName headRefOid \
reviewDecision mergeable author { login } comments { totalCount } \
latestReviews(first: 20) { nodes { author { login } state body } } \
commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 100) { nodes { __typename \
... on CheckRun { name status conclusion detailsUrl } ... on StatusContext { context state targetUrl } } } } } } }";

pub(super) const Q_LIST: &str = "query($q: String!) { search(query: $q, type: ISSUE, first: 50) { nodes { ... on PullRequest { __FIELDS__ } } } }";

pub(super) const Q_CURRENT: &str = "query($o: String!, $r: String!, $b: String!) { repository(owner: $o, name: $r) { \
pullRequests(headRefName: $b, first: 1, states: [OPEN], orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { __FIELDS__ } } } }";

pub(super) const Q_DETAIL: &str = "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) { \
mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed \
pullRequest(number: $n) { __FIELDS__ body files(first: 100) { nodes { path additions deletions } } } } }";

pub(super) fn with_fields(q: &str) -> String {
    q.replace("__FIELDS__", PR_FIELDS)
}

type TokenSource = Box<dyn Fn(&str) -> Option<Token> + Send + Sync>;

pub struct GitHub {
    remote: RemoteUrl,
    agent: Agent,
    token: OnceLock<Option<Token>>,
    source: TokenSource,
}

impl GitHub {
    pub fn new(remote: RemoteUrl) -> Self {
        let source = |host: &str| resolve_token(host, &|k| std::env::var(k).ok(), &gh_token);
        Self::with_token_source(remote, Box::new(source))
    }

    pub fn with_token_source(remote: RemoteUrl, source: TokenSource) -> Self {
        let agent = Agent::new_with_config(
            Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(TIMEOUT))
                .build(),
        );
        Self {
            remote,
            agent,
            token: OnceLock::new(),
            source,
        }
    }

    fn token(&self) -> R<&Token> {
        self.token
            .get_or_init(|| (self.source)(&self.remote.host))
            .as_ref()
            .ok_or_else(|| ForgeError::NoToken(NO_TOKEN.to_owned()))
    }

    fn rest_base(&self) -> String {
        if self.remote.host == "github.com" {
            "https://api.github.com".to_owned()
        } else {
            format!("https://{}/api/v3", self.remote.host)
        }
    }

    fn graphql_url(&self) -> String {
        if self.remote.host == "github.com" {
            "https://api.github.com/graphql".to_owned()
        } else {
            format!("https://{}/api/graphql", self.remote.host)
        }
    }

    fn pulls(&self, tail: &str) -> String {
        format!(
            "{}/repos/{}/{}/pulls{tail}",
            self.rest_base(),
            self.remote.owner,
            self.remote.repo
        )
    }

    fn auth(&self) -> R<String> {
        Ok(format!("Bearer {}", self.token()?.expose()))
    }

    fn get(&self, url: &str, accept: &str) -> R<String> {
        let r = self
            .agent
            .get(url)
            .header("Authorization", self.auth()?)
            .header("Accept", accept)
            .header("User-Agent", "proj")
            .header("X-GitHub-Api-Version", API_VERSION)
            .call();
        finish(r)
    }

    fn post(&self, url: &str, body: &Value) -> R<String> {
        let r = self
            .agent
            .post(url)
            .header("Authorization", self.auth()?)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "proj")
            .header("X-GitHub-Api-Version", API_VERSION)
            .send_json(body);
        finish(r)
    }

    fn put(&self, url: &str, body: &Value) -> R<String> {
        let r = self
            .agent
            .put(url)
            .header("Authorization", self.auth()?)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "proj")
            .header("X-GitHub-Api-Version", API_VERSION)
            .send_json(body);
        finish(r)
    }

    fn graphql(&self, query: &str, vars: Value) -> R<Value> {
        let text = self.post(
            &self.graphql_url(),
            &json!({ "query": query, "variables": vars }),
        )?;
        graphql_data(&text)
    }
}

impl GitHub {
    fn send(&self, method: Method, url: &str, accept: &str, body: Option<&Value>) -> R<String> {
        let auth = self.auth()?;
        let empty = json!({});
        let payload = body.unwrap_or(&empty);
        let r = match method {
            Method::Get => self
                .agent
                .get(url)
                .header("Authorization", auth.as_str())
                .header("Accept", accept)
                .header("User-Agent", "proj")
                .header("X-GitHub-Api-Version", API_VERSION)
                .call(),
            Method::Post => self
                .agent
                .post(url)
                .header("Authorization", auth.as_str())
                .header("Accept", accept)
                .header("User-Agent", "proj")
                .header("X-GitHub-Api-Version", API_VERSION)
                .send_json(payload),
            Method::Put => self
                .agent
                .put(url)
                .header("Authorization", auth.as_str())
                .header("Accept", accept)
                .header("User-Agent", "proj")
                .header("X-GitHub-Api-Version", API_VERSION)
                .send_json(payload),
            Method::Patch => self
                .agent
                .patch(url)
                .header("Authorization", auth.as_str())
                .header("Accept", accept)
                .header("User-Agent", "proj")
                .header("X-GitHub-Api-Version", API_VERSION)
                .send_json(payload),
        };
        finish(r)
    }
}

impl Transport for GitHub {
    fn repo(&self) -> &RemoteUrl {
        &self.remote
    }

    fn graphql(&self, query: &str, vars: Value) -> R<Value> {
        GitHub::graphql(self, query, vars)
    }

    fn rest(&self, method: Method, path: &str, accept: &str, body: Option<&Value>) -> R<String> {
        let url = format!("{}/{path}", self.rest_base());
        self.send(method, &url, accept, body)
    }
}

fn finish(r: Result<Response<Body>, ureq::Error>) -> R<String> {
    let mut resp = r.map_err(|e| ForgeError::Transport(format!("cannot reach GitHub: {e}")))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| ForgeError::Transport(format!("reading the GitHub response failed: {e}")))?;
    if (200..300).contains(&status) {
        return Ok(text);
    }
    let msg = if status == 401 {
        "the GitHub token was rejected; check GITHUB_TOKEN or run gh auth login".to_owned()
    } else {
        error_message(&text)
    };
    Err(ForgeError::Http(status, msg))
}

// error bodies are {"message": text, "errors": [{"message": text} | text]}
pub fn error_message(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return body.chars().take(200).collect();
    };
    let mut msg = v["message"].as_str().unwrap_or("request failed").to_owned();
    if let Some(errs) = v["errors"].as_array() {
        let extra: Vec<&str> = errs
            .iter()
            .filter_map(|e| e.as_str().or_else(|| e["message"].as_str()))
            .collect();
        if !extra.is_empty() {
            msg = format!("{msg}: {}", extra.join("; "));
        }
    }
    msg
}

// the `data` of a GraphQL answer, or the first error when there is no data
pub fn graphql_data(text: &str) -> R<Value> {
    let v: Value = serde_json::from_str(text)
        .map_err(|e| ForgeError::Decode(format!("unexpected GitHub response: {e}")))?;
    if v["data"].is_null() {
        let msg = v["errors"][0]["message"]
            .as_str()
            .unwrap_or("GitHub returned no data");
        return Err(ForgeError::Http(200, msg.to_owned()));
    }
    Ok(v["data"].clone())
}

fn count(v: &Value) -> u32 {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn check_of(n: &Value) -> Option<Check> {
    let (name, state, url) = match n["__typename"].as_str()? {
        "CheckRun" => {
            let state = if n["status"].as_str() != Some("COMPLETED") {
                CheckState::Pending
            } else {
                match n["conclusion"].as_str().unwrap_or("") {
                    "SUCCESS" | "NEUTRAL" => CheckState::Pass,
                    "SKIPPED" => CheckState::Skipped,
                    _ => CheckState::Fail,
                }
            };
            (n["name"].as_str()?, state, n["detailsUrl"].as_str())
        }
        "StatusContext" => {
            let state = match n["state"].as_str().unwrap_or("") {
                "SUCCESS" => CheckState::Pass,
                "PENDING" | "EXPECTED" => CheckState::Pending,
                _ => CheckState::Fail,
            };
            (n["context"].as_str()?, state, n["targetUrl"].as_str())
        }
        _ => return None,
    };
    Some(Check {
        name: name.to_owned(),
        state,
        url: url.filter(|u| !u.is_empty()).map(str::to_owned),
    })
}

pub fn parse_checks(pr: &Value) -> Vec<Check> {
    pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"]
        .as_array()
        .map(|a| a.iter().filter_map(check_of).collect())
        .unwrap_or_default()
}

fn verdict_of(s: &str) -> Verdict {
    match s {
        "APPROVED" => Verdict::Approved,
        "CHANGES_REQUESTED" => Verdict::ChangesRequested,
        "DISMISSED" => Verdict::Dismissed,
        "PENDING" => Verdict::Pending,
        _ => Verdict::Commented,
    }
}

fn parse_reviews(pr: &Value) -> Vec<Review> {
    pr["latestReviews"]["nodes"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| Review {
                    author: r["author"]["login"].as_str().unwrap_or("ghost").to_owned(),
                    verdict: verdict_of(r["state"].as_str().unwrap_or("")),
                    body: r["body"].as_str().unwrap_or("").to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_summary(pr: &Value) -> Option<PrSummary> {
    let number = pr["number"].as_u64()?;
    let reviews = parse_reviews(pr);
    let checks = parse_checks(pr);
    Some(PrSummary {
        number,
        title: pr["title"].as_str().unwrap_or("").to_owned(),
        state: match pr["state"].as_str().unwrap_or("") {
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            _ => PrState::Open,
        },
        draft: pr["isDraft"].as_bool().unwrap_or(false),
        author: pr["author"]["login"].as_str().unwrap_or("ghost").to_owned(),
        head_ref: pr["headRefName"].as_str().unwrap_or("").to_owned(),
        base_ref: pr["baseRefName"].as_str().unwrap_or("").to_owned(),
        head_sha: pr["headRefOid"].as_str().unwrap_or("").to_owned(),
        additions: count(&pr["additions"]),
        deletions: count(&pr["deletions"]),
        decision: match pr["reviewDecision"].as_str().unwrap_or("") {
            "APPROVED" => Decision::Approved,
            "CHANGES_REQUESTED" => Decision::ChangesRequested,
            "REVIEW_REQUIRED" => Decision::Required,
            _ => Decision::None,
        },
        approvals: u32::try_from(
            reviews
                .iter()
                .filter(|r| r.verdict == Verdict::Approved)
                .count(),
        )
        .unwrap_or(0),
        comments: count(&pr["comments"]["totalCount"]),
        mergeable: match pr["mergeable"].as_str().unwrap_or("") {
            "MERGEABLE" => Mergeable::Yes,
            "CONFLICTING" => Mergeable::No,
            _ => Mergeable::Unknown,
        },
        checks: ChecksSummary::of(&checks),
        updated: pr["updatedAt"].as_str().and_then(parse_iso).unwrap_or(0),
        url: pr["url"].as_str().unwrap_or("").to_owned(),
    })
}

// `data` of the detail query
pub fn parse_detail(data: &Value) -> Option<PrDetail> {
    let repo = &data["repository"];
    let pr = &repo["pullRequest"];
    let summary = parse_summary(pr)?;
    let allowed = [
        (repo["mergeCommitAllowed"].as_bool(), MergeHow::Merge),
        (repo["squashMergeAllowed"].as_bool(), MergeHow::Squash),
        (repo["rebaseMergeAllowed"].as_bool(), MergeHow::Rebase),
    ];
    let mut merge_methods: Vec<MergeHow> = allowed
        .iter()
        .filter(|(ok, _)| *ok == Some(true))
        .map(|(_, how)| *how)
        .collect();
    if merge_methods.is_empty() && allowed.iter().all(|(ok, _)| ok.is_none()) {
        merge_methods = MergeHow::ALL.to_vec();
    }
    let files = pr["files"]["nodes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    Some(PrFile {
                        path: f["path"].as_str()?.to_owned(),
                        additions: count(&f["additions"]),
                        deletions: count(&f["deletions"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(PrDetail {
        body: pr["body"].as_str().unwrap_or("").to_owned(),
        checks: parse_checks(pr),
        reviews: parse_reviews(pr),
        files,
        merge_methods,
        summary,
    })
}

// a pull request as the REST API returns it (after create)
pub fn parse_rest_pr(v: &Value) -> Option<PrSummary> {
    let number = v["number"].as_u64()?;
    let merged = v["merged"].as_bool().unwrap_or(false) || !v["merged_at"].is_null();
    Some(PrSummary {
        number,
        title: v["title"].as_str().unwrap_or("").to_owned(),
        state: if merged {
            PrState::Merged
        } else if v["state"].as_str() == Some("closed") {
            PrState::Closed
        } else {
            PrState::Open
        },
        draft: v["draft"].as_bool().unwrap_or(false),
        author: v["user"]["login"].as_str().unwrap_or("ghost").to_owned(),
        head_ref: v["head"]["ref"].as_str().unwrap_or("").to_owned(),
        base_ref: v["base"]["ref"].as_str().unwrap_or("").to_owned(),
        head_sha: v["head"]["sha"].as_str().unwrap_or("").to_owned(),
        additions: count(&v["additions"]),
        deletions: count(&v["deletions"]),
        decision: Decision::None,
        approvals: 0,
        comments: count(&v["comments"]),
        mergeable: Mergeable::Unknown,
        checks: ChecksSummary::default(),
        updated: v["updated_at"].as_str().and_then(parse_iso).unwrap_or(0),
        url: v["html_url"].as_str().unwrap_or("").to_owned(),
    })
}

pub fn search_text(owner: &str, repo: &str, f: &PrFilter) -> String {
    let mut q = format!("repo:{owner}/{repo} is:pr");
    match f.state {
        PrStateFilter::Open => q.push_str(" is:open"),
        PrStateFilter::Closed => q.push_str(" is:closed is:unmerged"),
        PrStateFilter::Merged => q.push_str(" is:merged"),
        PrStateFilter::All => {}
    }
    match f.who {
        PrWho::Anyone => {}
        PrWho::Mine => q.push_str(" author:@me"),
        PrWho::ReviewRequested => q.push_str(" review-requested:@me"),
    }
    q.push_str(" sort:updated-desc");
    q
}

pub fn create_body(p: &NewPr) -> Value {
    json!({ "title": p.title, "head": p.head, "base": p.base, "body": p.body, "draft": p.draft })
}

pub fn merge_body(how: MergeHow, sha: &str) -> Value {
    json!({ "merge_method": how.label(), "sha": sha })
}

pub fn review_body(kind: ReviewKind, body: &str) -> Value {
    let event = match kind {
        ReviewKind::Approve => "APPROVE",
        ReviewKind::Comment => "COMMENT",
        ReviewKind::RequestChanges => "REQUEST_CHANGES",
    };
    json!({ "event": event, "body": body })
}

impl Forge for GitHub {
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
        let text = self.post(&self.pulls(""), &create_body(p))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ForgeError::Decode(format!("unexpected GitHub response: {e}")))?;
        parse_rest_pr(&v).ok_or_else(|| {
            ForgeError::Decode("GitHub did not return the new pull request".to_owned())
        })
    }

    fn merge(&self, n: u64, how: MergeHow, sha: &str) -> R<()> {
        self.put(&self.pulls(&format!("/{n}/merge")), &merge_body(how, sha))
            .map(|_| ())
    }

    fn review(&self, n: u64, k: ReviewKind, body: &str) -> R<()> {
        self.post(&self.pulls(&format!("/{n}/reviews")), &review_body(k, body))
            .map(|_| ())
    }

    fn diff(&self, n: u64) -> R<String> {
        self.get(
            &self.pulls(&format!("/{n}")),
            "application/vnd.github.v3.diff",
        )
    }

    fn transport(&self) -> Option<&dyn Transport> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{"data":{"search":{"nodes":[
      {"number":42,"title":"Faster QUIC dial","state":"OPEN","isDraft":false,"url":"https://github.com/a/b/pull/42",
       "updatedAt":"2024-05-06T07:08:09Z","additions":120,"deletions":30,"headRefName":"feat/quic","baseRefName":"main",
       "headRefOid":"abc123","reviewDecision":"APPROVED","mergeable":"MERGEABLE","author":{"login":"zak"},
       "comments":{"totalCount":3},
       "latestReviews":{"nodes":[{"author":{"login":"ana"},"state":"APPROVED","body":"lgtm"}]},
       "commits":{"nodes":[{"commit":{"statusCheckRollup":{"contexts":{"nodes":[
         {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":"https://ci/1"},
         {"__typename":"CheckRun","name":"test","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":""},
         {"__typename":"CheckRun","name":"clippy","status":"IN_PROGRESS","conclusion":null,"detailsUrl":null},
         {"__typename":"CheckRun","name":"docs","status":"COMPLETED","conclusion":"SKIPPED","detailsUrl":null},
         {"__typename":"StatusContext","context":"ci/legacy","state":"PENDING","targetUrl":"https://legacy"},
         {"__typename":"Other"}
       ]}}}}]}},
      {"number":40,"title":"Ignore rule cache","state":"MERGED","isDraft":true,"url":"u","updatedAt":"bad",
       "author":null,"commits":{"nodes":[]},"latestReviews":{"nodes":[]}},
      {}
    ]}}}"#;

    #[test]
    fn a_list_answer_becomes_summaries_and_skips_non_pull_nodes() {
        let data = graphql_data(LIST).unwrap();
        let prs: Vec<PrSummary> = data["search"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(parse_summary)
            .collect();
        assert_eq!(prs.len(), 2);
        let p = &prs[0];
        assert_eq!(
            (p.number, p.title.as_str(), p.state, p.draft),
            (42, "Faster QUIC dial", PrState::Open, false)
        );
        assert_eq!(
            (
                p.head_ref.as_str(),
                p.base_ref.as_str(),
                p.head_sha.as_str()
            ),
            ("feat/quic", "main", "abc123")
        );
        assert_eq!(
            (p.additions, p.deletions, p.comments, p.approvals),
            (120, 30, 3, 1)
        );
        assert_eq!(
            (p.decision, p.mergeable),
            (Decision::Approved, Mergeable::Yes)
        );
        assert_eq!(p.author, "zak");
        assert_eq!(p.updated, 1_714_979_289);
        assert_eq!(
            p.checks,
            ChecksSummary {
                passed: 1,
                failed: 1,
                pending: 2,
                skipped: 1
            }
        );
        let q = &prs[1];
        assert_eq!(
            (q.state, q.draft, q.author.as_str(), q.updated),
            (PrState::Merged, true, "ghost", 0)
        );
        assert_eq!(q.checks.total(), 0);
    }

    #[test]
    fn checks_map_conclusions_and_urls() {
        let data = graphql_data(LIST).unwrap();
        let checks = parse_checks(&data["search"]["nodes"][0]);
        let got: Vec<(&str, CheckState)> =
            checks.iter().map(|c| (c.name.as_str(), c.state)).collect();
        assert_eq!(
            got,
            vec![
                ("build", CheckState::Pass),
                ("test", CheckState::Fail),
                ("clippy", CheckState::Pending),
                ("docs", CheckState::Skipped),
                ("ci/legacy", CheckState::Pending),
            ]
        );
        assert_eq!(checks[0].url.as_deref(), Some("https://ci/1"));
        assert_eq!(checks[1].url, None);
    }

    const DETAIL: &str = r#"{"data":{"repository":{"mergeCommitAllowed":false,"squashMergeAllowed":true,"rebaseMergeAllowed":true,
      "pullRequest":{"number":7,"title":"t","state":"OPEN","body":"hello\nworld","author":{"login":"a"},
        "latestReviews":{"nodes":[{"author":{"login":"ana"},"state":"CHANGES_REQUESTED","body":"fix it"},
                                  {"author":{"login":"bo"},"state":"COMMENTED","body":""}]},
        "files":{"nodes":[{"path":"src/a.rs","additions":4,"deletions":1},{"additions":1}]}}}}}"#;

    #[test]
    fn a_detail_answer_carries_body_reviews_files_and_allowed_merge_methods() {
        let d = parse_detail(&graphql_data(DETAIL).unwrap()).unwrap();
        assert_eq!(d.summary.number, 7);
        assert_eq!(d.body, "hello\nworld");
        assert_eq!(d.merge_methods, vec![MergeHow::Squash, MergeHow::Rebase]);
        assert_eq!(d.reviews.len(), 2);
        assert_eq!(d.reviews[0].verdict, Verdict::ChangesRequested);
        assert_eq!(d.reviews[1].verdict, Verdict::Commented);
        assert_eq!(
            d.files,
            vec![PrFile {
                path: "src/a.rs".into(),
                additions: 4,
                deletions: 1
            }]
        );
        assert!(d.checks.is_empty());
    }

    #[test]
    fn missing_merge_flags_allow_every_method_and_a_missing_pr_is_none() {
        let data = json!({"repository":{"pullRequest":{"number":1}}});
        assert_eq!(
            parse_detail(&data).unwrap().merge_methods,
            MergeHow::ALL.to_vec()
        );
        assert!(parse_detail(&json!({"repository":{"pullRequest":null}})).is_none());
    }

    #[test]
    fn graphql_errors_without_data_surface_the_first_message() {
        let e = graphql_data(r#"{"errors":[{"message":"Could not resolve to a Repository"}]}"#)
            .unwrap_err();
        assert_eq!(
            e,
            ForgeError::Http(200, "Could not resolve to a Repository".into())
        );
        assert!(matches!(graphql_data("<html>"), Err(ForgeError::Decode(_))));
    }

    #[test]
    fn rest_error_bodies_keep_the_validation_details() {
        let body = r#"{"message":"Validation Failed","errors":[{"message":"A pull request already exists for a:feat."},"plain"]}"#;
        assert_eq!(
            error_message(body),
            "Validation Failed: A pull request already exists for a:feat.; plain"
        );
        assert_eq!(error_message(r#"{"message":"Not Found"}"#), "Not Found");
        assert_eq!(error_message("gateway down"), "gateway down");
    }

    #[test]
    fn a_created_pull_request_parses_from_the_rest_shape() {
        let v = json!({"number":9,"title":"New","state":"open","draft":true,"user":{"login":"zak"},
            "head":{"ref":"feat","sha":"def"},"base":{"ref":"main"},"html_url":"https://github.com/a/b/pull/9",
            "additions":3,"deletions":0,"comments":1,"updated_at":"2024-05-06T07:08:09Z","merged_at":null});
        let p = parse_rest_pr(&v).unwrap();
        assert_eq!((p.number, p.state, p.draft), (9, PrState::Open, true));
        assert_eq!(
            (
                p.head_ref.as_str(),
                p.head_sha.as_str(),
                p.base_ref.as_str()
            ),
            ("feat", "def", "main")
        );
        assert_eq!(p.url, "https://github.com/a/b/pull/9");
        assert!(parse_rest_pr(&json!({})).is_none());
        let merged = json!({"number":1,"state":"closed","merged_at":"2024-01-01T00:00:00Z"});
        assert_eq!(parse_rest_pr(&merged).unwrap().state, PrState::Merged);
    }

    #[test]
    fn request_bodies_match_the_rest_api() {
        let p = NewPr {
            title: "T".into(),
            body: "B".into(),
            head: "feat".into(),
            base: "main".into(),
            draft: true,
        };
        assert_eq!(
            create_body(&p),
            json!({"title":"T","head":"feat","base":"main","body":"B","draft":true})
        );
        assert_eq!(
            merge_body(MergeHow::Squash, "abc"),
            json!({"merge_method":"squash","sha":"abc"})
        );
        assert_eq!(
            review_body(ReviewKind::RequestChanges, "no"),
            json!({"event":"REQUEST_CHANGES","body":"no"})
        );
        assert_eq!(review_body(ReviewKind::Approve, "")["event"], "APPROVE");
        assert_eq!(review_body(ReviewKind::Comment, "x")["event"], "COMMENT");
    }

    #[test]
    fn search_text_follows_the_filter() {
        let all = PrFilter::default();
        assert_eq!(
            search_text("a", "b", &all),
            "repo:a/b is:pr is:open sort:updated-desc"
        );
        let f = PrFilter {
            state: PrStateFilter::Closed,
            who: PrWho::Mine,
        };
        assert_eq!(
            search_text("a", "b", &f),
            "repo:a/b is:pr is:closed is:unmerged author:@me sort:updated-desc"
        );
        let f = PrFilter {
            state: PrStateFilter::All,
            who: PrWho::ReviewRequested,
        };
        assert_eq!(
            search_text("a", "b", &f),
            "repo:a/b is:pr review-requested:@me sort:updated-desc"
        );
    }

    #[test]
    fn urls_follow_the_host() {
        let dotcom = GitHub::new(RemoteUrl {
            host: "github.com".into(),
            owner: "o".into(),
            repo: "r".into(),
        });
        assert_eq!(dotcom.graphql_url(), "https://api.github.com/graphql");
        assert_eq!(
            dotcom.pulls("/3/merge"),
            "https://api.github.com/repos/o/r/pulls/3/merge"
        );
        let ghe = GitHub::new(RemoteUrl {
            host: "ghe.example".into(),
            owner: "o".into(),
            repo: "r".into(),
        });
        assert_eq!(ghe.graphql_url(), "https://ghe.example/api/graphql");
        assert_eq!(ghe.pulls(""), "https://ghe.example/api/v3/repos/o/r/pulls");
    }

    #[test]
    fn without_a_token_every_call_says_how_to_get_one_and_never_touches_the_network() {
        let gh = GitHub::with_token_source(
            RemoteUrl {
                host: "github.com".into(),
                owner: "o".into(),
                repo: "r".into(),
            },
            Box::new(|_| None),
        );
        assert_eq!(
            gh.list(&PrFilter::default()),
            Err(ForgeError::NoToken(NO_TOKEN.into()))
        );
        assert_eq!(gh.diff(1), Err(ForgeError::NoToken(NO_TOKEN.into())));
        assert_eq!(
            gh.merge(1, MergeHow::Merge, "x"),
            Err(ForgeError::NoToken(NO_TOKEN.into()))
        );
    }

    #[test]
    fn the_query_texts_have_balanced_braces_and_no_leftover_placeholder() {
        for q in [Q_LIST, Q_CURRENT, Q_DETAIL] {
            let full = with_fields(q);
            assert!(!full.contains("__FIELDS__"));
            assert_eq!(
                full.matches('{').count(),
                full.matches('}').count(),
                "{full}"
            );
        }
    }
}
