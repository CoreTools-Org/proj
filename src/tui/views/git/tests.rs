use super::*;
use crate::git::{
    FileEntry, LineCounts, RepoOp,
    forge::{Check, CheckState, ChecksSummary, Decision, Mergeable, PrFile, Review, Verdict},
    patch,
};
use crate::tui::{theme::Depth, view::is_hidden_char};
use crossterm::event::KeyEventState;
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

const DIFF: &str = "diff --git a/src/net/quic.rs b/src/net/quic.rs\n--- a/src/net/quic.rs\n+++ b/src/net/quic.rs\n@@ -1,4 +1,4 @@ fn dial\n a\n-b\n+B\n c\n d\n@@ -20,3 +20,4 @@ fn two\n x\n y\n+z\n w\n";
const WALL_S: i64 = 1_700_000_000;

fn kev(code: KeyCode, mods: KeyModifiers, kind: KeyEventKind) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: mods,
        kind,
        state: KeyEventState::NONE,
    }
}

fn entry(path: &str, code: char) -> FileEntry {
    FileEntry {
        path: path.into(),
        orig: None,
        code,
    }
}

fn status() -> Status {
    let mut counts = LineCounts::default();
    counts.staged.insert("src/lib.rs".into(), (4, 1));
    counts.unstaged.insert("src/net/quic.rs".into(), (2, 1));
    Status {
        branch: Some("main".into()),
        head: Some("abc1234".into()),
        upstream: Some("origin/main".into()),
        ahead: 1,
        behind: 0,
        staged: vec![entry("src/lib.rs", 'M')],
        unstaged: vec![
            entry("src/net/quic.rs", 'M'),
            entry("src/cli.rs", 'M'),
            entry("docs/old.md", 'D'),
        ],
        untracked: vec!["notes.txt".into(), "scratch/".into()],
        conflicted: Vec::new(),
        op: None,
        counts,
        fetched: Some(WALL_S - 180),
    }
}

fn diff_of(path: &str, staged: bool) -> FileDiff {
    let mut f = patch::parse(DIFF).remove(0);
    f.path = path.into();
    f.staged = staged;
    f
}

fn pr(n: u64, checks: ChecksSummary) -> PrSummary {
    PrSummary {
        number: n,
        title: format!("Faster QUIC dial {n}"),
        state: PrState::Open,
        draft: false,
        author: "zak".into(),
        head_ref: "feat/quic".into(),
        base_ref: "main".into(),
        head_sha: "abc".into(),
        additions: 120,
        deletions: 30,
        decision: Decision::Approved,
        approvals: 1,
        comments: 2,
        mergeable: Mergeable::Yes,
        checks,
        updated: WALL_S - 7_200,
        url: format!("https://github.com/a/b/pull/{n}"),
    }
}

fn detail(n: u64) -> PrDetail {
    let c = |name: &str, state| Check {
        name: name.into(),
        state,
        url: None,
    };
    PrDetail {
        summary: pr(
            n,
            ChecksSummary {
                passed: 1,
                failed: 0,
                pending: 1,
                skipped: 0,
            },
        ),
        body: "Faster dial.\n\nUses a tuned client config.".into(),
        checks: vec![
            c("build", CheckState::Pass),
            c("clippy", CheckState::Pending),
        ],
        reviews: vec![Review {
            author: "ana".into(),
            verdict: Verdict::Approved,
            body: String::new(),
        }],
        files: vec![PrFile {
            path: "src/net/quic.rs".into(),
            additions: 80,
            deletions: 12,
        }],
        merge_methods: vec![MergeHow::Squash, MergeHow::Merge],
    }
}

fn commit_row(i: usize) -> LogRow {
    LogRow {
        graph: "*".into(),
        hash: format!("h{i:06}"),
        author: "Ana".into(),
        when: WALL_S - 3_600 * i as i64,
        refs: if i == 0 {
            vec!["HEAD -> main".into(), "origin/main".into()]
        } else {
            Vec::new()
        },
        subject: format!("change number {i}"),
    }
}

fn branch(name: &str, remote: bool, current: bool) -> Branch {
    Branch {
        name: name.into(),
        remote,
        sha: "abc1234".into(),
        upstream: None,
        ahead: u32::from(current),
        behind: 0,
        gone: false,
        current,
        time: WALL_S - 86_400,
        subject: format!("work on {name}"),
    }
}

struct H {
    v: GitView,
    t0: Instant,
    ms: u64,
    generation: u64,
    acts: Vec<Act>,
    access: Access,
    focused: bool,
}

impl H {
    fn new() -> Self {
        let t0 = Instant::now();
        Self {
            v: GitView::at(t0),
            t0,
            ms: 0,
            generation: 1,
            acts: Vec::new(),
            access: Access::open(),
            focused: true,
        }
    }

    fn cx_at(&self, ms: u64) -> Ctx {
        Ctx {
            theme: Theme::new(Depth::True),
            now: self.t0 + Duration::from_millis(ms),
            epoch: self.t0,
            wall_ms: WALL_S as u64 * 1000,
            focused: self.focused,
            generation: self.generation,
            access: self.access.clone(),
            motion: crate::settings::Motion::Full,
        }
    }

    fn cx(&self) -> Ctx {
        self.cx_at(self.ms)
    }

    fn ev(&mut self, ev: Ev<'_>) -> bool {
        let cx = self.cx();
        self.v.update_core(ev, &cx, &mut self.acts)
    }

    fn advance(&mut self, ms: u64) {
        self.ms += ms;
    }

    fn take(&mut self) -> Vec<Act> {
        std::mem::take(&mut self.acts)
    }

    fn press(&mut self, code: KeyCode) {
        self.ev(Ev::Key(kev(code, KeyModifiers::NONE, KeyEventKind::Press)));
    }

    fn key(&mut self, c: char) {
        self.press(KeyCode::Char(c));
    }

    fn ctrl(&mut self, c: char) {
        self.ev(Ev::Key(kev(
            KeyCode::Char(c),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        )));
    }

    fn type_str(&mut self, s: &str) {
        for c in s.chars() {
            self.key(c);
        }
    }

    fn git(&mut self, r: GitResp) {
        let g = self.generation;
        self.ev(Ev::Git(g, &r));
    }

    fn forge(&mut self, r: ForgeResp) {
        let g = self.generation;
        self.ev(Ev::Forge(g, &r));
    }

    fn loaded() -> Self {
        let mut h = Self::new();
        h.ev(Ev::Shown);
        h.git(GitResp::Status(status()));
        h.take();
        h
    }

    // forgets spinners so deadline tests see only what they ask about
    fn settle(&mut self) {
        self.v.loading_status = false;
        self.v.diff_loading = false;
        self.v.pending.clear();
        self.v.fpending.clear();
    }

    fn has(&self, pred: impl Fn(&Act) -> bool) -> bool {
        self.acts.iter().any(pred)
    }

    fn form_text(&self, i: usize) -> Option<String> {
        match &self.v.overlay {
            Some(Overlay::Form(f)) => Some(f.text(i).to_owned()),
            _ => None,
        }
    }
}

fn is_git(a: &Act, want: &GitReq) -> bool {
    matches!(a, Act::Git(r) if r == want)
}

fn warn_text(acts: &[Act]) -> Option<String> {
    acts.iter().find_map(|a| match a {
        Act::Toast(Level::Warn, t) => Some(t.clone()),
        _ => None,
    })
}

#[test]
fn showing_the_view_asks_for_status_and_the_remote() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    assert!(h.has(|a| is_git(a, &GitReq::Status)));
    assert!(h.has(|a| is_git(a, &GitReq::Remote)));
}

#[test]
fn the_first_status_selects_the_first_file_and_asks_for_its_diff() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    h.take();
    h.git(GitResp::Status(status()));
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Diff {
            path: "src/lib.rs".into(),
            staged: true,
            untracked: false
        }
    )));
    assert_eq!(h.v.rows.len(), 9);
    assert_eq!(h.v.nav.sel, 1);
}

#[test]
fn space_stages_an_unstaged_file_unstages_a_staged_one_and_walks_down() {
    let mut h = H::loaded();
    h.key(' ');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Unstage {
            paths: vec!["src/lib.rs".into()]
        }
    )));
    assert_eq!(h.v.nav.sel, 3, "headers are skipped");
    h.take();
    h.key(' ');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Stage {
            paths: vec!["src/net/quic.rs".into()]
        }
    )));
    assert_eq!(h.v.nav.sel, 4);
}

#[test]
fn unstaging_a_rename_names_both_paths() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.staged = vec![FileEntry {
        path: "new.rs".into(),
        orig: Some("old.rs".into()),
        code: 'R',
    }];
    h.git(GitResp::Status(st));
    h.take();
    h.key(' ');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Unstage {
            paths: vec!["new.rs".into(), "old.rs".into()]
        }
    )));
}

#[test]
fn stage_all_and_unstage_all_cover_every_section() {
    let mut h = H::loaded();
    h.key('a');
    let want = GitReq::Stage {
        paths: vec![
            "src/net/quic.rs".into(),
            "src/cli.rs".into(),
            "docs/old.md".into(),
            "notes.txt".into(),
            "scratch/".into(),
        ],
    };
    assert!(h.has(|a| is_git(a, &want)));
    h.take();
    h.key('A');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Unstage {
            paths: vec!["src/lib.rs".into()]
        }
    )));
}

