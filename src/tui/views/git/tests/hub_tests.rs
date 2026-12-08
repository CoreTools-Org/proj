// the GitHub sub views: reducer rules, idle rules of the run watch, and renders at several sizes and depths
use super::super::hub::WATCH as WATCH_POLL;
use super::*;
use crate::git::forge::{
    Backend, BackendInfo,
    hub::{HubReq, HubResp},
    model::{
        Conclusion, IssueState, IssueSummary, IssueView, Job, LogKind, LogLine, NewIssue,
        NewRelease, ReleaseSummary, RunAct, RunDetail, RunScope, RunStatus, RunSummary, Step,
        Thread, ThreadComment,
    },
};

fn issue(n: u64, state: IssueState) -> IssueSummary {
    IssueSummary {
        number: n,
        title: format!("Crash {n}"),
        state,
        author: "ana".into(),
        labels: vec!["bug".into()],
        assignees: Vec::new(),
        comments: 2,
        updated: WALL_S - 3_600,
        url: format!("https://github.com/a/b/issues/{n}"),
    }
}

fn run(id: u64, status: RunStatus, conclusion: Conclusion) -> RunSummary {
    RunSummary {
        id,
        number: 12,
        name: "CI".into(),
        title: "Fix dial".into(),
        branch: "main".into(),
        sha: "abc".into(),
        event: "push".into(),
        status,
        conclusion,
        started: WALL_S - 120,
        updated: WALL_S - 60,
        url: format!("https://github.com/a/b/actions/runs/{id}"),
        attempt: 1,
        actor: "zak".into(),
    }
}

fn step(name: &str, n: u32, status: RunStatus, conclusion: Conclusion) -> Step {
    Step {
        name: name.into(),
        number: n,
        status,
        conclusion,
        started: WALL_S - 100,
        completed: WALL_S - 90,
    }
}

fn run_detail(id: u64, status: RunStatus, conclusion: Conclusion) -> RunDetail {
    let job = Job {
        id: 50,
        name: "build".into(),
        status,
        conclusion,
        started: WALL_S - 100,
        completed: WALL_S - 60,
        url: "https://github.com/a/b/actions/runs/1/job/50".into(),
        steps: vec![
            step("Set up", 1, RunStatus::Done, Conclusion::Success),
            step("Test", 2, status, conclusion),
        ],
    };
    RunDetail {
        run: run(id, status, conclusion),
        jobs: vec![job],
    }
}

fn release(tag: &str, draft: bool) -> ReleaseSummary {
    ReleaseSummary {
        id: 1,
        tag: tag.into(),
        name: format!("Release {tag}"),
        body: "Faster dial.\n\n- tuned config".into(),
        draft,
        prerelease: false,
        author: "zak".into(),
        created: WALL_S - 86_400,
        url: format!("https://github.com/a/b/releases/tag/{tag}"),
        assets: 2,
    }
}

fn thread(resolved: bool, outdated: bool) -> Thread {
    Thread {
        id: "T1".into(),
        path: "src/net/quic.rs".into(),
        line: Some(12),
        start_line: Some(11),
        resolved,
        outdated,
        hunk: "@@ -8,4 +10,5 @@\n ctx a\n-old\n+added b\n+added c\n ctx d".into(),
        comments: vec![ThreadComment {
            author: "ana".into(),
            body: "Use this:\n```suggestion\nlet cfg = tuned(cfg);\n```".into(),
            created: WALL_S - 600,
            url: "https://github.com/a/b/pull/1#r1".into(),
        }],
    }
}

fn hub(h: &mut H, r: HubResp) {
    h.forge(ForgeResp::Hub(r));
}

fn hub_req(a: &Act) -> Option<&HubReq> {
    match a {
        Act::Forge(ForgeReq::Hub(r)) => Some(r),
        _ => None,
    }
}

fn asked(h: &H, want: &HubReq) -> bool {
    h.acts.iter().any(|a| hub_req(a) == Some(want))
}

fn toast_of(acts: &[Act], level: Level) -> Option<String> {
    acts.iter().find_map(|a| match a {
        Act::Toast(l, t) if *l == level => Some(t.clone()),
        _ => None,
    })
}

// the view is shown, its status is loaded and the remote is a GitHub one
fn ready() -> H {
    let mut h = H::loaded();
    h.git(GitResp::Remote(Some("git@github.com:a/b.git".into())));
    h.take();
    h
}

fn quiet(h: &mut H) {
    h.settle();
    h.v.hub.settle();
    h.v.hub.actions.detail_at = None;
    h.v.hub.issues.detail_at = None;
}

