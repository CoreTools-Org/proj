// the cloud worker: one serial thread over the blocking api client, plus short-lived threads for sign-in and uploads
use super::msg::Data;
use crate::{
    cloud::{
        Account, CloudCfg,
        api::{
            Activity, Api, ApiError, CacheToken, HostInfo, Invite, MachineInfo, Me, Member,
            ProjectMode, ProjectSummary, agent, map_status,
        },
        dialer::CloudDialer,
        login::{self, DeviceCode, LoginError},
        push,
    },
    config::{self, Dirs},
    crypto::trust::{Identity, PublicKeys},
    links,
    net::conn::{Dial, Dialer},
    proto::{
        PROTO,
        hs::{HsHello, Role},
    },
    settings,
    tui::dash::{self, SessionRow},
};
use crossbeam_channel::{Sender, bounded};
use serde_json::Value;
use std::{io, path::PathBuf, thread};

const QUEUE: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountInfo {
    pub email: String,
    pub url: String,
    pub machine_id: String,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub who: AccountInfo,
    pub me: Option<Me>,
    pub machines: Vec<MachineInfo>,
    pub projects: Vec<ProjectSummary>,
    pub invites: Vec<Invite>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheUsage {
    pub bytes: u64,
    pub deduped_bytes: u64,
    pub quota: u64,
    pub entries: u64,
    pub namespaces: Vec<String>,
    pub last_prune_at: Option<String>,
}

#[derive(Clone, Debug)]
pub enum CloudReq {
    Overview,
    Sessions(String),
    // who hosts a project right now, by id
    Host(String),
    Members(String),
    AddMember {
        id: String,
        email: String,
        role: String,
    },
    RemoveMember {
        id: String,
        user_id: String,
    },
    CreateProject {
        name: String,
        mode: ProjectMode,
        link: Option<PathBuf>,
    },
    // creates (or reuses) a cloud project, links the directory and uploads it
    PushProject {
        name: String,
        root: PathBuf,
    },
    RenameMachine {
        id: String,
        name: String,
    },
    RevokeMachine {
        id: String,
    },
    AcceptInvite(String),
    CacheUsage,
    CachePurge(Option<String>),
    CacheTokens,
    RevokeCacheToken(String),
    // edits per day over this many days and the latest versions, across every project the account can view
    Activity(u32),
    // links a local directory to a cloud project on this machine
    LinkFolder {
        root: PathBuf,
        id: String,
        name: String,
    },
    Login,
    Logout,
}

#[derive(Clone, Debug)]
pub enum CloudResp {
    NotSignedIn,
    Overview(Box<Snapshot>),
    Sessions(String, Vec<SessionRow>),
    // the project id and who hosts it; None when proj cloud knows of no host
    Host(String, Option<crate::tui::app::session::CloudHost>),
    Members(String, Vec<Member>),
    CacheUsage(CacheUsage),
    CacheTokens(Vec<CacheToken>),
    Created(ProjectSummary),
    // a sign-in code to show while the browser step runs
    LoginCode(DeviceCode),
    LoggedIn(String),
    LoggedOut,
    // an upload step: entries done, total entries, bytes sent
    Pushing {
        done: u64,
        total: u64,
        bytes: u64,
    },
    // `refused` are the paths the project would not take, sorted; a push with any is a warning, not a success
    Pushed {
        project: ProjectSummary,
        files: u64,
        bytes: u64,
        notes: Vec<String>,
        refused: Vec<String>,
        hook_samples: u64,
    },
    Activity(Box<Activity>),
    Linked {
        id: String,
        root: PathBuf,
    },
    Done {
        what: &'static str,
    },
    Failed {
        what: &'static str,
        err: String,
    },
}

pub fn req_name(r: &CloudReq) -> &'static str {
    match r {
        CloudReq::Overview => "refresh",
        CloudReq::Sessions(_) => "sessions",
        CloudReq::Host(_) => "host",
        CloudReq::Members(_) => "members",
        CloudReq::AddMember { .. } => "share",
        CloudReq::RemoveMember { .. } => "unshare",
        CloudReq::CreateProject { .. } => "create project",
        CloudReq::PushProject { .. } => "push project",
        CloudReq::RenameMachine { .. } => "rename machine",
        CloudReq::RevokeMachine { .. } => "revoke machine",
        CloudReq::AcceptInvite(_) => "accept invite",
        CloudReq::CacheUsage => "build cache usage",
        CloudReq::CachePurge(_) => "purge build cache",
        CloudReq::CacheTokens => "build cache tokens",
        CloudReq::RevokeCacheToken(_) => "revoke cache token",
        CloudReq::Activity(_) => "activity",
        CloudReq::LinkFolder { .. } => "link folder",
        CloudReq::Login => "sign in",
        CloudReq::Logout => "sign out",
    }
}