#[test]
fn the_selection_follows_a_file_across_a_refresh() {
    let mut h = H::loaded();
    h.key('j');
    h.key('j');
    assert_eq!(h.v.sel_key.clone().unwrap().1, "src/cli.rs");
    let mut st = status();
    st.unstaged.remove(0);
    h.git(GitResp::Status(st));
    assert_eq!(h.v.selected_row_key().unwrap().1, "src/cli.rs");
}

#[test]
fn a_hunk_of_the_diff_pane_stages_with_a_cached_patch_and_n_moves_to_the_next() {
    let mut h = H::loaded();
    h.key('j');
    h.git(GitResp::Diff(diff_of("src/net/quic.rs", false)));
    h.press(KeyCode::Tab);
    assert_eq!(h.v.pane(), Pane::Detail);
    h.take();
    h.key(' ');
    let first = h.take();
    let Some(Act::Git(GitReq::ApplyPatch {
        patch,
        cached,
        reverse,
    })) = first
        .iter()
        .find(|a| matches!(a, Act::Git(GitReq::ApplyPatch { .. })))
    else {
        panic!("no patch in {first:?}");
    };
    assert!(*cached && !*reverse);
    assert!(
        patch.contains("-b\n+B\n") && !patch.contains("+z"),
        "{patch}"
    );
    h.key('n');
    h.key(' ');
    let second = h.take();
    let Some(Act::Git(GitReq::ApplyPatch { patch, .. })) = second
        .iter()
        .find(|a| matches!(a, Act::Git(GitReq::ApplyPatch { .. })))
    else {
        panic!("no patch in {second:?}");
    };
    assert!(patch.contains("+z") && !patch.contains("+B"), "{patch}");
}

#[test]
fn a_staged_hunk_unstages_with_a_reverse_patch() {
    let mut h = H::loaded();
    h.git(GitResp::Diff(diff_of("src/lib.rs", true)));
    h.press(KeyCode::Tab);
    h.take();
    h.key(' ');
    assert!(h.has(|a| matches!(
        a,
        Act::Git(GitReq::ApplyPatch {
            cached: true,
            reverse: true,
            ..
        })
    )));
}

#[test]
fn v_selects_lines_and_space_stages_only_those() {
    let mut h = H::loaded();
    h.key('j');
    h.git(GitResp::Diff(diff_of("src/net/quic.rs", false)));
    h.press(KeyCode::Tab);
    h.key('v');
    assert!(h.v.lines.is_some());
    h.take();
    h.key(' ');
    let acts = h.take();
    let Some(Act::Git(GitReq::ApplyPatch { patch, .. })) = acts
        .iter()
        .find(|a| matches!(a, Act::Git(GitReq::ApplyPatch { .. })))
    else {
        panic!("no patch in {acts:?}");
    };
    assert!(
        patch.contains("-b\n") && !patch.contains("+B"),
        "only the first changed line is selected: {patch}"
    );
    assert!(h.v.lines.is_none());
    h.key('v');
    h.key('j');
    h.take();
    h.key(' ');
    let acts = h.take();
    let Some(Act::Git(GitReq::ApplyPatch { patch, .. })) = acts
        .iter()
        .find(|a| matches!(a, Act::Git(GitReq::ApplyPatch { .. })))
    else {
        panic!("no patch in {acts:?}");
    };
    assert!(patch.contains("-b\n+B\n"), "{patch}");
}

#[test]
fn escape_leaves_line_selection_before_the_pane() {
    let mut h = H::loaded();
    h.key('j');
    h.git(GitResp::Diff(diff_of("src/net/quic.rs", false)));
    h.press(KeyCode::Tab);
    h.key('v');
    h.press(KeyCode::Esc);
    assert!(h.v.lines.is_none());
    assert_eq!(h.v.pane(), Pane::Detail);
    h.press(KeyCode::Esc);
    assert_eq!(h.v.pane(), Pane::List);
}

#[test]
fn discard_asks_first_and_a_repeated_key_never_answers() {
    let mut h = H::loaded();
    h.key('j');
    h.take();
    h.key('d');
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    assert!(h.acts.is_empty());
    h.ev(Ev::Key(kev(
        KeyCode::Char('y'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    )));
    assert!(
        matches!(h.v.overlay, Some(Overlay::Confirm(_))),
        "a held key must not confirm"
    );
    h.key('y');
    assert!(h.v.overlay.is_none());
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Discard {
            paths: vec!["src/net/quic.rs".into()],
            untracked: false
        }
    )));
}

#[test]
fn declining_a_confirmation_does_nothing() {
    let mut h = H::loaded();
    h.key('j');
    h.take();
    h.key('d');
    h.key('n');
    assert!(h.v.overlay.is_none());
    assert!(h.acts.is_empty());
}

#[test]
fn discarding_untracked_files_deletes_and_staged_ones_must_be_unstaged_first() {
    let mut h = H::loaded();
    h.take();
    h.key('d');
    assert!(warn_text(&h.acts).unwrap().contains("unstage it first"));
    for _ in 0..4 {
        h.key('j');
    }
    h.key('j');
    h.take();
    h.key('d');
    h.key('y');
    assert!(h.has(|a| matches!(
        a,
        Act::Git(GitReq::Discard {
            untracked: true,
            ..
        })
    )));
}

#[test]
fn a_held_git_claim_disables_writes_with_the_reason() {
    let mut h = H::new();
    h.access = Access {
        write: Err("git claim held by ana".into()),
        banner: Some((Level::Warn, "git claim held by ana".into())),
        held: false,
    };
    h.ev(Ev::Shown);
    h.git(GitResp::Status(status()));
    h.take();
    for c in [' ', 'a', 'c', 'p', 'P'] {
        h.key(c);
        assert_eq!(
            warn_text(&h.acts).as_deref(),
            Some("git claim held by ana"),
            "key {c}"
        );
        assert!(!h.has(|a| matches!(
            a,
            Act::Git(
                GitReq::Stage { .. } | GitReq::Unstage { .. } | GitReq::Pull | GitReq::Push { .. }
            )
        )));
        assert!(h.v.overlay.is_none());
        h.take();
    }
    h.key('j');
    assert!(
        h.has(|a| matches!(a, Act::Git(GitReq::Diff { .. }))),
        "reading still works"
    );
}

#[test]
fn a_lan_guest_is_read_only_and_a_held_claim_can_be_released() {
    let lan = Access::from_session(Some(&guest_snapshot(GitUi::Off)));
    assert_eq!(lan.write, Err("commits are made on the host".to_owned()));
    let busy = Access::from_session(Some(&guest_snapshot(GitUi::Busy("ana".into()))));
    assert_eq!(busy.write, Err("git claim held by ana".to_owned()));
    let held = Access::from_session(Some(&guest_snapshot(GitUi::Held)));
    assert!(held.write.is_ok() && held.held);
    assert!(
        Access::from_session(Some(&guest_snapshot(GitUi::Free)))
            .banner
            .is_none()
    );
    assert_eq!(Access::from_session(None), Access::open());
    let mut h = H::loaded();
    h.access = held;
    h.key('g');
    assert!(h.has(|a| *a == Act::ReleaseClaim));
    let mut free = H::loaded();
    free.key('g');
    assert!(!free.has(|a| *a == Act::ReleaseClaim));
}

fn guest_snapshot(git: GitUi) -> UiSnapshot {
    let mut s = UiSnapshot::new(Role::Guest);
    s.git = git;
    s
}

#[test]
fn a_host_is_never_restricted() {
    let host = UiSnapshot::new(Role::Host);
    assert_eq!(Access::from_session(Some(&host)), Access::open());
}

#[test]
fn answers_older_than_the_latest_request_are_dropped() {
    let mut h = H::new();
    h.generation = 5;
    h.ev(Ev::Shown);
    let mut stale = status();
    stale.branch = Some("stale".into());
    h.ev(Ev::Git(4, &GitResp::Status(stale)));
    assert!(h.v.status.is_none());
    h.ev(Ev::Git(5, &GitResp::Status(status())));
    assert_eq!(h.v.status.as_ref().unwrap().branch.as_deref(), Some("main"));
    h.generation = 6;
    h.key('r');
    let mut older = status();
    older.branch = Some("older".into());
    h.ev(Ev::Git(5, &GitResp::Status(older)));
    assert_eq!(
        h.v.status.as_ref().unwrap().branch.as_deref(),
        Some("main"),
        "a newer request is waiting"
    );
    let mut newer = status();
    newer.branch = Some("newer".into());
    h.ev(Ev::Git(6, &GitResp::Status(newer)));
    assert_eq!(
        h.v.status.as_ref().unwrap().branch.as_deref(),
        Some("newer")
    );
}

#[test]
fn the_commit_form_commits_the_typed_message() {
    let mut h = H::loaded();
    h.key('c');
    assert!(h.v.captures_text());
    h.type_str("fix: quic dial");
    h.ctrl('s');
    assert!(h.v.overlay.is_none());
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Commit {
            message: "fix: quic dial".into(),
            amend: false,
            signoff: false
        }
    )));
}