#[test]
fn hub_keys_open_the_github_group_and_angle_brackets_cycle_inside_each_group() {
    let mut h = ready();
    for (c, tab) in [
        ('I', Tab::Issues),
        ('W', Tab::Actions),
        ('E', Tab::Releases),
        ('V', Tab::Review),
    ] {
        h.key(c);
        assert_eq!(h.v.tab(), tab);
    }
    h.key('I');
    h.key('>');
    assert_eq!(h.v.tab(), Tab::Actions);
    h.key('<');
    h.key('<');
    assert_eq!(h.v.tab(), Tab::Review, "the group wraps");
    h.key('S');
    h.key('<');
    assert_eq!(h.v.tab(), Tab::Prs, "the git group cycles as before");
    h.ev(Ev::Click(Hit::Tab(Tab::Releases.index())));
    assert_eq!(h.v.tab(), Tab::Releases);
}

#[test]
fn the_issues_tab_loads_the_open_list_and_fetches_the_detail_of_the_selection() {
    let mut h = ready();
    h.key('I');
    assert!(asked(&h, &HubReq::Issues(IssueView::Open)));
    h.take();
    hub(
        &mut h,
        HubResp::Issues(
            IssueView::Open,
            vec![issue(1, IssueState::Open), issue(2, IssueState::Closed)],
        ),
    );
    assert_eq!(h.v.hub.issues.list.len(), 2);
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(asked(&h, &HubReq::Issue(1)));
    h.take();
    h.key('j');
    assert_eq!(h.v.hub.issues.nav.sel, 1);
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(asked(&h, &HubReq::Issue(2)));
}

#[test]
fn answers_older_than_the_latest_request_are_ignored() {
    let mut h = ready();
    h.generation = 5;
    h.key('I');
    h.generation = 4;
    hub(
        &mut h,
        HubResp::Issues(IssueView::Open, vec![issue(1, IssueState::Open)]),
    );
    assert!(h.v.hub.issues.list.is_empty());
    h.generation = 5;
    hub(
        &mut h,
        HubResp::Issues(IssueView::Open, vec![issue(1, IssueState::Open)]),
    );
    assert_eq!(h.v.hub.issues.list.len(), 1);
    hub(
        &mut h,
        HubResp::Issues(
            IssueView::Closed,
            vec![issue(9, IssueState::Closed), issue(8, IssueState::Closed)],
        ),
    );
    assert_eq!(
        h.v.hub.issues.list.len(),
        1,
        "an answer for another filter is dropped"
    );
}

fn issues_loaded() -> H {
    let mut h = ready();
    h.key('I');
    h.take();
    hub(
        &mut h,
        HubResp::Issues(
            IssueView::Open,
            vec![issue(1, IssueState::Open), issue(2, IssueState::Closed)],
        ),
    );
    h.take();
    h
}

#[test]
fn a_new_issue_needs_a_title_and_sends_labels_and_body() {
    let mut h = issues_loaded();
    h.key('n');
    assert!(h.v.captures_text());
    h.ctrl('s');
    assert!(warn_text(&h.acts).unwrap().contains("needs a title"));
    assert!(h.v.overlay.is_some());
    h.take();
    h.type_str("Crash on start");
    h.press(KeyCode::Tab);
    h.type_str("bug, p1,bug");
    h.press(KeyCode::Tab);
    h.type_str("steps");
    h.ctrl('s');
    let want = NewIssue {
        title: "Crash on start".into(),
        body: "steps".into(),
        labels: vec!["bug".into(), "p1".into()],
    };
    assert!(asked(&h, &HubReq::IssueCreate(want)));
    assert!(h.v.overlay.is_none());
}

#[test]
fn comments_close_assign_labels_and_filters_send_the_matching_requests() {
    let mut h = issues_loaded();
    h.key('c');
    h.ctrl('s');
    assert!(warn_text(&h.acts).unwrap().contains("comment"));
    h.take();
    h.type_str("me too");
    h.ctrl('s');
    assert!(asked(
        &h,
        &HubReq::IssueComment {
            n: 1,
            body: "me too".into()
        }
    ));
    h.take();
    h.key('X');
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    h.key('y');
    assert!(asked(&h, &HubReq::IssueState { n: 1, open: false }));
    h.take();
    h.key('j');
    h.key('X');
    h.key('y');
    assert!(
        asked(&h, &HubReq::IssueState { n: 2, open: true }),
        "a closed issue is reopened"
    );
    h.take();
    h.key('a');
    assert!(asked(&h, &HubReq::IssueAssign { n: 2, assign: true }));
    h.key('A');
    assert!(asked(
        &h,
        &HubReq::IssueAssign {
            n: 2,
            assign: false
        }
    ));
    h.take();
    h.key('l');
    assert!(
        asked(&h, &HubReq::Labels),
        "the repository labels are fetched for the form"
    );
    h.type_str("docs");
    h.press(KeyCode::Tab);
    h.type_str("bug");
    h.ctrl('s');
    assert!(asked(
        &h,
        &HubReq::IssueLabels {
            n: 2,
            add: vec!["docs".into()],
            remove: vec!["bug".into()]
        }
    ));
    h.take();
    h.key('f');
    assert!(asked(&h, &HubReq::Issues(IssueView::Closed)));
    assert_eq!(toast_of(&h.acts, Level::Ok).as_deref(), Some("closed"));
}