fn fail(what: &'static str, e: impl ToString) -> CloudResp {
    CloudResp::Failed {
        what,
        err: e.to_string(),
    }
}

fn api_fail(what: &'static str, e: ApiError) -> CloudResp {
    match e {
        ApiError::NotSignedIn => CloudResp::NotSignedIn,
        e => fail(what, e),
    }
}

fn str_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn parse_usage(v: &Value) -> CacheUsage {
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let namespaces = v
        .get("namespaces")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| match x {
                    Value::String(s) => Some(s.clone()),
                    o => ["namespace", "name"]
                        .iter()
                        .find_map(|k| o.get(*k).and_then(Value::as_str))
                        .map(str::to_owned),
                })
                .collect()
        })
        .unwrap_or_default();
    CacheUsage {
        bytes: n("bytes"),
        deduped_bytes: n("deduped_bytes"),
        quota: n("quota"),
        entries: n("entries"),
        namespaces,
        last_prune_at: v.get("last_prune_at").and_then(str_of),
    }
}

// the build cache endpoints are not on `Api`, so they go through the same agent and error mapping
fn cache_call(
    acct: &Account,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, ApiError> {
    let url = format!("{}{path}", acct.url);
    let auth = format!("Bearer {}", acct.token);
    let a = agent();
    let res = match (method, body) {
        ("POST", b) => a
            .post(&url)
            .header("Authorization", auth.as_str())
            .send_json(b.unwrap_or(Value::Null)),
        _ => a.get(&url).header("Authorization", auth.as_str()).call(),
    };
    let mut resp =
        res.map_err(|e| ApiError::Transport(format!("cannot reach {}: {e}", acct.url)))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| ApiError::Transport(format!("reading the response failed: {e}")))?;
    if !(200..300).contains(&status) {
        return Err(map_status(&acct.url, status, &text));
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).map_err(|e| ApiError::Decode(e.to_string()))
}

fn cloud_host(h: HostInfo) -> crate::tui::app::session::CloudHost {
    crate::tui::app::session::CloudHost {
        mode: h.mode,
        online: h.online,
        machine: h.machine_name,
        machine_id: h.machine_id,
        since: h.since,
        guests: h.guests,
    }
}

fn info(a: &Account) -> AccountInfo {
    AccountInfo {
        email: a.email.clone(),
        url: a.url.clone(),
        machine_id: a.machine_id.clone(),
    }
}

fn overview(acct: &Account) -> CloudResp {
    let f = dash::fetch(acct, None);
    let mut errors = f.errors;
    let invites = match acct.api().invites() {
        Ok(i) => i,
        Err(e) => {
            errors.push(format!("invites: {e}"));
            Vec::new()
        }
    };
    CloudResp::Overview(Box::new(Snapshot {
        who: info(acct),
        me: f.me,
        machines: f.machines,
        projects: f.projects,
        invites,
        errors,
    }))
}

fn local_label(root: &std::path::Path) -> String {
    config::project_name(root).as_str().to_owned()
}