#[test]
fn committing_needs_a_message_and_something_staged() {
    let mut h = H::loaded();
    h.key('c');
    h.ctrl('s');
    assert!(warn_text(&h.acts).unwrap().contains("commit message"));
    assert!(h.v.overlay.is_some());
    h.take();
    h.type_str("x");
    h.ctrl('s');
    assert!(h.has(|a| matches!(a, Act::Git(GitReq::Commit { .. }))));

    let mut empty = H::new();
    empty.ev(Ev::Shown);
    let mut st = status();
    st.staged.clear();
    empty.git(GitResp::Status(st));
    empty.take();
    empty.key('c');
    empty.type_str("msg");
    empty.ctrl('s');
    assert!(
        warn_text(&empty.acts)
            .unwrap()
            .contains("nothing is staged")
    );
    assert!(empty.v.overlay.is_some(), "the draft stays on screen");
}

#[test]
fn amend_does_not_need_a_new_message_or_staged_files() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.staged.clear();
    h.git(GitResp::Status(st));
    h.take();
    h.key('C');
    assert!(matches!(&h.v.overlay, Some(Overlay::Form(f)) if f.on(1)));
    h.ctrl('s');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Commit {
            message: String::new(),
            amend: true,
            signoff: false
        }
    )));
}

#[test]
fn closing_the_commit_form_keeps_the_draft_until_a_commit_succeeds() {
    let mut h = H::loaded();
    h.key('c');
    h.type_str("wip message");
    h.press(KeyCode::Esc);
    assert!(h.v.overlay.is_none());
    h.key('c');
    assert_eq!(h.form_text(0).as_deref(), Some("wip message"));
    h.ctrl('s');
    h.git(GitResp::Done {
        op: "commit",
        out: "[main abc1234] wip message".into(),
    });
    h.key('c');
    assert_eq!(h.form_text(0).as_deref(), Some(""));
}

#[test]
fn a_failing_hook_shows_its_output_in_a_card_and_keeps_the_draft() {
    let mut h = H::loaded();
    h.key('c');
    h.type_str("x");
    h.ctrl('s');
    h.take();
    h.git(GitResp::Failed {
        op: "commit",
        err: GitError::Exit {
            code: 1,
            text: "pre-commit failed\nlint: 3 errors".into(),
        },
    });
    match &h.v.overlay {
        Some(Overlay::Card(c)) => {
            assert_eq!(c.lines, vec!["pre-commit failed", "lint: 3 errors"]);
            assert_eq!(c.level, Level::Err);
        }
        _ => panic!("expected a card"),
    }
    assert!(h.v.pending.is_empty());
    h.press(KeyCode::Esc);
    assert!(h.v.overlay.is_none());
    h.key('c');
    assert_eq!(h.form_text(0).as_deref(), Some("x"));
}

#[test]
fn a_short_failure_is_a_toast_and_a_lock_says_to_retry() {
    let mut h = H::loaded();
    h.git(GitResp::Failed {
        op: "pull",
        err: GitError::Exit {
            code: 1,
            text: "Already up to date.".into(),
        },
    });
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Err, t) if t == "pull: Already up to date.")));
    h.take();
    h.git(GitResp::Failed {
        op: "stage",
        err: GitError::Locked("x".into()),
    });
    assert!(warn_text(&h.acts).unwrap().contains("r retries"));
    assert!(
        h.has(|a| is_git(a, &GitReq::Status)),
        "a failed write refreshes the status"
    );
}

#[test]
fn success_refreshes_status_and_reports() {
    let mut h = H::loaded();
    h.git(GitResp::Done {
        op: "stage",
        out: String::new(),
    });
    assert!(h.has(|a| is_git(a, &GitReq::Status)));
    h.take();
    h.git(GitResp::Done {
        op: "push",
        out: "pushed".into(),
    });
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Ok, t) if t == "pushed main")));
    assert!(h.has(|a| is_git(a, &GitReq::Status)));
}

#[test]
fn pull_push_and_fetch_are_single_flight_and_x_cancels() {
    let mut h = H::loaded();
    h.key('p');
    assert!(h.has(|a| is_git(a, &GitReq::Pull)));
    h.take();
    h.key('p');
    assert!(warn_text(&h.acts).unwrap().contains("already running"));
    assert!(!h.has(|a| is_git(a, &GitReq::Pull)));
    h.take();
    h.key('x');
    assert!(h.has(|a| is_git(a, &GitReq::Cancel)));
    h.git(GitResp::Failed {
        op: "pull",
        err: GitError::Cancelled,
    });
    assert!(h.v.pending.is_empty());
    h.take();
    h.key('x');
    assert!(h.acts.is_empty(), "nothing runs, nothing to cancel");
    h.key('P');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Push {
            set_upstream: false
        }
    )));
    h.take();
    h.key('F');
    assert!(h.has(|a| is_git(a, &GitReq::Fetch)));
}

#[test]
fn a_branch_without_an_upstream_pushes_with_set_upstream() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.upstream = None;
    h.git(GitResp::Status(st));
    h.take();
    h.key('P');
    assert!(h.has(|a| is_git(a, &GitReq::Push { set_upstream: true })));
}

fn with_branches(h: &mut H) {
    h.key('B');
    assert!(h.has(|a| is_git(a, &GitReq::Branches)));
    h.take();
    h.git(GitResp::Branches(vec![
        branch("main", false, true),
        branch("feat", false, false),
        branch("origin/feat", true, false),
    ]));
}

#[test]
fn the_branch_list_has_sections_and_switching_strips_the_remote_name() {
    let mut h = H::loaded();
    with_branches(&mut h);
    assert_eq!(h.v.br_rows, vec![None, Some(0), Some(1), None, Some(2)]);
    assert_eq!(h.v.br_nav.sel, 1);
    h.press(KeyCode::Enter);
    assert!(warn_text(&h.acts).unwrap().contains("already on main"));
    h.take();
    h.key('j');
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Switch {
            name: "feat".into()
        }
    )));
    h.take();
    h.key('j');
    assert_eq!(h.v.br_nav.sel, 4, "the section header is skipped");
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Switch {
            name: "feat".into()
        }
    )));
}

#[test]
fn deleting_a_branch_confirms_and_an_unmerged_one_needs_a_second_confirm() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('D');
    assert!(warn_text(&h.acts).unwrap().contains("another branch"));
    h.take();
    h.key('j');
    h.key('D');
    h.key('y');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::DeleteBranch {
            name: "feat".into(),
            force: false
        }
    )));
    h.take();
    h.git(GitResp::Failed {
        op: "delete-branch",
        err: GitError::Exit {
            code: 1,
            text: "error: the branch 'feat' is not fully merged.".into(),
        },
    });
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    h.key('y');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::DeleteBranch {
            name: "feat".into(),
            force: true
        }
    )));
}

#[test]
fn a_new_branch_starts_from_the_selected_one() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.key('n');
    h.type_str("topic");
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::CreateBranch {
            name: "topic".into(),
            from: Some("feat".into())
        }
    )));
}

#[test]
fn the_branch_filter_narrows_the_list_and_escape_clears_it() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('/');
    h.type_str("origin");
    h.press(KeyCode::Enter);
    assert_eq!(h.v.br_rows, vec![None, Some(2)]);
    h.press(KeyCode::Esc);
    assert_eq!(h.v.br_rows.len(), 5);
}

#[test]
fn a_new_branch_can_start_from_the_current_head_instead() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.key('n');
    h.type_str("topic");
    h.press(KeyCode::Tab);
    h.press(KeyCode::Right);
    h.ctrl('s');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::CreateBranch {
            name: "topic".into(),
            from: None
        }
    )));
}

#[test]
fn merge_and_rebase_ask_first_and_name_both_branches() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('m');
    assert!(warn_text(&h.acts).unwrap().contains("current branch"));
    assert!(h.v.overlay.is_none());
    h.take();
    h.key('j');
    h.key('m');
    match &h.v.overlay {
        Some(Overlay::Confirm(c)) => assert!(
            c.body.contains("Merge feat into main") && c.body.contains("uncommitted"),
            "{}",
            c.body
        ),
        _ => panic!("expected a confirmation"),
    }
    assert!(h.acts.is_empty(), "nothing runs before the answer");
    h.key('y');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::MergeBranch {
            name: "feat".into()
        }
    )));
    h.take();
    h.key('b');
    match &h.v.overlay {
        Some(Overlay::Confirm(c)) => assert!(c.body.contains("main on top of feat"), "{}", c.body),
        _ => panic!("expected a confirmation"),
    }
    h.key('y');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Rebase {
            onto: "feat".into()
        }
    )));
}