#[test]
fn issue_links_open_in_the_browser_and_copy() {
    let mut h = issues_loaded();
    h.key('O');
    assert!(h.has(|a| matches!(a, Act::OpenUrl(u) if u == "https://github.com/a/b/issues/1")));
    h.take();
    h.key('y');
    assert!(h.has(|a| matches!(a, Act::Clipboard(u) if u == "https://github.com/a/b/issues/1")));
}

#[test]
fn issue_results_refresh_the_detail_and_failures_are_reported() {
    let mut h = issues_loaded();
    hub(&mut h, HubResp::Done("issue-comment"));
    assert!(asked(&h, &HubReq::Issue(1)));
    h.take();
    hub(&mut h, HubResp::Done("issue-state"));
    assert!(asked(&h, &HubReq::Issues(IssueView::Open)));
    h.take();
    h.v.hub.issues.loading = true;
    hub(&mut h, HubResp::Failed("issues", "rate limited".into()));
    assert!(!h.v.hub.issues.loading);
    assert!(
        toast_of(&h.acts, Level::Err)
            .unwrap()
            .contains("rate limited")
    );
}

#[test]
fn the_linked_view_of_a_pull_request_asks_for_its_issues() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    h.key('i');
    assert_eq!(h.v.tab(), Tab::Issues);
    assert!(asked(
        &h,
        &HubReq::Linked {
            pr: Some(1),
            branch: "main".into()
        }
    ));
    h.take();
    hub(&mut h, HubResp::Linked(vec![issue(7, IssueState::Open)]));
    assert_eq!(h.v.hub.issues.list[0].number, 7);
    h.key('f');
    assert!(
        asked(&h, &HubReq::Issues(IssueView::Open)),
        "the filter wraps around to open"
    );
}

fn runs_loaded(status: RunStatus, conclusion: Conclusion) -> H {
    let mut h = ready();
    h.key('W');
    h.take();
    hub(
        &mut h,
        HubResp::Runs(
            RunScope::Branch("main".into()),
            vec![
                run(900, status, conclusion),
                run(901, RunStatus::Done, Conclusion::Failure),
            ],
        ),
    );
    h.take();
    h
}

#[test]
fn the_actions_tab_lists_runs_of_the_branch_and_f_widens_to_the_repository() {
    let mut h = ready();
    h.key('W');
    assert!(asked(&h, &HubReq::Runs(RunScope::Branch("main".into()))));
    h.take();
    h.key('f');
    assert!(asked(&h, &HubReq::Runs(RunScope::Repo)));
    hub(
        &mut h,
        HubResp::Runs(
            RunScope::Branch("main".into()),
            vec![run(1, RunStatus::Done, Conclusion::Success)],
        ),
    );
    assert!(
        h.v.hub.actions.list.is_empty(),
        "the branch answer no longer matches the scope"
    );
}

#[test]
fn entering_a_running_run_watches_it_with_a_five_second_poll_that_stops_when_it_finishes() {
    let mut h = runs_loaded(RunStatus::Running, Conclusion::None);
    h.press(KeyCode::Enter);
    assert!(asked(&h, &HubReq::Run(900)));
    assert_eq!(h.v.hub.actions.watching, Some(900));
    h.take();
    h.advance(1_000);
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Running, Conclusion::None)),
    );
    quiet(&mut h);
    let (epoch, now) = (h.t0, h.t0 + Duration::from_millis(1_000));
    assert_eq!(
        h.v.deadline_core(now, epoch, true),
        Some(now + WATCH_POLL),
        "the next poll is five seconds out"
    );
    assert_eq!(
        h.v.deadline_core(now, epoch, false),
        None,
        "an unfocused view never polls"
    );
    h.advance(5_000);
    h.ev(Ev::Tick);
    assert!(asked(&h, &HubReq::Run(900)));
    h.take();
    quiet(&mut h);
    assert_eq!(
        h.v.deadline_core(h.t0 + Duration::from_millis(6_000), epoch, true),
        None,
        "no second poll while one is in flight"
    );
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Done, Conclusion::Success)),
    );
    assert_eq!(h.v.hub.actions.watching, None);
    assert!(
        toast_of(&h.acts, Level::Ok)
            .unwrap()
            .contains("finished: success")
    );
    assert!(
        h.has(|a| matches!(a, Act::Forge(ForgeReq::Current { branch }) if branch == "main")),
        "the pull request panel is refreshed"
    );
    quiet(&mut h);
    assert_eq!(
        h.v.deadline_core(h.t0 + Duration::from_millis(6_000), epoch, true),
        None,
        "polling stops when the run is done"
    );
}