fn push_project(
    acct: &Account,
    dirs: &Dirs,
    name: &str,
    root: &std::path::Path,
    out: &Sender<Data>,
    generation: u64,
) -> CloudResp {
    const WHAT: &str = "push project";
    let emit = |r: CloudResp| {
        let _ = out.send(Data::Cloud(generation, r));
    };
    let identity = match Identity::load_or_create(dirs.trust_dir()) {
        Ok(i) => i,
        Err(e) => return fail(WHAT, format!("identity key: {e}")),
    };
    let api = acct.api();
    let plan = match push::plan(root) {
        Ok(p) => p,
        Err(e) => return fail(WHAT, format!("scanning the tree: {e}")),
    };
    emit(CloudResp::Pushing {
        done: 0,
        total: (plan.files.len() + plan.dirs.len()) as u64,
        bytes: 0,
    });
    let project = match api.create_project(name, ProjectMode::Cloud) {
        Ok(p) => p,
        Err(ApiError::Conflict(_)) => match api.resolve_project(name) {
            Ok(p) if p.mode == "cloud" && p.role != "viewer" => p,
            Ok(_) => return fail(WHAT, format!("'{name}' exists and cannot be pushed to")),
            Err(e) => return api_fail(WHAT, e),
        },
        Err(e) => return api_fail(WHAT, e),
    };
    let _ = links::record(dirs, root, &project.id, &project.name, &acct.url);
    let dialer = CloudDialer::new(
        acct.clone(),
        project.id.clone(),
        format!("{}/{}", acct.url, project.name),
    );
    let info = match dialer.connect_info() {
        Ok(i) => i,
        Err(e) => return fail(WHAT, format!("{e:?}")),
    };
    let Some(host_key) = PublicKeys::from_export(&info.host_key) else {
        return fail(WHAT, "the server sent an unusable host key");
    };
    let hello = match config::machine_name(None) {
        Ok(name) => HsHello {
            proto: PROTO,
            role: Role::Guest,
            name,
            verify: false,
        },
        Err(m) => return fail(WHAT, m),
    };
    let sess = match dialer.dial(&identity, Dial::Resume(host_key), &hello) {
        Ok(s) => s,
        Err(e) => return fail(WHAT, format!("{e:?}")),
    };
    let mut last = std::time::Instant::now();
    let report = push::upload(sess, root, plan, &mut |p| {
        if last.elapsed() >= std::time::Duration::from_millis(250) {
            last = std::time::Instant::now();
            emit(CloudResp::Pushing {
                done: p.done,
                total: p.total,
                bytes: p.bytes,
            });
        }
    });
    match report {
        // refusals are about their own paths alone, so the rest of the push stands and the user sees which
        Ok(r) if r.conflicts == 0 && r.failed == r.refused.len() as u64 => CloudResp::Pushed {
            project,
            files: r.files,
            bytes: r.bytes,
            notes: r.notes,
            refused: r.refused,
            hook_samples: r.hook_samples,
        },
        Ok(r) => fail(
            WHAT,
            format!("{} entries conflicted and {} failed", r.conflicts, r.failed),
        ),
        Err(e) => fail(WHAT, e),
    }
}

fn sign_in(dirs: Dirs, out: Sender<Data>, generation: u64) {
    let send = move |r: CloudResp| {
        let _ = out.send(Data::Cloud(generation, r));
    };
    let central = settings::load_default().map(|(s, _)| s).unwrap_or_default();
    let cfg = CloudCfg::resolve(None, settings::env_url().as_deref(), central.server());
    let (cfg, source) = match cfg {
        Ok(c) => c,
        Err(m) => return send(fail("sign in", m)),
    };
    let shown = send.clone();
    let r = login::login(&dirs, &cfg, source, None, &mut |dc| {
        shown(CloudResp::LoginCode(dc.clone()))
    });
    send(match r {
        Ok(a) => CloudResp::LoggedIn(a.email),
        Err(LoginError::Api(e)) => api_fail("sign in", e),
        Err(e) => fail("sign in", e),
    });
}