#[test]
fn a_merge_that_stops_on_conflicts_lists_them_and_opens_the_status() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.key('m');
    h.key('y');
    h.take();
    h.git(GitResp::Failed {
        op: "merge-branch",
        err: GitError::Exit {
            code: 1,
            text: "Auto-merging f.txt\nCONFLICT (content): Merge conflict in f.txt\nAutomatic merge failed; fix conflicts and then commit the result.".into(),
        },
    });
    assert_eq!(h.v.tab(), Tab::Status);
    match &h.v.overlay {
        Some(Overlay::Card(c)) => {
            assert_eq!(c.title, "merge stopped on conflicts");
            assert_eq!(c.lines[0], "CONFLICT (content): Merge conflict in f.txt");
            assert!(
                c.lines.iter().any(|l| l.contains("git merge --abort")),
                "{:?}",
                c.lines
            );
            assert_eq!(c.level, Level::Warn);
        }
        _ => panic!("expected a card"),
    }
    assert!(h.v.pending.is_empty());
    assert!(h.has(|a| is_git(a, &GitReq::Status)) && h.has(|a| is_git(a, &GitReq::Branches)));
    h.take();
    h.git(GitResp::Done {
        op: "rebase",
        out: "Successfully rebased and updated refs/heads/main.\n".into(),
    });
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Ok, t) if t == "Successfully rebased and updated refs/heads/main.")));
}

#[test]
fn rename_and_upstream_open_prefilled_forms_and_send_the_requests() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.key('R');
    assert_eq!(h.form_text(0).as_deref(), Some("feat"));
    for _ in 0..4 {
        h.press(KeyCode::Backspace);
    }
    h.type_str("topic");
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::RenameBranch {
            from: "feat".into(),
            to: "topic".into()
        }
    )));
    h.take();
    h.key('u');
    assert_eq!(
        h.form_text(0).as_deref(),
        Some("origin/feat"),
        "the remote branch of the same name is the guess"
    );
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::SetUpstream {
            branch: "feat".into(),
            upstream: Some("origin/feat".into())
        }
    )));
    h.take();
    h.key('u');
    h.ctrl('u');
    h.press(KeyCode::Enter);
    assert!(
        h.has(|a| is_git(
            a,
            &GitReq::SetUpstream {
                branch: "feat".into(),
                upstream: None
            }
        )),
        "an empty field unsets it"
    );
    h.take();
    h.key('j');
    h.key('R');
    assert!(warn_text(&h.acts).unwrap().contains("renamed on the host"));
    h.take();
    h.key('u');
    match &h.v.overlay {
        Some(Overlay::Confirm(c)) => assert!(
            c.body.contains("origin/feat the upstream of main"),
            "{}",
            c.body
        ),
        _ => panic!("a remote branch becomes the upstream of the current one"),
    }
    h.key('y');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::SetUpstream {
            branch: "main".into(),
            upstream: Some("origin/feat".into())
        }
    )));
}

#[test]
fn branch_writes_are_refused_while_another_machine_holds_the_claim() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.take();
    h.access = Access {
        write: Err("git claim held by ana".into()),
        banner: None,
        held: false,
    };
    for c in ['m', 'b', 'R', 'u', 'n', 'D'] {
        h.key(c);
        assert_eq!(
            warn_text(&h.acts).as_deref(),
            Some("git claim held by ana"),
            "key {c}"
        );
        assert!(h.v.overlay.is_none(), "key {c}");
        h.take();
    }
}

#[test]
fn the_branch_detail_shows_the_tip_and_loads_its_commit_by_full_ref() {
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.take();
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Show {
            rev: "refs/heads/feat".into()
        }
    )));
    h.git(GitResp::Show(patch::parse(DIFF)));
    h.take();
    h.key('j');
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Show {
            rev: "refs/remotes/origin/feat".into()
        }
    )));
    h.key('k');
    h.advance(300);
    h.ev(Ev::Tick);
    h.git(GitResp::Show(patch::parse(DIFF)));
    let t = text_of(&render(&mut h, 120, 30, Depth::True, 2_000).0);
    assert!(t.contains("tip       abc1234  work on feat"), "{t}");
    assert!(t.contains("upstream  none · u sets one"), "{t}");
    assert!(t.contains("m merge") && t.contains("b rebase"), "{t}");
    assert!(
        t.contains("@@ -1,4 +1,4 @@ fn dial"),
        "the tip commit follows: {t}"
    );
    assert!(
        t.contains("feat") && t.contains("work on feat"),
        "the list shows the tip subject: {t}"
    );
}

#[test]
fn tab_cycles_the_list_the_detail_and_the_rail_which_walks_sub_views() {
    let mut h = H::loaded();
    assert_eq!(h.v.pane(), Pane::List);
    h.press(KeyCode::Tab);
    assert_eq!(h.v.pane(), Pane::Detail);
    h.press(KeyCode::Tab);
    assert_eq!(h.v.pane(), Pane::Rail);
    assert!(h.v.hint_keys().contains(&("j/k", "move")));
    h.take();
    h.key('j');
    assert_eq!(
        (h.v.tab(), h.v.pane()),
        (Tab::Log, Pane::Rail),
        "walking the rail keeps its focus"
    );
    assert!(h.has(|a| matches!(a, Act::Git(GitReq::Log { .. }))));
    h.key('k');
    h.key('k');
    assert_eq!(h.v.tab(), Tab::Status, "the rail does not wrap");
    h.press(KeyCode::End);
    assert_eq!(h.v.tab(), Tab::Review);
    h.press(KeyCode::Enter);
    assert_eq!(h.v.pane(), Pane::List);
    h.ev(Ev::Key(kev(
        KeyCode::BackTab,
        KeyModifiers::SHIFT,
        KeyEventKind::Press,
    )));
    assert_eq!(h.v.pane(), Pane::Rail, "shift-tab goes back");
}

#[test]
fn the_wheel_over_the_rail_walks_it_and_clicks_focus_the_pane_under_them() {
    let mut h = H::loaded();
    h.ev(Ev::Wheel(Hit::Rail, 1));
    assert_eq!(h.v.tab(), Tab::Log);
    h.ev(Ev::Wheel(Hit::Tab(0), -1));
    assert_eq!(h.v.tab(), Tab::Status);
    assert_eq!(h.v.pane(), Pane::List, "the wheel does not move focus");
    h.ev(Ev::Click(Hit::Rail));
    assert_eq!(h.v.pane(), Pane::Rail);
    h.ev(Ev::Click(Hit::Tab(0)));
    assert_eq!(
        h.v.pane(),
        Pane::List,
        "clicking the open entry focuses its list"
    );
    h.ev(Ev::Click(Hit::Detail));
    h.ev(Ev::Click(Hit::List));
    assert_eq!(h.v.pane(), Pane::List);
    assert_eq!(map_hit(Some(&unmap_hit(Hit::Rail))), Some(Hit::Rail));
    assert_eq!(map_hit(Some(&unmap_hit(Hit::Detail))), Some(Hit::Detail));
}

#[test]
fn the_footer_never_offers_more_than_five_keys() {
    let mut h = full();
    for c in ['S', 'L', 'B', 'T', '#', 'I', 'W', 'E', 'V'] {
        h.key(c);
        for _ in 0..3 {
            assert!(
                h.v.hint_keys().len() <= 5,
                "{c} {:?}: {:?}",
                h.v.pane(),
                h.v.hint_keys()
            );
            h.press(KeyCode::Tab);
        }
    }
}

#[test]
fn the_log_pages_in_more_commits_near_the_end_once() {
    let mut h = H::loaded();
    h.key('L');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Log {
            skip: 0,
            limit: LOG_PAGE
        }
    )));
    h.take();
    h.git(GitResp::Log((0..30).map(commit_row).collect(), true));
    assert_eq!(h.v.log.commits, 30);
    for _ in 0..12 {
        h.key('j');
    }
    let asked = h
        .acts
        .iter()
        .filter(|a| matches!(a, Act::Git(GitReq::Log { skip: 30, .. })))
        .count();
    assert_eq!(asked, 1);
    h.git(GitResp::Log((30..40).map(commit_row).collect(), false));
    assert_eq!(h.v.log.rows.len(), 40);
    assert!(!h.v.log.more);
}

#[test]
fn enter_opens_the_commit_and_skips_graph_only_rows() {
    let mut h = H::loaded();
    h.key('L');
    h.take();
    let mut rows = vec![commit_row(0)];
    rows.push(LogRow {
        graph: "|\\".into(),
        ..LogRow::default()
    });
    rows.push(commit_row(1));
    h.git(GitResp::Log(rows, false));
    h.key('j');
    assert_eq!(h.v.log.nav.sel, 2);
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Show {
            rev: "h000001".into()
        }
    )));
    assert_eq!(h.v.pane(), Pane::Detail);
    h.take();
    h.key('y');
    assert!(h.has(|a| *a == Act::Clipboard("h000001".into())));
}