#[test]
fn the_watch_pauses_while_hidden_or_unfocused_and_resumes_on_return() {
    let mut h = runs_loaded(RunStatus::Running, Conclusion::None);
    h.press(KeyCode::Enter);
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Running, Conclusion::None)),
    );
    h.take();
    h.focused = false;
    h.advance(6_000);
    h.ev(Ev::Tick);
    assert!(!asked(&h, &HubReq::Run(900)), "no request while unfocused");
    h.focused = true;
    h.ev(Ev::Focus(true));
    assert!(asked(&h, &HubReq::Run(900)), "focus brings the poll back");
    h.take();
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Running, Conclusion::None)),
    );
    h.ev(Ev::Hidden);
    assert_eq!(h.v.hub.actions.watch_at, None);
    quiet(&mut h);
    assert_eq!(
        h.v.deadline_core(h.t0 + Duration::from_millis(7_000), h.t0, true),
        None
    );
    h.ev(Ev::Shown);
    assert!(asked(&h, &HubReq::Run(900)));
}

#[test]
fn w_toggles_the_watch_and_finished_runs_cannot_be_watched() {
    let mut h = runs_loaded(RunStatus::Running, Conclusion::None);
    h.key('w');
    assert_eq!(h.v.hub.actions.watching, Some(900));
    assert!(asked(&h, &HubReq::Run(900)));
    h.take();
    h.key('w');
    assert_eq!(h.v.hub.actions.watching, None);
    h.key('j');
    h.take();
    h.key('w');
    assert!(warn_text(&h.acts).unwrap().contains("finished"));
}

#[test]
fn rerun_and_cancel_ask_first_and_cancel_needs_a_running_run() {
    let mut h = runs_loaded(RunStatus::Running, Conclusion::None);
    h.key('R');
    assert!(
        !asked(
            &h,
            &HubReq::RunAct {
                run: 900,
                act: RunAct::Rerun
            }
        ),
        "nothing is sent before the answer"
    );
    h.key('y');
    assert!(asked(
        &h,
        &HubReq::RunAct {
            run: 900,
            act: RunAct::Rerun
        }
    ));
    h.take();
    h.key('e');
    h.key('y');
    assert!(asked(
        &h,
        &HubReq::RunAct {
            run: 900,
            act: RunAct::RerunFailed
        }
    ));
    h.take();
    h.key('X');
    h.key('y');
    assert!(asked(
        &h,
        &HubReq::RunAct {
            run: 900,
            act: RunAct::Cancel
        }
    ));
    h.take();
    h.key('j');
    h.key('X');
    assert!(warn_text(&h.acts).unwrap().contains("not running"));
    assert!(h.v.overlay.is_none());
    h.take();
    h.key('R');
    h.key('n');
    assert!(h.acts.is_empty(), "declining does nothing");
    hub(&mut h, HubResp::Done("run-act"));
    assert!(asked(&h, &HubReq::Runs(RunScope::Branch("main".into()))));
    assert_eq!(h.v.hub.actions.watching, Some(901), "a re-run is watched");
}

fn log_lines() -> Vec<LogLine> {
    let l = |step: &str, text: &str, kind| LogLine {
        step: step.into(),
        text: text.into(),
        kind,
    };
    vec![
        l("Set up", "hello", LogKind::Plain),
        l("Set up", "world\u{1b}[31m\u{202e}", LogKind::Plain),
        l("Test", "boom happened", LogKind::Error),
        l("Test", "second boom", LogKind::Plain),
    ]
}

#[test]
fn a_step_opens_its_log_with_search_and_match_jumps() {
    let mut h = runs_loaded(RunStatus::Done, Conclusion::Failure);
    h.press(KeyCode::Enter);
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Done, Conclusion::Failure)),
    );
    h.take();
    h.key('j');
    h.key('j');
    assert_eq!(h.v.hub.actions.cursor, 2, "job, then its two steps");
    h.press(KeyCode::Enter);
    assert!(asked(
        &h,
        &HubReq::JobLog {
            run: 900,
            job: 50,
            failed_only: false
        }
    ));
    h.take();
    hub(
        &mut h,
        HubResp::Log {
            run: 900,
            job: 50,
            lines: log_lines(),
            truncated: false,
        },
    );
    let log = h.v.hub.actions.log.as_ref().unwrap();
    assert_eq!(log.shown.len(), 2, "only the lines of the step");
    h.key('/');
    h.type_str("boom");
    h.ctrl('s');
    let log = h.v.hub.actions.log.as_ref().unwrap();
    assert_eq!((log.hits.clone(), log.query.as_str()), (vec![0, 1], "boom"));
    h.key('n');
    assert_eq!(h.v.hub.actions.log.as_ref().unwrap().at, 1);
    h.key('N');
    assert_eq!(h.v.hub.actions.log.as_ref().unwrap().at, 0);
    h.press(KeyCode::Esc);
    assert!(h.v.hub.actions.log.is_none());
    assert_eq!(h.v.pane(), Pane::Detail, "escape leaves the log first");
    h.press(KeyCode::Esc);
    assert_eq!(h.v.pane(), Pane::List);
}

