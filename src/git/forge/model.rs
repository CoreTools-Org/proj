// plain data for issues, workflow runs, releases and review threads; shared by the forge backends and the Git view

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IssueView {
    #[default]
    Open,
    Closed,
    Assigned,
    Mentioned,
    // issues referenced by the current pull request or branch
    Linked,
}

impl IssueView {
    pub const ALL: [Self; 5] = [
        Self::Open,
        Self::Closed,
        Self::Assigned,
        Self::Mentioned,
        Self::Linked,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Assigned => "assigned to me",
            Self::Mentioned => "mentions",
            Self::Linked => "linked",
        }
    }

    // search qualifiers for this view; None when it is not a search
    pub fn qualifiers(self) -> Option<&'static str> {
        match self {
            Self::Open => Some(" is:open"),
            Self::Closed => Some(" is:closed"),
            Self::Assigned => Some(" is:open assignee:@me"),
            Self::Mentioned => Some(" is:open mentions:@me"),
            Self::Linked => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueState {
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueSummary {
    pub number: u64,
    pub title: String,
    pub state: IssueState,
    pub author: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub comments: u32,
    // seconds since the epoch
    pub updated: i64,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comment {
    pub author: String,
    pub body: String,
    pub created: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueDetail {
    pub summary: IssueSummary,
    pub body: String,
    pub comments: Vec<Comment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewIssue {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunScope {
    Branch(String),
    Repo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunAct {
    Rerun,
    RerunFailed,
    Cancel,
}

impl RunAct {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rerun => "re-run all jobs",
            Self::RerunFailed => "re-run failed jobs",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Queued,
    Running,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
    Neutral,
    None,
}

impl Conclusion {
    pub fn word(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed out",
            Self::ActionRequired => "action required",
            Self::Neutral => "neutral",
            Self::None => "no conclusion",
        }
    }
}

// what a glyph can say about a run, job or step
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Running,
    Queued,
    Cancelled,
    Skipped,
}

pub fn outcome_of(status: RunStatus, c: Conclusion) -> Outcome {
    match status {
        RunStatus::Queued => Outcome::Queued,
        RunStatus::Running => Outcome::Running,
        RunStatus::Done => match c {
            Conclusion::Success => Outcome::Pass,
            Conclusion::Failure | Conclusion::TimedOut | Conclusion::ActionRequired => {
                Outcome::Fail
            }
            Conclusion::Cancelled => Outcome::Cancelled,
            Conclusion::Skipped | Conclusion::Neutral | Conclusion::None => Outcome::Skipped,
        },
    }
}

fn span(start: i64, end: i64, active: bool, now: i64) -> i64 {
    if start <= 0 {
        return 0;
    }
    let to = if active { now } else { end };
    (to - start).max(0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSummary {
    pub id: u64,
    // the per-workflow run number shown as #N
    pub number: u64,
    pub name: String,
    pub title: String,
    pub branch: String,
    pub sha: String,
    pub event: String,
    pub status: RunStatus,
    pub conclusion: Conclusion,
    pub started: i64,
    pub updated: i64,
    pub url: String,
    pub attempt: u32,
    pub actor: String,
}

impl RunSummary {
    pub fn active(&self) -> bool {
        self.status != RunStatus::Done
    }

    pub fn outcome(&self) -> Outcome {
        outcome_of(self.status, self.conclusion)
    }

    pub fn seconds(&self, now: i64) -> i64 {
        span(self.started, self.updated, self.active(), now)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub number: u32,
    pub status: RunStatus,
    pub conclusion: Conclusion,
    pub started: i64,
    pub completed: i64,
}

impl Step {
    pub fn outcome(&self) -> Outcome {
        outcome_of(self.status, self.conclusion)
    }

    pub fn seconds(&self, now: i64) -> i64 {
        span(
            self.started,
            self.completed,
            self.status != RunStatus::Done,
            now,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub status: RunStatus,
    pub conclusion: Conclusion,
    pub started: i64,
    pub completed: i64,
    pub url: String,
    pub steps: Vec<Step>,
}

impl Job {
    pub fn outcome(&self) -> Outcome {
        outcome_of(self.status, self.conclusion)
    }

    pub fn seconds(&self, now: i64) -> i64 {
        span(
            self.started,
            self.completed,
            self.status != RunStatus::Done,
            now,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunDetail {
    pub run: RunSummary,
    pub jobs: Vec<Job>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Plain,
    Group,
    Error,
    Warn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    // the step the line belongs to; empty when the source does not say
    pub step: String,
    pub text: String,
    pub kind: LogKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseSummary {
    pub id: u64,
    pub tag: String,
    pub name: String,
    pub body: String,
    pub draft: bool,
    pub prerelease: bool,
    pub author: String,
    pub created: i64,
    pub url: String,
    pub assets: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRelease {
    pub tag: String,
    pub title: String,
    pub notes: String,
    // the commit the tag is created on when it does not exist yet
    pub target: String,
    pub draft: bool,
    pub prerelease: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadComment {
    pub author: String,
    pub body: String,
    pub created: i64,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    // the GraphQL node id; replies and resolving address it
    pub id: String,
    pub path: String,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub resolved: bool,
    pub outdated: bool,
    // the diff context of the first comment
    pub hunk: String,
    pub comments: Vec<ThreadComment>,
}

impl Thread {
    // `path:line` or `path:start-line`
    pub fn place(&self) -> String {
        match (self.start_line, self.line) {
            (Some(s), Some(l)) if s != l => format!("{}:{s}-{l}", self.path),
            (_, Some(l)) => format!("{}:{l}", self.path),
            _ => self.path.clone(),
        }
    }
}