fn handle(dirs: &Dirs, req: CloudReq, out: &Sender<Data>, generation: u64) -> Option<CloudResp> {
    let what = req_name(&req);
    if let CloudReq::Login = req {
        let (d, o) = (dirs.clone(), out.clone());
        let spawned = thread::Builder::new()
            .name("proj-login".into())
            .spawn(move || sign_in(d, o, generation));
        return spawned.err().map(|e| fail(what, e));
    }
    if let CloudReq::Logout = req {
        return Some(match login::logout(dirs) {
            Ok(l) => match l.revoke_error {
                Some(e) => fail(
                    what,
                    format!("signed out here; the server could not be told ({e})"),
                ),
                None => CloudResp::LoggedOut,
            },
            Err(e) => fail(what, e),
        });
    }
    let acct = match crate::cloud::require_account(dirs) {
        Ok(a) => a,
        Err(e) => return Some(api_fail(what, e)),
    };
    let api: Api = acct.api();
    let done = |r: Result<Value, ApiError>| match r {
        Ok(_) => CloudResp::Done { what },
        Err(e) => api_fail(what, e),
    };
    Some(match req {
        CloudReq::Overview => overview(&acct),
        CloudReq::Sessions(id) => match dash::fetch_sessions(&acct, &id) {
            Ok(s) => CloudResp::Sessions(id, s),
            Err(ApiError::Status { status: 403, .. }) => CloudResp::Sessions(id, Vec::new()),
            Err(e) => api_fail(what, e),
        },
        CloudReq::Host(id) => match api.host(&id) {
            Ok(h) => CloudResp::Host(id, Some(cloud_host(h))),
            Err(ApiError::Status { status: 403, .. }) => CloudResp::Host(id, None),
            Err(e) => api_fail(what, e),
        },
        CloudReq::Members(id) => match api.members(&id) {
            Ok(m) => CloudResp::Members(id, m),
            Err(e) => api_fail(what, e),
        },
        CloudReq::AddMember { id, email, role } => done(api.add_member(&id, &email, &role)),
        CloudReq::RemoveMember { id, user_id } => done(api.remove_member(&id, &user_id)),
        CloudReq::CreateProject { name, mode, link } => match api.create_project(&name, mode) {
            Ok(p) => {
                if let Some(root) = link {
                    let _ = links::record(dirs, &root, &p.id, &p.name, &acct.url);
                }
                CloudResp::Created(p)
            }
            Err(e) => api_fail(what, e),
        },
        CloudReq::PushProject { name, root } => {
            push_project(&acct, dirs, &name, &root, out, generation)
        }
        CloudReq::RenameMachine { id, name } => done(api.rename_machine(&id, &name)),
        CloudReq::RevokeMachine { id } => done(api.revoke_machine(&id)),
        CloudReq::AcceptInvite(id) => done(api.accept_invite(&id)),
        CloudReq::CacheUsage => match cache_call(&acct, "GET", "/v1/build-cache/usage", None) {
            Ok(v) => CloudResp::CacheUsage(parse_usage(&v)),
            Err(e) => api_fail(what, e),
        },
        CloudReq::CachePurge(ns) => {
            let body = match ns {
                Some(n) => serde_json::json!({ "namespace": n }),
                None => serde_json::json!({}),
            };
            done(cache_call(
                &acct,
                "POST",
                "/v1/build-cache/purge",
                Some(body),
            ))
        }
        CloudReq::CacheTokens => match api.cache_tokens() {
            Ok(t) => CloudResp::CacheTokens(t),
            Err(e) => api_fail(what, e),
        },
        CloudReq::RevokeCacheToken(id) => done(api.revoke_cache_token(&id)),
        CloudReq::Activity(days) => match api.activity(days) {
            Ok(a) => CloudResp::Activity(Box::new(a)),
            Err(e) => api_fail(what, e),
        },
        CloudReq::LinkFolder { root, id, name } => {
            match links::record(dirs, &root, &id, &name, &acct.url) {
                Ok(l) => CloudResp::Linked { id, root: l.path },
                Err(e) => fail(what, e),
            }
        }
        CloudReq::Login | CloudReq::Logout => return None,
    })
}

// the newest request of a kind that only refreshes replaces older waiting ones
fn coalesce(batch: Vec<(u64, CloudReq)>) -> Vec<(u64, CloudReq)> {
    let mut keep = Vec::with_capacity(batch.len());
    for (i, (g, r)) in batch.iter().enumerate() {
        let later = batch[i + 1..]
            .iter()
            .any(|(_, o)| std::mem::discriminant(o) == std::mem::discriminant(r));
        let refresh = matches!(
            r,
            CloudReq::Overview
                | CloudReq::CacheUsage
                | CloudReq::CacheTokens
                | CloudReq::Activity(_)
                | CloudReq::Host(_)
        );
        if !(refresh && later) {
            keep.push((*g, r.clone()));
        }
    }
    keep
}