#[test]
fn a_job_row_opens_the_whole_log_and_l_asks_for_the_failed_steps_only() {
    let mut h = runs_loaded(RunStatus::Done, Conclusion::Failure);
    h.press(KeyCode::Enter);
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Done, Conclusion::Failure)),
    );
    h.take();
    h.key('l');
    assert!(asked(
        &h,
        &HubReq::JobLog {
            run: 900,
            job: 50,
            failed_only: true
        }
    ));
    hub(
        &mut h,
        HubResp::Log {
            run: 900,
            job: 50,
            lines: log_lines(),
            truncated: true,
        },
    );
    let log = h.v.hub.actions.log.as_ref().unwrap();
    assert_eq!((log.shown.len(), log.truncated), (4, true));
    hub(&mut h, HubResp::Failed("log", "log is gone".into()));
    assert!(h.v.hub.actions.log.is_none());
}

#[test]
fn the_latest_run_shows_in_the_pull_request_pane_and_polls_while_it_runs() {
    let mut h = full();
    let mut r = run(12, RunStatus::Running, Conclusion::None);
    r.branch = "feat/quic".into();
    h.forge(ForgeResp::Latest(Some(r)));
    assert_eq!(h.v.latest_run().map(|r| r.id), Some(12));
    assert_eq!(
        h.v.poll_at,
        Some(h.t0 + POLL),
        "a running run polls like pending checks"
    );
    h.key('#');
    let t = text_of(&render(&mut h, 120, 30, Depth::True, 2_000).0);
    assert!(
        t.contains("Actions") && t.contains("CI #12") && t.contains("running"),
        "{t}"
    );
    h.advance(15_000);
    h.take();
    h.ev(Ev::Tick);
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Refresh))));
    let mut other = run(13, RunStatus::Done, Conclusion::Success);
    other.branch = "elsewhere".into();
    h.forge(ForgeResp::Latest(Some(other)));
    let t = text_of(&render(&mut h, 120, 30, Depth::True, 2_000).0);
    assert!(
        !t.contains("CI #13"),
        "a run of another branch is not shown"
    );
}

#[test]
fn the_backend_is_kept_for_the_ui_and_named_in_panel_titles() {
    let mut h = ready();
    assert!(h.v.backend().is_none());
    h.forge(ForgeResp::Backend(BackendInfo {
        backend: Backend::Gh,
        host: "github.com".into(),
        gh_version: Some("2.40.1".into()),
    }));
    assert_eq!(h.v.backend().unwrap().label(), "gh 2.40.1");
    h.key('I');
    let t = text_of(&render(&mut h, 100, 30, Depth::True, 2_000).0);
    assert!(
        t.contains("╭─ Issues") && t.contains("open · gh 2.40.1 ─╮"),
        "the filter and the backend sit in the list's border: {t}"
    );
}

#[test]
fn releases_list_show_notes_and_create_from_the_branch_with_the_next_tag() {
    let mut h = ready();
    h.key('E');
    assert!(asked(&h, &HubReq::Releases));
    h.take();
    hub(
        &mut h,
        HubResp::Releases(vec![release("v1.2.3", false), release("v1.3.0-rc", true)]),
    );
    h.key('n');
    assert_eq!(h.form_text(0).as_deref(), Some("v1.2.4"));
    assert!(
        warn_text(&h.acts).unwrap().contains("not pushed"),
        "the status has a commit ahead"
    );
    h.take();
    h.press(KeyCode::Tab);
    h.type_str("Big one");
    h.press(KeyCode::Tab);
    h.type_str("notes");
    h.press(KeyCode::Tab);
    h.key(' ');
    h.ctrl('s');
    let want = NewRelease {
        tag: "v1.2.4".into(),
        title: "Big one".into(),
        notes: "notes".into(),
        target: "main".into(),
        draft: true,
        prerelease: false,
    };
    assert!(asked(&h, &HubReq::ReleaseCreate(want)));
    h.take();
    hub(&mut h, HubResp::ReleaseCreated(release("v1.2.4", true)));
    assert!(toast_of(&h.acts, Level::Ok).unwrap().contains("v1.2.4"));
    assert!(asked(&h, &HubReq::Releases), "the list is reloaded");
    h.take();
    h.key('O');
    assert!(h.has(|a| matches!(a, Act::OpenUrl(u) if u.ends_with("v1.2.3"))));
}

#[test]
fn a_release_needs_a_tag_without_spaces() {
    let mut h = ready();
    h.key('E');
    hub(&mut h, HubResp::Releases(Vec::new()));
    h.key('n');
    assert_eq!(h.form_text(0).as_deref(), Some(""));
    h.take();
    h.ctrl('s');
    assert!(warn_text(&h.acts).unwrap().contains("tag"));
    h.type_str("a b");
    h.ctrl('s');
    assert!(h.v.overlay.is_some());
}