#[test]
fn on_a_compact_screen_the_list_and_detail_stack_and_the_focused_one_is_taller() {
    let mut h = H::loaded();
    h.key('L');
    h.git(GitResp::Log((0..5).map(commit_row).collect(), false));
    h.take();
    let heights = |h: &mut H| {
        let (buf, _) = render(h, 80, 30, Depth::True, 2_000);
        let tops: Vec<usize> = (0..30u16)
            .filter(|y| row_text(&buf, *y).starts_with('╭'))
            .map(usize::from)
            .collect();
        assert_eq!(
            tops.len(),
            3,
            "the log, its detail and the remote: {tops:?}"
        );
        (tops[1] - tops[0], tops[2] - tops[1])
    };
    let (list, detail) = heights(&mut h);
    assert!(
        list > detail,
        "the list has the focus: {list} against {detail}"
    );
    h.press(KeyCode::Enter);
    assert_eq!(h.v.pane(), Pane::Detail);
    let (list, detail) = heights(&mut h);
    assert!(
        detail > list,
        "the detail has it now: {list} against {detail}"
    );
    h.press(KeyCode::Esc);
    assert_eq!(h.v.pane(), Pane::List);
}

#[test]
fn the_log_detail_follows_the_selection_once_it_rests() {
    let mut h = H::loaded();
    h.key('L');
    h.git(GitResp::Log((0..5).map(commit_row).collect(), false));
    h.take();
    h.advance(100);
    h.ev(Ev::Tick);
    assert!(
        !h.has(|a| matches!(a, Act::Git(GitReq::Show { .. }))),
        "waits for the selection to rest"
    );
    h.advance(200);
    h.ev(Ev::Tick);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Show {
            rev: "h000000".into()
        }
    )));
    h.git(GitResp::Show(patch::parse(DIFF)));
    assert!(!h.v.side.disp.is_empty());
    h.take();
    h.key('j');
    h.git(GitResp::Show(patch::parse(DIFF)));
    assert!(
        h.v.side.disp.is_empty(),
        "an answer for the commit just left is dropped"
    );
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(h.has(|a| is_git(
        a,
        &GitReq::Show {
            rev: "h000001".into()
        }
    )));
    assert_eq!(h.v.side_title, "h000001  change number 1");
}

#[test]
fn the_stash_detail_loads_the_selection_and_again_when_the_stash_changes() {
    let mut h = H::loaded();
    h.key('T');
    let s = |index: usize, when: i64, msg: &str| Stash {
        index,
        name: format!("stash@{{{index}}}"),
        when,
        message: msg.into(),
    };
    h.git(GitResp::Stashes(vec![s(0, WALL_S - 100, "WIP on main")]));
    h.take();
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(h.has(|a| is_git(a, &GitReq::StashShow { index: 0 })));
    h.git(GitResp::Show(patch::parse(DIFF)));
    h.take();
    h.git(GitResp::Stashes(vec![s(0, WALL_S - 100, "WIP on main")]));
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(
        !h.has(|a| matches!(a, Act::Git(GitReq::StashShow { .. }))),
        "the same stash is not loaded twice"
    );
    h.git(GitResp::Stashes(vec![
        s(0, WALL_S - 5, "newer"),
        s(1, WALL_S - 100, "WIP on main"),
    ]));
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(
        h.has(|a| is_git(a, &GitReq::StashShow { index: 0 })),
        "stash@{{0}} is another stash now"
    );
}

#[test]
fn stash_keys_apply_pop_drop_and_push() {
    let mut h = H::loaded();
    h.key('T');
    assert!(h.has(|a| is_git(a, &GitReq::StashList)));
    h.take();
    h.git(GitResp::Stashes(vec![
        Stash {
            index: 0,
            name: "stash@{0}".into(),
            when: WALL_S - 100,
            message: "WIP on main".into(),
        },
        Stash {
            index: 1,
            name: "stash@{1}".into(),
            when: WALL_S - 9000,
            message: "older".into(),
        },
    ]));
    h.key('j');
    h.key('a');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::StashApply {
            index: 1,
            pop: false
        }
    )));
    h.take();
    h.key('o');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::StashApply {
            index: 1,
            pop: true
        }
    )));
    h.take();
    h.key('D');
    h.key('y');
    assert!(h.has(|a| is_git(a, &GitReq::StashDrop { index: 1 })));
    h.take();
    h.press(KeyCode::Enter);
    assert!(h.has(|a| is_git(a, &GitReq::StashShow { index: 1 })));
    h.press(KeyCode::Esc);
    h.take();
    h.key('n');
    h.type_str("saved");
    h.press(KeyCode::Tab);
    h.key(' ');
    h.ctrl('s');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::StashPush {
            message: Some("saved".into()),
            include_untracked: true
        }
    )));
}

fn open_prs(h: &mut H) {
    h.key('#');
    assert!(h.has(|a| is_git(a, &GitReq::Remote)));
    h.take();
    h.git(GitResp::Remote(Some("git@github.com:a/b.git".into())));
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::List(_)))));
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Current { branch }) if branch == "main")));
    h.take();
    let ok = ChecksSummary {
        passed: 3,
        failed: 0,
        pending: 0,
        skipped: 0,
    };
    h.forge(ForgeResp::List(vec![
        pr(1, ok),
        pr(
            2,
            ChecksSummary {
                passed: 1,
                failed: 1,
                pending: 0,
                skipped: 0,
            },
        ),
    ]));
}

#[test]
fn the_pr_list_loads_after_the_remote_is_known_and_detail_follows_the_selection() {
    let mut h = H::loaded();
    open_prs(&mut h);
    assert_eq!(h.v.prs.list.len(), 2);
    h.advance(100);
    h.ev(Ev::Tick);
    assert!(
        !h.has(|a| matches!(a, Act::Forge(ForgeReq::Detail(_)))),
        "detail waits for the selection to rest"
    );
    h.advance(300);
    h.ev(Ev::Tick);
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Detail(1)))));
    h.take();
    h.key('j');
    h.advance(400);
    h.ev(Ev::Tick);
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Detail(2)))));
}

#[test]
fn pr_keys_checkout_open_in_the_browser_and_cycle_the_filter() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    h.key('o');
    assert!(h.has(|a| is_git(
        a,
        &GitReq::CheckoutPr {
            number: 1,
            branch: "pr-1".into()
        }
    )));
    h.take();
    h.key('O');
    assert!(h.has(|a| *a == Act::OpenUrl("https://github.com/a/b/pull/1".into())));
    h.take();
    h.key('f');
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::List(f)) if f.who == PrWho::Mine)));
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Ok, t) if t == "open · mine")));
}

#[test]
fn merging_needs_the_loaded_detail_then_passes_the_head_sha() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    h.key('m');
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Detail(1)))));
    assert!(warn_text(&h.acts).unwrap().contains("press m again"));
    h.take();
    h.forge(ForgeResp::Detail(detail(1)));
    h.key('m');
    assert!(matches!(h.v.overlay, Some(Overlay::Form(_))));
    h.press(KeyCode::Enter);
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Merge { n: 1, how: MergeHow::Squash, sha }) if sha == "abc")));
    h.take();
    h.forge(ForgeResp::Done("merge"));
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Ok, t) if t == "merged")));
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Refresh))));
}

#[test]
fn a_review_needs_a_comment_unless_it_approves() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    h.key('v');
    h.ctrl('s');
    assert!(warn_text(&h.acts).unwrap().contains("comment"));
    assert!(h.v.overlay.is_some());
    h.press(KeyCode::Left);
    h.ctrl('s');
    assert!(h.has(|a| matches!(
        a,
        Act::Forge(ForgeReq::Review {
            n: 1,
            kind: ReviewKind::Approve,
            ..
        })
    )));
}

#[test]
fn opening_a_pull_request_offers_to_push_first_and_prefills_the_title() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.upstream = None;
    h.git(GitResp::Status(st));
    h.git(GitResp::Remote(Some("git@github.com:a/b.git".into())));
    h.key('#');
    h.forge(ForgeResp::List(Vec::new()));
    h.take();
    h.key('n');
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    h.key('y');
    assert!(h.has(|a| is_git(a, &GitReq::Push { set_upstream: true })));

    let mut h = H::loaded();
    open_prs(&mut h);
    h.key('L');
    h.git(GitResp::Log(vec![commit_row(0)], false));
    h.key('#');
    h.take();
    h.key('n');
    assert_eq!(h.form_text(0).as_deref(), Some("change number 0"));
    assert_eq!(h.form_text(1).as_deref(), Some("main"));
    h.press(KeyCode::Tab);
    h.press(KeyCode::Tab);
    h.type_str("why");
    h.ctrl('s');
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Create(p)) if p.head == "main" && p.base == "main" && p.title == "change number 0" && p.body == "why" && !p.draft)));
}

#[test]
fn created_pull_requests_join_the_list_and_forge_failures_show() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    h.forge(ForgeResp::Created(pr(9, ChecksSummary::default())));
    assert_eq!(h.v.prs.list[0].number, 9);
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Ok, t) if t == "opened #9")));
    h.take();
    h.forge(ForgeResp::Failed(
        "Validation Failed: a pull request already exists".into(),
    ));
    assert!(h.has(|a| matches!(a, Act::Toast(Level::Err, t) if t.contains("already exists"))));
}

#[test]
fn without_a_forge_the_pr_tab_says_why_and_keys_do_nothing() {
    let mut h = H::loaded();
    h.key('#');
    h.take();
    h.forge(ForgeResp::NoForge(
        "set GITHUB_TOKEN or run gh auth login".into(),
    ));
    h.key('n');
    assert!(h.v.overlay.is_none());
    let buf = render(&mut h, 80, 24, Depth::True, 1_000).0;
    assert!(text_of(&buf).contains("set GITHUB_TOKEN or run gh auth login"));
}