pub struct CloudWorker {
    tx: Sender<(u64, CloudReq)>,
}

impl CloudWorker {
    pub fn spawn(dirs: Dirs, out: Sender<Data>) -> io::Result<Self> {
        let (tx, rx) = bounded::<(u64, CloudReq)>(QUEUE);
        thread::Builder::new()
            .name("proj-cloud".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    batch.extend(rx.try_iter());
                    for (generation, req) in coalesce(batch) {
                        if let Some(r) = handle(&dirs, req, &out, generation)
                            && out.send(Data::Cloud(generation, r)).is_err()
                        {
                            return;
                        }
                    }
                }
            })?;
        Ok(Self { tx })
    }

    // a full queue drops the request and the caller finds out through its own timeout of waiting
    pub fn send(&self, generation: u64, req: CloudReq) -> bool {
        self.tx.try_send((generation, req)).is_ok()
    }
}

// the name a directory would get as a project, for the new-project flow's default
pub fn default_name(root: &std::path::Path) -> String {
    local_label(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn usage_parses_with_namespaces_as_strings_or_objects_and_missing_fields() {
        let u = parse_usage(&json!({
            "bytes": 10, "deduped_bytes": 4, "quota": 100, "entries": 3,
            "namespaces": ["cargo", { "namespace": "gradle" }, { "name": "bazel" }, 7],
            "last_prune_at": "2026-01-02T03:04:05Z",
        }));
        assert_eq!(
            (u.bytes, u.deduped_bytes, u.quota, u.entries),
            (10, 4, 100, 3)
        );
        assert_eq!(u.namespaces, ["cargo", "gradle", "bazel"]);
        assert_eq!(u.last_prune_at.as_deref(), Some("2026-01-02T03:04:05Z"));
        assert_eq!(parse_usage(&json!({})), CacheUsage::default());
        assert_eq!(
            parse_usage(&json!({ "last_prune_at": 5 }))
                .last_prune_at
                .as_deref(),
            Some("5")
        );
    }

    #[test]
    fn waiting_refreshes_collapse_to_the_newest_and_actions_are_kept() {
        let b = vec![
            (1, CloudReq::Overview),
            (2, CloudReq::RevokeMachine { id: "m".into() }),
            (3, CloudReq::Overview),
            (4, CloudReq::RevokeMachine { id: "n".into() }),
            (5, CloudReq::CacheUsage),
        ];
        let kept: Vec<u64> = coalesce(b).iter().map(|(g, _)| *g).collect();
        assert_eq!(kept, [2, 3, 4, 5]);
    }

    #[test]
    fn requests_have_distinct_human_names() {
        assert_eq!(req_name(&CloudReq::Login), "sign in");
        assert_eq!(req_name(&CloudReq::CachePurge(None)), "purge build cache");
        assert_eq!(req_name(&CloudReq::Activity(14)), "activity");
    }

    #[test]
    fn waiting_activity_refreshes_collapse_too() {
        let b = vec![
            (1, CloudReq::Activity(14)),
            (2, CloudReq::Overview),
            (3, CloudReq::Activity(14)),
        ];
        let kept: Vec<u64> = coalesce(b).iter().map(|(g, _)| *g).collect();
        assert_eq!(kept, [2, 3]);
    }

    #[test]
    fn a_missing_account_answers_not_signed_in_without_the_network() {
        let base = std::env::temp_dir().join(format!("proj-cloud-test-{}", std::process::id()));
        let dirs = Dirs::under(&base);
        dirs.ensure().unwrap();
        let (tx, _rx) = bounded(4);
        let r = handle(&dirs, CloudReq::Overview, &tx, 1);
        let _ = std::fs::remove_dir_all(&base);
        assert!(matches!(r, Some(CloudResp::NotSignedIn)), "{r:?}");
    }
}