fn review_ready(t: Thread) -> H {
    let mut h = ready();
    let ok = ChecksSummary {
        passed: 1,
        failed: 0,
        pending: 0,
        skipped: 0,
    };
    h.forge(ForgeResp::Current(Some(pr(1, ok))));
    h.key('V');
    assert!(asked(&h, &HubReq::Threads(1)));
    h.take();
    hub(&mut h, HubResp::Threads(1, vec![t]));
    h.take();
    h
}

#[test]
fn a_suggestion_is_applied_through_the_git_worker_after_a_confirmation() {
    let mut h = review_ready(thread(false, false));
    h.key('a');
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    assert!(h.acts.is_empty());
    h.key('y');
    let want = GitReq::ApplySuggestion {
        path: "src/net/quic.rs".into(),
        start: 11,
        end: 12,
        lines: vec!["let cfg = tuned(cfg);".into()],
        expect: vec!["added b".into(), "added c".into()],
    };
    assert!(h.has(|a| is_git(a, &want)));
    h.take();
    h.git(GitResp::Done {
        op: "suggestion",
        out: String::new(),
    });
    assert!(
        toast_of(&h.acts, Level::Ok)
            .unwrap()
            .contains("applied the suggestion")
    );
    assert!(
        h.has(|a| is_git(a, &GitReq::Status)),
        "the status is read again"
    );
}

#[test]
fn outdated_threads_have_no_suggestion_and_guests_cannot_apply() {
    let mut h = review_ready(thread(false, true));
    h.key('a');
    assert!(warn_text(&h.acts).unwrap().contains("no suggested change"));
    let mut g = review_ready(thread(false, false));
    g.access = Access {
        write: Err("commits are made on the host".into()),
        banner: None,
        held: false,
    };
    g.key('a');
    assert!(g.v.overlay.is_none());
    assert!(
        warn_text(&g.acts)
            .unwrap()
            .contains("commits are made on the host")
    );
}

#[test]
fn threads_take_replies_and_resolve_both_ways_and_submit_a_review() {
    let mut h = review_ready(thread(false, false));
    h.key('c');
    h.ctrl('s');
    assert!(warn_text(&h.acts).unwrap().contains("reply"));
    h.take();
    h.type_str("done");
    h.ctrl('s');
    assert!(asked(
        &h,
        &HubReq::ThreadReply {
            thread: "T1".into(),
            body: "done".into()
        }
    ));
    h.take();
    h.key('u');
    assert!(asked(
        &h,
        &HubReq::ThreadResolve {
            thread: "T1".into(),
            resolve: true
        }
    ));
    h.take();
    hub(&mut h, HubResp::Done("thread-resolve"));
    assert!(asked(&h, &HubReq::Threads(1)));
    h.take();
    hub(&mut h, HubResp::Threads(1, vec![thread(true, false)]));
    h.key('u');
    assert!(asked(
        &h,
        &HubReq::ThreadResolve {
            thread: "T1".into(),
            resolve: false
        }
    ));
    h.take();
    h.key('v');
    h.press(KeyCode::Tab);
    h.type_str("looks good");
    h.ctrl('s');
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Review { n: 1, kind: ReviewKind::Comment, body }) if body == "looks good")));
}

#[test]
fn t_in_the_pull_requests_opens_its_threads() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    h.key('j');
    h.key('t');
    assert_eq!(h.v.tab(), Tab::Review);
    assert!(asked(&h, &HubReq::Threads(2)));
}

#[test]
fn without_a_forge_every_github_tab_says_why_and_keys_do_nothing() {
    let mut h = ready();
    h.key('I');
    h.take();
    h.forge(ForgeResp::NoForge(
        "run gh auth login, or set GH_TOKEN".into(),
    ));
    for c in ['I', 'W', 'E', 'V'] {
        h.key(c);
        h.key('n');
        assert!(h.v.overlay.is_none());
        let t = text_of(&render(&mut h, 80, 24, Depth::True, 1_000).0);
        assert!(t.contains("run gh auth login, or set GH_TOKEN"), "{c}: {t}");
    }
}