#[test]
fn pending_checks_refresh_every_fifteen_seconds_only_while_shown_and_focused() {
    let mut h = H::loaded();
    open_prs(&mut h);
    h.take();
    let pending = ChecksSummary {
        passed: 1,
        failed: 0,
        pending: 1,
        skipped: 0,
    };
    h.forge(ForgeResp::Current(Some(pr(1, pending))));
    h.settle();
    h.v.prs.detail_at = None;
    let (now, epoch) = (h.t0 + Duration::from_millis(5_000), h.t0);
    assert_eq!(h.v.deadline_core(now, epoch, true), Some(h.t0 + POLL));
    assert_eq!(h.v.deadline_core(now, epoch, false), None);
    h.advance(15_000);
    h.ev(Ev::Tick);
    assert!(h.has(|a| matches!(a, Act::Forge(ForgeReq::Refresh))));
    assert_eq!(h.v.poll_at, None);
    h.take();
    h.forge(ForgeResp::Current(Some(pr(
        1,
        ChecksSummary {
            passed: 2,
            failed: 0,
            pending: 0,
            skipped: 0,
        },
    ))));
    assert_eq!(h.v.poll_at, None, "polling stops when nothing is pending");
    h.forge(ForgeResp::Current(Some(pr(1, pending))));
    h.ev(Ev::Hidden);
    assert_eq!(h.v.poll_at, None);
    assert_eq!(h.v.deadline_core(now, epoch, true), None);
}

#[test]
fn an_idle_view_has_no_deadline_and_unfocused_never_has_one() {
    let mut h = H::loaded();
    h.settle();
    let (epoch, late) = (h.t0, h.t0 + Duration::from_secs(60));
    assert_eq!(h.v.deadline_core(late, epoch, true), None);
    h.v.pending.push("pull");
    assert!(
        h.v.deadline_core(late, epoch, true).is_some(),
        "a running operation spins"
    );
    assert_eq!(h.v.deadline_core(late, epoch, false), None);
    h.v.pending.clear();
    h.ev(Ev::Hidden);
    h.v.pending.push("pull");
    assert_eq!(
        h.v.deadline_core(late, epoch, true),
        None,
        "a hidden view sleeps"
    );
}

#[test]
fn moving_the_selection_animates_for_a_moment_then_settles() {
    let mut h = H::loaded();
    h.settle();
    let epoch = h.t0;
    h.advance(1_000);
    h.key('j');
    h.settle();
    let during = h.t0 + Duration::from_millis(1_050);
    let after = h.t0 + Duration::from_millis(1_400);
    assert_eq!(h.v.deadline_core(during, epoch, true), Some(during + FRAME));
    assert_eq!(h.v.deadline_core(after, epoch, true), None);
}

#[test]
fn feed_changes_debounce_into_one_status_request() {
    let mut h = H::loaded();
    h.ev(Ev::Feed);
    assert!(h.acts.is_empty());
    let first = h.v.refresh_at;
    assert_eq!(first, Some(h.t0 + DEBOUNCE));
    h.advance(100);
    h.ev(Ev::Feed);
    assert_eq!(
        h.v.refresh_at, first,
        "later changes do not push the refresh out"
    );
    h.advance(250);
    h.ev(Ev::Tick);
    assert_eq!(
        h.acts.iter().filter(|a| is_git(a, &GitReq::Status)).count(),
        1
    );
    assert_eq!(h.v.refresh_at, None);
}

#[test]
fn a_hidden_view_ignores_feed_changes_and_refreshes_when_shown_or_focused() {
    let mut h = H::loaded();
    h.ev(Ev::Hidden);
    h.ev(Ev::Feed);
    assert_eq!(h.v.refresh_at, None);
    h.take();
    h.ev(Ev::Shown);
    assert!(h.has(|a| is_git(a, &GitReq::Status)));
    h.take();
    h.ev(Ev::Focus(true));
    assert!(h.has(|a| is_git(a, &GitReq::Status)));
    h.take();
    h.ev(Ev::Focus(false));
    assert!(h.acts.is_empty());
}

#[test]
fn an_unreadable_directory_shows_the_not_a_repository_card() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    h.git(GitResp::NotRepo);
    let text = text_of(&render(&mut h, 80, 24, Depth::True, 1_000).0);
    assert!(text.contains("not a git repository"));
}

#[test]
fn sub_view_keys_and_angle_brackets_switch_tabs() {
    let mut h = H::loaded();
    for (c, tab) in [
        ('L', Tab::Log),
        ('B', Tab::Branches),
        ('T', Tab::Stash),
        ('#', Tab::Prs),
        ('S', Tab::Status),
    ] {
        h.key(c);
        assert_eq!(h.v.tab(), tab);
    }
    h.key('>');
    assert_eq!(h.v.tab(), Tab::Log);
    h.key('<');
    h.key('<');
    assert_eq!(h.v.tab(), Tab::Prs);
}

#[test]
fn clicks_and_wheel_drive_selection_tabs_and_panes() {
    let mut h = H::loaded();
    h.ev(Ev::Click(Hit::Row(4)));
    assert_eq!(h.v.nav.sel, 4);
    h.ev(Ev::Click(Hit::Row(2)));
    assert_eq!(h.v.nav.sel, 4, "headers are not selectable");
    h.ev(Ev::Click(Hit::Tab(1)));
    assert_eq!(h.v.tab(), Tab::Log);
    h.ev(Ev::Click(Hit::Tab(0)));
    h.ev(Ev::Wheel(Hit::List, 1));
    assert_eq!(h.v.nav.sel, 5);
    h.ev(Ev::Click(Hit::Detail));
    assert_eq!(h.v.pane(), Pane::Detail);
}

#[test]
fn text_capture_swallows_global_looking_keys_and_paste_lands_in_the_field() {
    let mut h = H::loaded();
    h.key('c');
    h.type_str("1 q r p");
    assert_eq!(h.form_text(0).as_deref(), Some("1 q r p"));
    assert!(!h.has(|a| matches!(a, Act::Git(GitReq::Pull))));
    h.ev(Ev::Paste("\nmore"));
    assert_eq!(h.form_text(0).as_deref(), Some("1 q r p\nmore"));
}

#[test]
fn conflicts_and_operations_show_a_banner() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.conflicted = vec!["a.rs".into()];
    st.op = Some(RepoOp::Merge);
    h.git(GitResp::Status(st));
    let (level, text) = h.v.banner(&h.cx()).unwrap();
    assert_eq!(level, Level::Warn);
    assert!(
        text.contains("merge in progress") && text.contains("git merge --abort"),
        "{text}"
    );
    h.take();
    assert_eq!(
        h.v.selected_row_key().unwrap().0,
        Sect::Conflicts,
        "conflicts are listed first"
    );
    h.key('d');
    assert!(warn_text(&h.acts).unwrap().contains("resolve conflicts"));
}

#[test]
fn the_footer_hints_follow_the_context() {
    let mut h = H::loaded();
    assert!(h.v.hint_keys().contains(&("c", "commit")));
    h.press(KeyCode::Tab);
    assert!(h.v.hint_keys().contains(&("n/N", "hunk")));
    h.press(KeyCode::Esc);
    h.key('B');
    assert!(h.v.hint_keys().contains(&("↵", "switch")));
    h.key('n');
    assert!(h.v.hint_keys().contains(&("ctrl-s", "ok")));
}

// ---- rendering ----

// draws the view `ms` after the harness started, in the given color depth
fn render(h: &mut H, w: u16, ht: u16, depth: Depth, ms: u64) -> (Buffer, Vec<(Rect, Hit)>) {
    let mut term = Terminal::new(TestBackend::new(w, ht)).unwrap();
    let mut hits = Vec::new();
    let mut cx = h.cx_at(ms);
    cx.theme = Theme::new(depth);
    term.draw(|f| {
        let area = f.area();
        hits = h.v.draw_core(f, area, &cx);
    })
    .unwrap();
    (term.backend().buffer().clone(), hits)
}

fn row_text(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, y)].symbol().to_owned())
        .collect()
}

fn text_of(buf: &Buffer) -> String {
    (0..buf.area.height)
        .map(|y| row_text(buf, y))
        .collect::<Vec<_>>()
        .join("\n")
}

