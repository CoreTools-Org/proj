// decoders for GitHub answers (GraphQL nodes and REST bodies) and for workflow logs
use super::model::*;
use super::{ForgeError, R, parse_iso};
use serde_json::Value;

pub const LOG_LINES_MAX: usize = 20_000;

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_owned()
}

fn num(v: &Value) -> u32 {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn when(v: &Value) -> i64 {
    v.as_str().and_then(parse_iso).unwrap_or(0)
}

fn who(v: &Value) -> String {
    v["login"].as_str().unwrap_or("ghost").to_owned()
}

pub fn decode(text: &str) -> R<Value> {
    serde_json::from_str(text)
        .map_err(|e| ForgeError::Decode(format!("unexpected GitHub response: {e}")))
}

// the string at `key` of every element
pub fn names(v: &Value, key: &str) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|n| n[key].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_issue(n: &Value) -> Option<IssueSummary> {
    let number = n["number"].as_u64()?;
    Some(IssueSummary {
        number,
        title: s(&n["title"]),
        state: if n["state"].as_str() == Some("CLOSED") {
            IssueState::Closed
        } else {
            IssueState::Open
        },
        author: who(&n["author"]),
        labels: names(&n["labels"]["nodes"], "name"),
        assignees: names(&n["assignees"]["nodes"], "login"),
        comments: num(&n["comments"]["totalCount"]),
        updated: when(&n["updatedAt"]),
        url: s(&n["url"]),
    })
}

// the REST shape, as returned after creating an issue
pub fn parse_rest_issue(v: &Value) -> Option<IssueSummary> {
    let number = v["number"].as_u64()?;
    Some(IssueSummary {
        number,
        title: s(&v["title"]),
        state: if v["state"].as_str() == Some("closed") {
            IssueState::Closed
        } else {
            IssueState::Open
        },
        author: who(&v["user"]),
        labels: names(&v["labels"], "name"),
        assignees: names(&v["assignees"], "login"),
        comments: num(&v["comments"]),
        updated: when(&v["updated_at"]),
        url: s(&v["html_url"]),
    })
}

// `data` of the issue detail query
pub fn parse_issue_detail(data: &Value) -> Option<IssueDetail> {
    let i = &data["repository"]["issue"];
    let summary = parse_issue(i)?;
    let comments = i["comments"]["nodes"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| Comment {
                    author: who(&c["author"]),
                    body: s(&c["body"]),
                    created: when(&c["createdAt"]),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(IssueDetail {
        summary,
        body: s(&i["body"]),
        comments,
    })
}

pub fn parse_labels(text: &str) -> R<Vec<String>> {
    Ok(names(&decode(text)?, "name"))
}

fn status_of(v: &Value) -> RunStatus {
    match v.as_str() {
        Some("completed") => RunStatus::Done,
        Some("in_progress") => RunStatus::Running,
        _ => RunStatus::Queued,
    }
}

fn conclusion_of(v: &Value) -> Conclusion {
    match v.as_str() {
        Some("success") => Conclusion::Success,
        Some("failure" | "startup_failure") => Conclusion::Failure,
        Some("cancelled") => Conclusion::Cancelled,
        Some("skipped") => Conclusion::Skipped,
        Some("timed_out") => Conclusion::TimedOut,
        Some("action_required") => Conclusion::ActionRequired,
        Some("neutral" | "stale") => Conclusion::Neutral,
        _ => Conclusion::None,
    }
}

pub fn parse_run(v: &Value) -> Option<RunSummary> {
    let id = v["id"].as_u64()?;
    let started = match when(&v["run_started_at"]) {
        0 => when(&v["created_at"]),
        t => t,
    };
    let title = match v["display_title"].as_str() {
        Some(t) if !t.is_empty() => t.to_owned(),
        _ => s(&v["head_commit"]["message"])
            .lines()
            .next()
            .unwrap_or("")
            .to_owned(),
    };
    Some(RunSummary {
        id,
        number: v["run_number"].as_u64().unwrap_or(0),
        name: s(&v["name"]),
        title,
        branch: s(&v["head_branch"]),
        sha: s(&v["head_sha"]),
        event: s(&v["event"]),
        status: status_of(&v["status"]),
        conclusion: conclusion_of(&v["conclusion"]),
        started,
        updated: when(&v["updated_at"]),
        url: s(&v["html_url"]),
        attempt: num(&v["run_attempt"]),
        actor: who(&v["actor"]),
    })
}

pub fn parse_runs(text: &str) -> R<Vec<RunSummary>> {
    let v = decode(text)?;
    Ok(v["workflow_runs"]
        .as_array()
        .map(|a| a.iter().filter_map(parse_run).collect())
        .unwrap_or_default())
}

pub fn parse_jobs(text: &str) -> R<Vec<Job>> {
    let v = decode(text)?;
    let jobs = v["jobs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|j| {
                    let steps = j["steps"]
                        .as_array()
                        .map(|st| {
                            st.iter()
                                .map(|x| Step {
                                    name: s(&x["name"]),
                                    number: num(&x["number"]),
                                    status: status_of(&x["status"]),
                                    conclusion: conclusion_of(&x["conclusion"]),
                                    started: when(&x["started_at"]),
                                    completed: when(&x["completed_at"]),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(Job {
                        id: j["id"].as_u64()?,
                        name: s(&j["name"]),
                        status: status_of(&j["status"]),
                        conclusion: conclusion_of(&j["conclusion"]),
                        started: when(&j["started_at"]),
                        completed: when(&j["completed_at"]),
                        url: s(&j["html_url"]),
                        steps,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(jobs)
}

pub fn parse_release(v: &Value) -> Option<ReleaseSummary> {
    let id = v["id"].as_u64()?;
    let tag = s(&v["tag_name"]);
    let name = match v["name"].as_str() {
        Some(n) if !n.is_empty() => n.to_owned(),
        _ => tag.clone(),
    };
    let created = match when(&v["published_at"]) {
        0 => when(&v["created_at"]),
        t => t,
    };
    Some(ReleaseSummary {
        id,
        tag,
        name,
        body: s(&v["body"]),
        draft: v["draft"].as_bool().unwrap_or(false),
        prerelease: v["prerelease"].as_bool().unwrap_or(false),
        author: who(&v["author"]),
        created,
        url: s(&v["html_url"]),
        assets: u32::try_from(v["assets"].as_array().map_or(0, Vec::len)).unwrap_or(0),
    })
}

pub fn parse_releases(text: &str) -> R<Vec<ReleaseSummary>> {
    Ok(decode(text)?
        .as_array()
        .map(|a| a.iter().filter_map(parse_release).collect())
        .unwrap_or_default())
}

// `data` of the review threads query
pub fn parse_threads(data: &Value) -> Vec<Thread> {
    let nodes = &data["repository"]["pullRequest"]["reviewThreads"]["nodes"];
    let opt = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    nodes
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|n| {
                    let comments: Vec<ThreadComment> = n["comments"]["nodes"]
                        .as_array()
                        .map(|c| {
                            c.iter()
                                .map(|c| ThreadComment {
                                    author: who(&c["author"]),
                                    body: s(&c["body"]),
                                    created: when(&c["createdAt"]),
                                    url: s(&c["url"]),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(Thread {
                        id: n["id"].as_str()?.to_owned(),
                        path: s(&n["path"]),
                        line: opt(&n["line"]).or_else(|| opt(&n["originalLine"])),
                        start_line: opt(&n["startLine"]).or_else(|| opt(&n["originalStartLine"])),
                        resolved: n["isResolved"].as_bool().unwrap_or(false),
                        outdated: n["isOutdated"].as_bool().unwrap_or(false),
                        hunk: s(&n["comments"]["nodes"][0]["diffHunk"]),
                        comments,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

// issue numbers a branch name hints at: `feat/123-dial`, `issue-45`
pub fn branch_issue_numbers(branch: &str) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for seg in branch.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !seg.is_empty()
            && seg.len() <= 6
            && seg.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = seg.parse::<u64>()
            && n > 0
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out.truncate(5);
    out
}

// `#123` references in text; `owner/repo#1` and words like `abc#1` are skipped
pub fn body_issue_refs(text: &str) -> Vec<u64> {
    let b = text.as_bytes();
    let mut out: Vec<u64> = Vec::new();
    for (i, _) in text.match_indices('#') {
        if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'/' || b[i - 1] == b'_') {
            continue;
        }
        let digits: String = text[i + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n) = digits.parse::<u64>()
            && n > 0
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out.truncate(10);
    out
}

// `v1.2.3` to `v1.2.4`; None when the tag is not a plain dotted number
pub fn next_tag(prev: &str) -> Option<String> {
    let (v, rest) = match prev.strip_prefix('v') {
        Some(r) => ("v", r),
        None => ("", prev),
    };
    let mut parts: Vec<u64> = rest
        .split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    let last = parts.last_mut()?;
    *last += 1;
    let joined: Vec<String> = parts.iter().map(u64::to_string).collect();
    Some(format!("{v}{}", joined.join(".")))
}

// removes terminal escape sequences and other control characters
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => match it.next() {
                Some('[') => {
                    for n in it.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(n) = it.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            it.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn is_stamp(w: &str) -> bool {
    let b = w.as_bytes();
    b.len() >= 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && w.ends_with('Z')
        && b[..4].iter().all(u8::is_ascii_digit)
}

fn strip_stamp(l: &str) -> &str {
    let l = l.strip_prefix('\u{feff}').unwrap_or(l);
    match l.split_once(' ') {
        Some((w, rest)) if is_stamp(w) => rest,
        _ => l,
    }
}

// `gh run view --log` lines (`job<TAB>step<TAB>time text`) or raw API lines; keeps the last LOG_LINES_MAX, flag says some were dropped
pub fn parse_log(text: &str) -> (Vec<LogLine>, bool) {
    let mut out: Vec<LogLine> = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim_end_matches('\r');
        let parts: Vec<&str> = raw.splitn(3, '\t').collect();
        let (step, body) = if parts.len() == 3 && is_stamp(parts[2].split(' ').next().unwrap_or(""))
        {
            (strip_ansi(parts[1]), parts[2])
        } else {
            (String::new(), raw)
        };
        let body = strip_ansi(strip_stamp(body));
        let (kind, text) = if let Some(t) = body.strip_prefix("##[group]") {
            (LogKind::Group, t.to_owned())
        } else if body.starts_with("##[endgroup]") || body.starts_with("##[debug]") {
            continue;
        } else if let Some(t) = body.strip_prefix("##[error]") {
            (LogKind::Error, t.to_owned())
        } else if let Some(t) = body.strip_prefix("##[warning]") {
            (LogKind::Warn, t.to_owned())
        } else {
            (LogKind::Plain, body)
        };
        out.push(LogLine { step, text, kind });
    }
    let dropped = out.len() > LOG_LINES_MAX;
    if dropped {
        out.drain(..out.len() - LOG_LINES_MAX);
    }
    (out, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn issues_parse_from_graphql_and_rest() {
        let n = json!({"number":7,"title":"Crash","state":"CLOSED","url":"u","updatedAt":"2024-05-06T07:08:09Z",
            "author":{"login":"ana"},"comments":{"totalCount":3},
            "labels":{"nodes":[{"name":"bug"},{"name":"p1"}]},"assignees":{"nodes":[{"login":"zak"}]}});
        let i = parse_issue(&n).unwrap();
        assert_eq!(
            (i.number, i.state, i.comments, i.updated),
            (7, IssueState::Closed, 3, 1_714_979_289)
        );
        assert_eq!(
            (i.labels.clone(), i.assignees.clone(), i.author.as_str()),
            (
                vec!["bug".to_owned(), "p1".to_owned()],
                vec!["zak".to_owned()],
                "ana"
            )
        );
        assert!(parse_issue(&json!({})).is_none());
        let r = json!({"number":8,"title":"T","state":"open","user":{"login":"zak"},"labels":[{"name":"x"}],"assignees":[],"comments":0,"html_url":"h","updated_at":"2024-05-06T07:08:09Z"});
        let i = parse_rest_issue(&r).unwrap();
        assert_eq!(
            (i.number, i.state, i.url.as_str(), i.labels),
            (8, IssueState::Open, "h", vec!["x".to_owned()])
        );
    }

    #[test]
    fn an_issue_detail_carries_body_and_comments() {
        let d = json!({"repository":{"issue":{"number":1,"title":"t","state":"OPEN","body":"hello",
            "comments":{"nodes":[{"author":{"login":"bo"},"body":"me too","createdAt":"2024-05-06T07:08:09Z"},{"author":null,"body":"x"}]}}}});
        let i = parse_issue_detail(&d).unwrap();
        assert_eq!(i.body, "hello");
        assert_eq!(i.comments.len(), 2);
        assert_eq!(
            (i.comments[0].author.as_str(), i.comments[1].author.as_str()),
            ("bo", "ghost")
        );
        assert!(parse_issue_detail(&json!({"repository":{"issue":null}})).is_none());
    }

    const RUNS: &str = r#"{"total_count":2,"workflow_runs":[
      {"id":900,"run_number":12,"name":"CI","display_title":"Fix dial","head_branch":"feat/quic","head_sha":"abc","event":"push",
       "status":"in_progress","conclusion":null,"run_started_at":"2024-05-06T07:00:00Z","updated_at":"2024-05-06T07:01:00Z",
       "html_url":"https://github.com/a/b/actions/runs/900","run_attempt":2,"actor":{"login":"zak"}},
      {"id":901,"run_number":11,"name":"CI","head_branch":"main","status":"completed","conclusion":"failure",
       "created_at":"2024-05-06T06:00:00Z","updated_at":"2024-05-06T06:05:00Z","head_commit":{"message":"subject\n\nbody"}},
      {"name":"no id"}]}"#;

    #[test]
    fn runs_parse_status_conclusion_and_times() {
        let runs = parse_runs(RUNS).unwrap();
        assert_eq!(runs.len(), 2);
        let a = &runs[0];
        assert_eq!(
            (a.id, a.number, a.status, a.conclusion, a.attempt),
            (900, 12, RunStatus::Running, Conclusion::None, 2)
        );
        assert!(a.active());
        assert_eq!(a.outcome(), Outcome::Running);
        assert_eq!(a.seconds(a.started + 90), 90);
        let b = &runs[1];
        assert_eq!(
            (b.status, b.conclusion, b.title.as_str()),
            (RunStatus::Done, Conclusion::Failure, "subject")
        );
        assert_eq!(b.outcome(), Outcome::Fail);
        assert_eq!(
            b.seconds(i64::MAX),
            300,
            "a finished run keeps its duration"
        );
        assert!(matches!(parse_runs("<html>"), Err(ForgeError::Decode(_))));
    }

    #[test]
    fn jobs_carry_steps() {
        let t = r#"{"jobs":[{"id":5,"name":"build","status":"completed","conclusion":"success","started_at":"2024-05-06T07:00:00Z",
          "completed_at":"2024-05-06T07:02:00Z","html_url":"u","steps":[
          {"name":"Set up","number":1,"status":"completed","conclusion":"success","started_at":"2024-05-06T07:00:00Z","completed_at":"2024-05-06T07:00:05Z"},
          {"name":"Test","number":2,"status":"in_progress","conclusion":null}]},{"name":"no id"}]}"#;
        let jobs = parse_jobs(t).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].id, jobs[0].seconds(0)), (5, 120));
        assert_eq!(jobs[0].steps.len(), 2);
        assert_eq!(
            (jobs[0].steps[0].seconds(0), jobs[0].steps[1].outcome()),
            (5, Outcome::Running)
        );
    }

    #[test]
    fn releases_parse_with_fallbacks() {
        let t = r#"[{"id":1,"tag_name":"v1.0.0","name":"","body":"notes","draft":false,"prerelease":true,"author":{"login":"zak"},
          "published_at":"2024-05-06T07:08:09Z","html_url":"h","assets":[{},{}]},{"tag_name":"x"}]"#;
        let r = parse_releases(t).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(
            (
                r[0].name.as_str(),
                r[0].prerelease,
                r[0].assets,
                r[0].created
            ),
            ("v1.0.0", true, 2, 1_714_979_289)
        );
    }

    #[test]
    fn threads_parse_places_and_resolution() {
        let d = json!({"repository":{"pullRequest":{"reviewThreads":{"nodes":[
          {"id":"T1","isResolved":false,"isOutdated":false,"path":"src/a.rs","line":12,"startLine":10,
           "comments":{"nodes":[{"author":{"login":"ana"},"body":"fix","createdAt":"2024-05-06T07:08:09Z","url":"cu","diffHunk":"@@ -1 +1 @@"}]}},
          {"id":"T2","isResolved":true,"isOutdated":true,"path":"b.rs","line":null,"originalLine":4,"comments":{"nodes":[]}},
          {"path":"no id"}]}}}});
        let t = parse_threads(&d);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].place(), "src/a.rs:10-12");
        assert_eq!(t[0].hunk, "@@ -1 +1 @@");
        assert_eq!(
            (t[1].place().as_str(), t[1].resolved, t[1].outdated),
            ("b.rs:4", true, true)
        );
    }

    #[test]
    fn issue_references_come_from_branches_and_text() {
        assert_eq!(branch_issue_numbers("feat/123-dial"), vec![123]);
        assert_eq!(branch_issue_numbers("issue-45-and-46"), vec![45, 46]);
        assert!(branch_issue_numbers("main").is_empty());
        assert_eq!(
            body_issue_refs("Fixes #12 and closes #13, not acme/x#99 or abc#5; #12 again"),
            vec![12, 13]
        );
    }

    #[test]
    fn the_next_tag_bumps_the_last_number() {
        assert_eq!(next_tag("v1.2.3").as_deref(), Some("v1.2.4"));
        assert_eq!(next_tag("0.9").as_deref(), Some("0.10"));
        assert_eq!(next_tag("v1.0.0-rc1"), None);
        assert_eq!(next_tag("latest"), None);
    }

    #[test]
    fn ansi_sequences_are_removed() {
        assert_eq!(
            strip_ansi("\u{1b}[31mred\u{1b}[0m ok\u{1b}]0;title\u{7}!"),
            "red ok!"
        );
        assert_eq!(strip_ansi("a\tb\u{8}c"), "a    bc");
    }

    #[test]
    fn gh_logs_carry_steps_and_raw_logs_do_not() {
        let gh = "build\tSet up\t2024-05-06T07:00:00.1234567Z \u{1b}[32mhello\u{1b}[0m\nbuild\tTest\t2024-05-06T07:00:01.0000000Z ##[error]boom\n";
        let (l, cut) = parse_log(gh);
        assert!(!cut);
        assert_eq!(
            (l[0].step.as_str(), l[0].text.as_str(), l[0].kind),
            ("Set up", "hello", LogKind::Plain)
        );
        assert_eq!(
            (l[1].step.as_str(), l[1].text.as_str(), l[1].kind),
            ("Test", "boom", LogKind::Error)
        );
        let raw = "2024-05-06T07:00:00.1234567Z ##[group]Run tests\n2024-05-06T07:00:01Z ok\n2024-05-06T07:00:02Z ##[endgroup]\nplain\r\n";
        let (l, _) = parse_log(raw);
        assert_eq!(l.len(), 3);
        assert_eq!(
            (l[0].kind, l[0].text.as_str(), l[0].step.as_str()),
            (LogKind::Group, "Run tests", "")
        );
        assert_eq!(l[2].text, "plain");
    }

    #[test]
    fn long_logs_keep_the_tail() {
        let text: String = (0..LOG_LINES_MAX + 5)
            .map(|i| format!("line {i}\n"))
            .collect();
        let (l, cut) = parse_log(&text);
        assert!(cut);
        assert_eq!(l.len(), LOG_LINES_MAX);
        assert_eq!(l[0].text, "line 5");
    }
}