fn hub_full() -> H {
    let mut h = full();
    h.forge(ForgeResp::Backend(BackendInfo {
        backend: Backend::Gh,
        host: "github.com".into(),
        gh_version: Some("2.40.1".into()),
    }));
    let mut bad = issue(2, IssueState::Closed);
    bad.title = "hostile \u{1b}[31m title \u{202e}".into();
    hub(
        &mut h,
        HubResp::Issues(IssueView::Open, vec![issue(1, IssueState::Open), bad]),
    );
    hub(
        &mut h,
        HubResp::Issue(crate::git::forge::model::IssueDetail {
            summary: issue(1, IssueState::Open),
            body: "It crashes\u{1b}[2J on start.\nSecond line.".into(),
            comments: vec![crate::git::forge::model::Comment {
                author: "bo".into(),
                body: "same here\u{202e}".into(),
                created: WALL_S - 60,
            }],
        }),
    );
    hub(
        &mut h,
        HubResp::Runs(
            RunScope::Branch("main".into()),
            vec![
                run(900, RunStatus::Running, Conclusion::None),
                run(901, RunStatus::Done, Conclusion::Failure),
            ],
        ),
    );
    hub(
        &mut h,
        HubResp::Run(run_detail(900, RunStatus::Running, Conclusion::None)),
    );
    hub(
        &mut h,
        HubResp::Releases(vec![release("v1.2.3", false), release("v1.3.0-rc", true)]),
    );
    let mut t = thread(false, false);
    t.comments[0].body.push_str("\nplain\u{1b}[0m text");
    hub(&mut h, HubResp::Threads(1, vec![t, thread(true, true)]));
    h.take();
    h
}

#[test]
fn every_github_tab_lays_out_at_every_size_and_depth_without_escapes() {
    for tab_key in ['I', 'W', 'E', 'V'] {
        for open_detail in [false, true] {
            let mut h = hub_full();
            h.key(tab_key);
            if open_detail {
                h.press(KeyCode::Enter);
            }
            h.take();
            for (w, ht) in SIZES.iter().copied().chain([(40, 12)]) {
                for depth in DEPTHS {
                    let (buf, _) = render(&mut h, w, ht, depth, 2_000);
                    no_hidden_cells(
                        &buf,
                        &format!("{tab_key} detail={open_detail} {w}x{ht} {depth:?}"),
                    );
                }
            }
        }
    }
}

#[test]
fn the_log_viewer_and_the_hub_forms_lay_out_at_every_size_without_escapes() {
    for (w, ht) in SIZES {
        let mut h = hub_full();
        h.key('W');
        h.press(KeyCode::Enter);
        h.key('j');
        h.press(KeyCode::Enter);
        hub(
            &mut h,
            HubResp::Log {
                run: 900,
                job: 50,
                lines: log_lines(),
                truncated: true,
            },
        );
        h.key('/');
        h.type_str("boom");
        h.ctrl('s');
        for depth in DEPTHS {
            let (buf, _) = render(&mut h, w, ht, depth, 2_000);
            no_hidden_cells(&buf, &format!("log {w}x{ht} {depth:?}"));
        }
        for (key, tab) in [('n', 'I'), ('n', 'E'), ('c', 'V')] {
            let mut f = hub_full();
            f.key(tab);
            f.key(key);
            f.type_str("typed\u{1b} text");
            let (buf, _) = render(&mut f, w, ht, Depth::True, 2_000);
            no_hidden_cells(&buf, &format!("form {tab}{key} {w}x{ht}"));
        }
    }
}

fn rows_of(buf: &Buffer) -> Vec<String> {
    (0..buf.area.height).map(|y| row_text(buf, y)).collect()
}

#[test]
fn issues_at_135x30_show_the_list_and_the_detail_beside_it() {
    let mut h = hub_full();
    h.key('I');
    let (buf, hits) = render(&mut h, 135, 30, Depth::True, 2_000);
    let rows = rows_of(&buf);
    assert!(
        rows[0].starts_with("╭─ Git") && col(&rows[0], "╭─ Issues 2") == Some(20),
        "the Git box, then the list with its count: {}",
        rows[0]
    );
    assert!(
        rows[0].contains("open · gh 2.40.1 ─╮"),
        "the filter and the backend in the list's border: {}",
        rows[0]
    );
    assert!(
        rows.iter().any(|r| r.starts_with("│ ▌ Issues")),
        "the open entry in the rail: {rows:#?}"
    );
    assert!(
        rows.iter().any(|r| r.contains("▌ #1 Crash 1 [bug]")),
        "the selected issue: {rows:#?}"
    );
    let t = text_of(&buf);
    assert!(
        t.contains("open  by ana  1 h") && t.contains("Labels") && t.contains("It crashes"),
        "{t}"
    );
    assert!(t.contains("same here"));
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Tab(_)))
            .count(),
        9
    );
    for (r, _) in &hits {
        assert!(r.right() <= 135 && r.bottom() <= 30, "{r:?}");
    }
}

#[test]
fn issues_on_a_compact_screen_stack_the_detail_under_the_list() {
    let mut h = hub_full();
    h.key('I');
    let (buf, hits) = render(&mut h, 80, 40, Depth::True, 2_000);
    let rows = rows_of(&buf);
    assert!(
        rows[0].contains("Issues") && rows[0].contains("Releases"),
        "the switcher shows the GitHub group: {}",
        rows[0]
    );
    let list = rows.iter().position(|r| r.starts_with("╭─ Issues 2"));
    let detail = rows.iter().position(|r| r.starts_with("╭─ #1"));
    assert!(
        list == Some(1) && detail.is_some_and(|d| d > 1),
        "the list, then its detail: {rows:#?}"
    );
    assert!(text_of(&buf).contains("same here"));
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Tab(_)))
            .count(),
        5
    );
}