fn full() -> H {
    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.staged.push(entry("evil\u{1b}[31m\u{202e}name.rs", 'A'));
    h.git(GitResp::Status(st));
    h.git(GitResp::Remote(Some("git@github.com:a/b.git".into())));
    let key = h.v.diff_key.clone().unwrap();
    let mut d = diff_of(&key.path, key.staged);
    d.hunks[0].lines[1].text = "bad\u{1b}[2J\u{202e}line\ttab".into();
    h.git(GitResp::Diff(d));
    h.git(GitResp::Branches(vec![
        branch("main", false, true),
        branch("feat", false, false),
        branch("origin/main", true, false),
    ]));
    let mut rows: Vec<LogRow> = (0..12).map(commit_row).collect();
    rows[3].subject = "hostile \u{1b}[31m subject \u{202e}".into();
    rows.insert(
        2,
        LogRow {
            graph: "|\\".into(),
            ..LogRow::default()
        },
    );
    h.git(GitResp::Log(rows, true));
    h.git(GitResp::Stashes(vec![Stash {
        index: 0,
        name: "stash@{0}".into(),
        when: WALL_S - 500,
        message: "WIP\u{1b}[0m".into(),
    }]));
    h.git(GitResp::Show(patch::parse(DIFF)));
    h.forge(ForgeResp::List(vec![
        pr(
            1,
            ChecksSummary {
                passed: 2,
                failed: 0,
                pending: 1,
                skipped: 0,
            },
        ),
        pr(2, ChecksSummary::default()),
    ]));
    h.forge(ForgeResp::Current(Some(pr(
        1,
        ChecksSummary {
            passed: 2,
            failed: 0,
            pending: 1,
            skipped: 0,
        },
    ))));
    h.forge(ForgeResp::Detail(detail(1)));
    h.take();
    h
}

const SIZES: [(u16, u16); 5] = [(80, 24), (120, 40), (200, 50), (60, 20), (30, 8)];
const DEPTHS: [Depth; 3] = [Depth::True, Depth::Ansi16, Depth::Mono];

fn no_hidden_cells(buf: &Buffer, what: &str) {
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let s = buf[(x, y)].symbol();
            assert!(
                !s.chars().any(is_hidden_char),
                "{what}: hidden character at {x},{y}: {s:?}"
            );
        }
    }
}

#[test]
fn every_sub_view_lays_out_at_every_size_and_depth_without_escapes() {
    for tab_key in ['S', 'L', 'B', 'T', '#'] {
        let mut h = full();
        h.key(tab_key);
        h.press(KeyCode::Enter);
        h.git(GitResp::Show(patch::parse(DIFF)));
        h.take();
        for (w, ht) in SIZES {
            for depth in DEPTHS {
                let (buf, _) = render(&mut h, w, ht, depth, 2_000);
                no_hidden_cells(&buf, &format!("{tab_key} {w}x{ht} {depth:?}"));
            }
        }
    }
}

#[test]
fn every_overlay_lays_out_at_every_size_without_escapes() {
    for (w, ht) in SIZES {
        for which in 0..3 {
            let mut h = full();
            match which {
                0 => {
                    h.key('c');
                    h.type_str("typed\u{1b} text");
                }
                1 => {
                    h.key('j');
                    h.key('j');
                    h.key('d');
                    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
                }
                _ => h.git(GitResp::Failed {
                    op: "push",
                    err: GitError::Exit { code: 1, text: "rejected\u{1b}[31m\nhint: pull first\nand a very long line that must be cut instead of spilling over the border of the card".into() },
                }),
            }
            for depth in DEPTHS {
                let (buf, _) = render(&mut h, w, ht, depth, 2_000);
                no_hidden_cells(&buf, &format!("overlay {which} {w}x{ht} {depth:?}"));
            }
        }
    }
}

fn col(row: &str, needle: &str) -> Option<usize> {
    row.find(needle).map(|b| row[..b].chars().count())
}

fn is_edge(buf: &Buffer, x: u16, y: u16) -> bool {
    "╭╮╰╯│".contains(buf[(x, y)].symbol())
}

#[test]
fn status_at_135x30_is_the_git_box_changes_over_commit_and_the_diff_over_the_remote_box() {
    let mut h = full();
    h.v.pending.clear();
    let (buf, hits) = render(&mut h, 135, 30, Depth::True, 2_000);
    let rows: Vec<String> = (0..30).map(|y| row_text(&buf, y)).collect();
    assert_eq!(col(&rows[0], "╭─ Git"), Some(0), "{}", rows[0]);
    assert_eq!(col(&rows[0], "╭─ Changes 7"), Some(20), "{}", rows[0]);
    assert_eq!(col(&rows[0], "╭─ Diff"), Some(66), "{}", rows[0]);
    assert!(
        rows[1].starts_with("│ LOCAL") && rows[2].contains("▌ Status"),
        "the rail's groups, the open entry marked: {} / {}",
        rows[1],
        rows[2]
    );
    assert!(
        rows[2].contains('7'),
        "the rail counts the changes: {}",
        rows[2]
    );
    assert!(rows[7].contains("GITHUB"), "{}", rows[7]);
    assert!(rows[12].contains("Threads"), "{}", rows[12]);
    assert!(
        rows.iter().any(|r| r.contains("STAGED  2"))
            && rows.iter().any(|r| r.contains("UNSTAGED  3"))
            && rows.iter().any(|r| r.contains("UNTRACKED  2")),
        "{rows:#?}"
    );
    let lib = rows
        .iter()
        .find(|r| r.contains("▌ M src/lib.rs"))
        .expect("the selected file");
    assert!(lib.contains("+4 −1"), "line counts beside the file: {lib}");
    assert_eq!(col(&rows[19], "╭─ Commit"), Some(20), "{}", rows[19]);
    assert!(rows[19].contains("2 staged"), "{}", rows[19]);
    assert!(rows[20].contains("no message yet"), "{}", rows[20]);
    assert!(rows[22].contains("c commit   C amend"), "{}", rows[22]);
    assert!(
        rows[0].contains("src/lib.rs  staged  +2 −1  hunk 1/2"),
        "the diff's file and where it stands sit in its border: {}",
        rows[0]
    );
    assert!(rows.iter().any(|r| r.contains("@@ -1,4 +1,4 @@ fn dial")));
    assert_eq!(col(&rows[26], "╭─ Remote"), Some(0), "{}", rows[26]);
    assert!(rows[26].contains("last fetch 3 m ago"), "{}", rows[26]);
    assert!(
        rows[27].contains("main  → origin/main  ↑1 to push  ↓0 to pull"),
        "{}",
        rows[27]
    );
    assert!(
        rows[28].contains("PR #1") && rows[28].contains("checks ● ◌"),
        "the pull request on the second row: {}",
        rows[28]
    );
    assert!(rows[29].starts_with('╰'), "{}", rows[29]);
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Tab(_)))
            .count(),
        9,
        "every sub view is in the rail"
    );
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Row(_)))
            .count(),
        10
    );
    for want in [Hit::Rail, Hit::List, Hit::Detail] {
        assert!(hits.iter().any(|(_, h)| *h == want), "{want:?}");
    }
    for (r, _) in &hits {
        assert!(r.right() <= 135 && r.bottom() <= 30, "{r:?}");
    }
}

#[test]
fn status_at_80x24_stacks_the_boxes_under_the_switcher() {
    let mut h = full();
    h.v.pending.clear();
    let (buf, hits) = render(&mut h, 80, 24, Depth::True, 2_000);
    let rows: Vec<String> = (0..24).map(|y| row_text(&buf, y)).collect();
    assert!(
        rows[0].contains("Status") && rows[0].contains("Stash"),
        "the sub views are one row: {}",
        rows[0]
    );
    let top = |name: &str| rows.iter().position(|r| r.starts_with(name));
    let (changes, commit, diff, remote) = (
        top("╭─ Changes 7").expect("changes"),
        top("╭─ Commit").expect("commit"),
        top("╭─ Diff").expect("diff"),
        top("╭─ Remote").expect("remote"),
    );
    assert!(
        changes == 1 && changes < commit && commit < diff && diff < remote,
        "{rows:#?}"
    );
    assert_eq!(
        remote, 21,
        "the remote box is three rows on a compact screen"
    );
    assert!(
        rows[22].contains("main") && rows[22].contains("↑1 to push"),
        "{}",
        rows[22]
    );
    assert!(
        rows.iter().any(|r| r.contains("▌ M src/lib.rs")),
        "the selected file stays in view: {rows:#?}"
    );
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Tab(_)))
            .count(),
        4
    );
    for (r, _) in &hits {
        assert!(r.right() <= 80 && r.bottom() <= 24, "{r:?}");
    }
}

#[test]
fn full_screens_give_the_diff_the_extra_width() {
    let mut h = full();
    h.v.pending.clear();
    let (buf, _) = render(&mut h, 180, 45, Depth::True, 2_000);
    let top = row_text(&buf, 0);
    assert_eq!(col(&top, "╭─ Changes 7"), Some(22), "{top}");
    assert_eq!(col(&top, "╭─ Diff"), Some(78), "{top}");
}

#[test]
fn every_sub_view_tiles_the_screen_with_boxes_at_every_breakpoint() {
    for tab_key in ['S', 'L', 'B', 'T', '#', 'I', 'W', 'E', 'V'] {
        let mut h = full();
        h.v.pending.clear();
        h.key(tab_key);
        h.take();
        for (w, ht, rail) in [
            (135u16, 30u16, Some(20u16)),
            (180, 45, Some(22)),
            (100, 24, None),
        ] {
            let (buf, _) = render(&mut h, w, ht, Depth::True, 2_000);
            let first = if rail.is_some() { 0 } else { 1 };
            for y in first..ht {
                assert!(
                    is_edge(&buf, 0, y) && is_edge(&buf, w - 1, y),
                    "{tab_key} {w}x{ht}: row {y} does not reach both sides:\n{}",
                    text_of(&buf)
                );
                if let Some(rw) = rail {
                    // the rail and the body stop and start on the same column down the body
                    if y < ht - 4 {
                        assert!(
                            is_edge(&buf, rw - 1, y) && is_edge(&buf, rw, y),
                            "{tab_key} {w}x{ht}: row {y} has no rail edge:\n{}",
                            text_of(&buf)
                        );
                    }
                }
            }
            assert!(
                row_text(&buf, ht - 1).chars().all(|c| "╰╯─".contains(c)),
                "{tab_key} {w}x{ht}: the bottom row is the remote box's edge"
            );
        }
    }
}

#[test]
fn narrow_screens_swap_the_rail_for_a_switcher_row() {
    let mut h = full();
    let (buf, hits) = render(&mut h, 60, 20, Depth::True, 2_000);
    let top = row_text(&buf, 0);
    assert!(
        top.contains("Status") && top.contains("Stash") && !top.contains("Issues"),
        "{top}"
    );
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Tab(_)))
            .count(),
        4
    );
    h.key('I');
    let (buf, hits) = render(&mut h, 60, 20, Depth::True, 2_000);
    assert!(
        row_text(&buf, 0).contains("Issues"),
        "{}",
        row_text(&buf, 0)
    );
    assert_eq!(
        hits.iter()
            .filter(|(_, h)| matches!(h, Hit::Tab(_)))
            .count(),
        5
    );
}

#[test]
fn the_remote_strip_shows_the_pull_request_checks_one_dot_each() {
    let mut h = full();
    h.v.pending.clear();
    let p = pr(
        1,
        ChecksSummary {
            passed: 2,
            failed: 1,
            pending: 1,
            skipped: 0,
        },
    );
    h.v.prs.detail = None;
    let dots: String =
        h.v.check_dots(&p, &h.cx())
            .iter()
            .map(|s| s.content.to_string())
            .collect();
    assert_eq!(
        dots, "● ● ● ◌",
        "from the summary while the detail is not loaded"
    );
    h.forge(ForgeResp::Detail(detail(1)));
    let dots: String =
        h.v.check_dots(&p, &h.cx())
            .iter()
            .map(|s| s.content.to_string())
            .collect();
    assert_eq!(dots, "● ◌", "the detail's own checks once loaded");
    let many = pr(
        1,
        ChecksSummary {
            passed: 12,
            failed: 0,
            pending: 0,
            skipped: 0,
        },
    );
    h.v.prs.detail = None;
    let dots: String =
        h.v.check_dots(&many, &h.cx())
            .iter()
            .map(|s| s.content.to_string())
            .collect();
    assert!(dots.ends_with(" +4"), "{dots}");
}

#[test]
fn the_diff_pane_shows_hunks_with_a_marker_on_the_current_one() {
    let mut h = H::loaded();
    h.key('j');
    h.git(GitResp::Diff(diff_of("src/net/quic.rs", false)));
    let (buf, _) = render(&mut h, 80, 30, Depth::True, 2_000);
    let t = text_of(&buf);
    assert!(t.contains("src/net/quic.rs  unstaged  +2 −1"), "{t}");
    assert!(t.contains("@@ -1,4 +1,4 @@ fn dial"));
    assert!(t.contains("▎@@ -1,4"), "the current hunk is marked");
    assert!(t.contains("-b") && t.contains("+B"));
}

#[test]
fn the_commit_form_counts_the_subject_and_warns_past_the_limit() {
    let mut h = full();
    h.key('c');
    h.type_str(&"x".repeat(80));
    let (buf, _) = render(&mut h, 100, 30, Depth::True, 2_000);
    let t = text_of(&buf);
    assert!(t.contains("80/72"), "{t}");
    assert!(t.contains("Commit to main"));
    assert!(t.contains("[ ] amend the last commit") && t.contains("[ ] sign off"));
    assert!(t.contains("ctrl-s commit"));
}

#[test]
fn tiny_terminals_get_a_one_line_summary() {
    let mut h = full();
    let (buf, hits) = render(&mut h, 30, 8, Depth::True, 2_000);
    assert!(
        row_text(&buf, 0).contains("main ±"),
        "{}",
        row_text(&buf, 0)
    );
    assert!(hits.is_empty());
    let (buf, _) = render(&mut h, 20, 4, Depth::Mono, 2_000);
    assert!(row_text(&buf, 0).starts_with("main"));
}

#[test]
fn color_depth_changes_styles_and_never_the_text() {
    let mut h = full();
    let rich = text_of(&render(&mut h, 100, 30, Depth::True, 2_000).0);
    let mono = text_of(&render(&mut h, 100, 30, Depth::Mono, 2_000).0);
    let basic = text_of(&render(&mut h, 100, 30, Depth::Ansi16, 2_000).0);
    assert_eq!(rich, mono);
    assert_eq!(rich, basic);
}

#[test]
fn the_selection_bar_glides_between_rows() {
    let mut h = H::loaded();
    h.advance(1_000);
    h.key('j');
    h.key('j');
    let at = |ms: u64| h.v.nav.bar.value(h.t0 + Duration::from_millis(ms));
    assert!((at(1_000) - 1.0).abs() < 0.001);
    let mid = at(1_060);
    assert!(mid > 1.0 && mid < 4.0, "{mid}");
    assert!((at(1_500) - 4.0).abs() < f32::EPSILON);
}

#[test]
fn the_pr_pane_lists_checks_reviews_and_files() {
    let mut h = full();
    h.key('#');
    h.take();
    let (buf, _) = render(&mut h, 120, 30, Depth::True, 2_000);
    let t = text_of(&buf);
    assert!(
        t.contains("Pull requests 2") && t.contains("open ─╮"),
        "the count and the filter sit in the border: {t}"
    );
    assert!(t.contains("#1 Faster QUIC dial 1"));
    assert!(t.contains("feat/quic → main  by zak  2 h"));
    assert!(t.contains("build") && t.contains("clippy"));
    assert!(t.contains("approved · ana approved · 2 comments"));
    assert!(t.contains("allowed: squash, merge"));
    assert!(t.contains("Faster dial."));
    assert!(t.contains("Files (1)") && t.contains("src/net/quic.rs"));
}

#[test]
fn a_forced_delete_or_push_first_confirm_checks_write_access_when_answered() {
    let held = Access {
        write: Err("git claim held by ana".into()),
        banner: Some((Level::Warn, "git claim held by ana".into())),
        held: false,
    };
    let mut h = H::loaded();
    with_branches(&mut h);
    h.key('j');
    h.key('D');
    h.key('y');
    h.take();
    h.git(GitResp::Failed {
        op: "delete-branch",
        err: GitError::Exit {
            code: 1,
            text: "error: the branch 'feat' is not fully merged.".into(),
        },
    });
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    h.access = held.clone();
    h.key('y');
    assert_eq!(warn_text(&h.acts).as_deref(), Some("git claim held by ana"));
    assert!(!h.has(|a| matches!(a, Act::Git(GitReq::DeleteBranch { .. }))));

    let mut h = H::new();
    h.ev(Ev::Shown);
    let mut st = status();
    st.upstream = None;
    h.git(GitResp::Status(st));
    h.git(GitResp::Remote(Some("git@github.com:a/b.git".into())));
    h.key('#');
    h.forge(ForgeResp::List(Vec::new()));
    h.take();
    h.access = held;
    h.key('n');
    assert!(matches!(h.v.overlay, Some(Overlay::Confirm(_))));
    h.key('y');
    assert_eq!(warn_text(&h.acts).as_deref(), Some("git claim held by ana"));
    assert!(!h.has(|a| matches!(a, Act::Git(GitReq::Push { .. }))));
}

#[test]
fn pull_push_and_fetch_wait_for_a_repository() {
    let mut h = H::new();
    h.ev(Ev::Shown);
    h.take();
    for c in ['p', 'P', 'F'] {
        h.key(c);
        assert_eq!(
            warn_text(&h.acts).as_deref(),
            Some("waiting for git status"),
            "key {c}"
        );
        assert!(!h.has(|a| matches!(
            a,
            Act::Git(GitReq::Pull | GitReq::Push { .. } | GitReq::Fetch)
        )));
        h.take();
    }
    h.git(GitResp::NotRepo);
    h.take();
    for c in ['p', 'P', 'F'] {
        h.key(c);
        assert_eq!(
            warn_text(&h.acts).as_deref(),
            Some("this folder is not a git repository"),
            "key {c}"
        );
        assert!(!h.has(|a| matches!(
            a,
            Act::Git(GitReq::Pull | GitReq::Push { .. } | GitReq::Fetch)
        )));
        h.take();
    }
    h.git(GitResp::Status(status()));
    h.take();
    h.key('F');
    assert!(h.has(|a| is_git(a, &GitReq::Fetch)));
}

#[test]
fn keymap_entries_are_all_documented() {
    assert!(
        keymap()
            .iter()
            .all(|(s, k, a)| *s == "Git" && !k.is_empty() && !a.is_empty())
    );
}

mod hub_tests;