#[test]
fn actions_at_135x30_show_runs_jobs_steps_and_the_watch_note() {
    let mut h = hub_full();
    h.key('W');
    h.v.hub.actions.watching = Some(900);
    let (buf, _) = render(&mut h, 135, 30, Depth::True, 2_000);
    let t = text_of(&buf);
    assert!(
        t.contains("╭─ Actions 2") && t.contains("this branch · gh 2.40.1 ─╮"),
        "{t}"
    );
    assert!(
        t.contains("#12 CI") && t.contains("Fix dial") && t.contains("watching"),
        "{t}"
    );
    assert!(
        t.contains("build") && t.contains("Set up") && t.contains("Test"),
        "{t}"
    );
    assert!(t.contains("running"));
    assert!(
        t.contains("1 m 00 s") || t.contains("2 m 00 s") || t.contains("1 m"),
        "durations show: {t}"
    );
}

#[test]
fn releases_and_review_at_120x40_show_notes_threads_and_the_suggested_change() {
    let mut h = hub_full();
    h.key('E');
    let t = text_of(&render(&mut h, 120, 40, Depth::True, 2_000).0);
    assert!(
        t.contains("v1.2.3") && t.contains("draft") && t.contains("Faster dial."),
        "{t}"
    );
    assert!(
        t.contains("Issues") && t.contains("Threads") && t.contains("Status"),
        "the rail lists both groups at 120 columns"
    );
    h.key('V');
    let t = text_of(&render(&mut h, 120, 40, Depth::True, 2_000).0);
    assert!(
        t.contains("src/net/quic.rs:11-12") && t.contains("Suggested change by ana"),
        "{t}"
    );
    assert!(
        t.contains("- added b") && t.contains("+ let cfg = tuned(cfg);"),
        "{t}"
    );
    assert!(
        t.contains("╭─ Review 2") && t.contains("#1 · gh 2.40.1 ─╮"),
        "the thread count and the pull request in the list's border: {t}"
    );
}

#[test]
fn the_rail_holds_every_sub_view_and_the_narrow_switcher_one_group() {
    let mut h = hub_full();
    let count = |h: &mut H, w, ht| {
        render(h, w, ht, Depth::True, 2_000)
            .1
            .iter()
            .filter(|(_, x)| matches!(x, Hit::Tab(_)))
            .count()
    };
    assert_eq!(count(&mut h, 80, 24), 4);
    assert_eq!(count(&mut h, 120, 40), 9);
    assert_eq!(count(&mut h, 60, 20), 4);
    h.key('I');
    assert_eq!(count(&mut h, 60, 20), 5);
    assert_eq!(count(&mut h, 200, 50), 9);
    let t = text_of(&render(&mut h, 120, 40, Depth::True, 2_000).0);
    assert!(t.contains("Issues       2"), "issue count in the rail: {t}");
    assert!(
        t.contains("Releases     2") && t.contains("Threads      1"),
        "{t}"
    );
}

#[test]
fn colour_depth_changes_styles_and_never_the_text_of_the_github_tabs() {
    for c in ['I', 'W', 'E', 'V'] {
        let mut h = hub_full();
        h.key(c);
        let rich = text_of(&render(&mut h, 100, 30, Depth::True, 2_000).0);
        let mono = text_of(&render(&mut h, 100, 30, Depth::Mono, 2_000).0);
        let basic = text_of(&render(&mut h, 100, 30, Depth::Ansi16, 2_000).0);
        assert_eq!(rich, mono, "{c}");
        assert_eq!(rich, basic, "{c}");
    }
}

#[test]
fn an_idle_github_view_sleeps_and_the_footer_follows_the_context() {
    let mut h = issues_loaded();
    quiet(&mut h);
    let (epoch, late) = (h.t0, h.t0 + Duration::from_secs(60));
    assert_eq!(h.v.deadline_core(late, epoch, true), None);
    assert!(h.v.hint_keys().contains(&("X", "close")));
    h.key('W');
    assert!(h.v.hint_keys().contains(&("w", "watch")));
    h.key('E');
    assert!(h.v.hint_keys().contains(&("n", "new")));
    h.key('V');
    assert!(h.v.hint_keys().contains(&("a", "apply")));
    h.v.hub.pending.push("issue-create");
    assert!(
        h.v.deadline_core(late, epoch, true).is_some(),
        "a request in flight spins"
    );
    assert_eq!(h.v.deadline_core(late, epoch, false), None);
}

#[test]
fn the_new_keys_are_documented() {
    let keys: String = keymap()
        .iter()
        .map(|(_, k, _)| *k)
        .collect::<Vec<_>>()
        .join(" ");
    for k in ["I W E V", "w R e X l", "c u a v"] {
        assert!(keys.contains(k), "{k}");
    }
}
