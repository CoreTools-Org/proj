// blocking client for the proj cloud /v1 api; runs on the calling thread, never on the cloud runtime

use crate::cloud::CloudCfg;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{fmt, sync::OnceLock, time::Duration};
use ureq::{Agent, Body, RequestBuilder, http::Response};

const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum ApiError {
    NotSignedIn,
    PlanRequired {
        pricing: String,
    },
    Conflict(String),
    NotFound(String),
    Status {
        status: u16,
        code: String,
        message: String,
    },
    Transport(String),
    Decode(String),
    Local(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::NotSignedIn => f.write_str("not signed in; run `proj login`"),
            ApiError::PlanRequired { pricing } => {
                write!(f, "a paid plan is required; subscribe at {pricing}")
            }
            ApiError::Conflict(m) => write!(f, "conflict: {m}"),
            ApiError::NotFound(m) => f.write_str(m),
            ApiError::Status {
                status,
                code,
                message,
            } => {
                write!(f, "{code}: {message} (HTTP {status})")
            }
            ApiError::Transport(m) | ApiError::Decode(m) | ApiError::Local(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    // the code of a `--json` error object, and whether the same call may work later
    pub fn tag(&self) -> (String, bool) {
        let (code, retryable) = match self {
            ApiError::NotSignedIn => ("not_signed_in", false),
            ApiError::PlanRequired { .. } => ("plan_required", false),
            ApiError::Conflict(_) => ("conflict", false),
            ApiError::NotFound(_) => ("not_found", false),
            ApiError::Status { status, code, .. } => {
                return (code.clone(), matches!(*status, 408 | 429 | 500..=599));
            }
            ApiError::Transport(_) => ("network", true),
            ApiError::Decode(_) => ("protocol", false),
            ApiError::Local(_) => ("failed", false),
        };
        (code.to_owned(), retryable)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UserInfo {
    pub id: String,
    pub email: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PlanInfo {
    #[serde(default)]
    pub name: Option<String>,
    // active, read_only or none
    pub state: String,
    #[serde(default)]
    pub read_only_until: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default)]
    pub storage_bytes: u64,
    #[serde(default)]
    pub storage_quota: u64,
    #[serde(default)]
    pub cache_bytes: u64,
    #[serde(default)]
    pub cache_quota: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Me {
    pub user: UserInfo,
    pub plan: PlanInfo,
    #[serde(default)]
    pub usage: Usage,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MachineInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub current: bool,
}

// the fields of the machine list that decide whether one may be revoked unasked
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MachineRow {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub ephemeral: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ProjectSummary {
    pub id: String,
    pub name: String,
    // cloud or relay
    pub mode: String,
    // owner, editor or viewer
    pub role: String,
    #[serde(default)]
    pub owner_email: String,
    #[serde(default)]
    pub storage_bytes: u64,
    #[serde(default)]
    pub host_online: bool,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub user_id: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
    pub role: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PendingInvite {
    pub id: String,
    pub email: String,
    pub role: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Roster {
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(default)]
    pub invites: Vec<PendingInvite>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ProjectDetail {
    #[serde(flatten)]
    pub project: ProjectSummary,
    #[serde(default)]
    pub members: Vec<Member>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ConnectInfo {
    pub mode: String,
    // the host's proj-pub3: public keys the guest pins for the noise handshake
    pub host_key: String,
    pub role: String,
    #[serde(default)]
    pub read_only: bool,
    // the machine hosting a relay project; None for a project proj cloud hosts itself
    #[serde(default)]
    pub host_machine: Option<String>,
}

// who serves a project right now: proj cloud for a cloud project, else its host machine while that is connected
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct HostInfo {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub machine_id: Option<String>,
    // only for a machine of the caller's own account
    #[serde(default)]
    pub machine_name: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub guests: u32,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub session: String,
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub role: String,
    // cloud, relay or direct
    #[serde(default)]
    pub via: String,
    #[serde(default)]
    pub rtt_us: Option<u64>,
    #[serde(default)]
    pub since: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Invite {
    pub id: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub project_name: String,
    pub role: String,
    #[serde(default)]
    pub invited_by: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub expires_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct VersionInfo {
    pub id: i64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub author: Value,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub change_count: u64,
    #[serde(default)]
    pub bytes_added: u64,
}

// one utc day of GET /v1/me/activity
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct ActivityDay {
    // YYYY-MM-DD
    pub date: String,
    #[serde(default)]
    pub edits: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ActivityEvent {
    pub project_id: String,
    #[serde(default)]
    pub project_name: String,
    pub version_id: i64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub change_count: u64,
}

// edits per day, oldest first, and the newest versions across the caller's projects
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Activity {
    #[serde(default)]
    pub days: Vec<ActivityDay>,
    #[serde(default)]
    pub recent: Vec<ActivityEvent>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RestoreConflict {
    pub path: String,
    #[serde(default)]
    pub current_hash: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct RestoreResult {
    #[serde(default)]
    pub restored: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<RestoreConflict>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CacheToken {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub last_used_at: Option<String>,
}

// the secret is shown once, at creation
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct NewCacheToken {
    pub id: String,
    pub token: String,
}

impl fmt::Debug for NewCacheToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewCacheToken")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct Registered {
    pub machine_id: String,
    pub token: String,
    // set when an enrollment key registered it: the server deletes it after its last connection ends
    #[serde(default)]
    pub ephemeral: bool,
}

// answer of POST /v1/enrollments; the key is shown once
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct Enrollment {
    pub token: String,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub expires_in: u64,
    // the project and role the server scoped the key to; the role may be lower than the one asked for
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub role: String,
}

impl fmt::Debug for Enrollment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enrollment")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Registered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registered")
            .field("machine_id", &self.machine_id)
            .field("ephemeral", &self.ephemeral)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MachineSpec {
    pub name: String,
    pub os: String,
    pub arch: String,
    pub noise_key: String,
    // base64 ml-kem-768 encapsulation key; the server derives the key id from both
    pub kem_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
}

// answer of POST /v1/machines/challenge
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MachineChallenge {
    pub challenge: String,
    pub server_key: String,
    // base64 ml-kem-768 ciphertext to the kem key named in the request
    pub kem_ct: String,
    #[serde(default)]
    pub expires_in: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectMode {
    Cloud,
    Relay,
}

impl ProjectMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectMode::Cloud => "cloud",
            ProjectMode::Relay => "relay",
        }
    }
}

// body of PATCH /v1/projects/{id}; unset fields are left alone
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProjectPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_machine_id: Option<String>,
}

pub(crate) fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// one agent per process: its connection pool keeps a socket (and tls session) open across requests
pub(crate) fn agent() -> Agent {
    static SHARED: OnceLock<Agent> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            Agent::new_with_config(
                Agent::config_builder()
                    .http_status_as_error(false)
                    .timeout_global(Some(TIMEOUT))
                    .build(),
            )
        })
        .clone()
}

// error bodies are {"error": code, "message": text}
fn error_fields(status: u16, body: &str) -> (String, String) {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let code = field("error").unwrap_or_else(|| format!("http_{status}"));
    let message = field("message")
        .or_else(|| field("error_description"))
        .unwrap_or_else(|| {
            let t = body.trim();
            if t.is_empty() || t.len() > 200 {
                format!("request failed with HTTP {status}")
            } else {
                t.to_owned()
            }
        });
    (code, message)
}

pub(crate) fn map_status(base: &str, status: u16, body: &str) -> ApiError {
    let (code, message) = error_fields(status, body);
    match status {
        401 => ApiError::NotSignedIn,
        402 => ApiError::PlanRequired {
            pricing: format!("{}/pricing", base.trim_end_matches('/')),
        },
        404 => ApiError::NotFound(message),
        409 => ApiError::Conflict(message),
        _ => ApiError::Status {
            status,
            code,
            message,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    NotFound(String),
    Ambiguous(String, Vec<String>),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::NotFound(s) => write!(f, "no project '{s}' (see `proj projects`)"),
            ResolveError::Ambiguous(s, all) => write!(
                f,
                "'{s}' matches several projects; use owner/name: {}",
                all.join(", ")
            ),
        }
    }
}

impl std::error::Error for ResolveError {}

// a project by id, by name, or by owner/name where owner is an email or its local part
pub fn pick_project<'a>(
    list: &'a [ProjectSummary],
    spec: &str,
) -> Result<&'a ProjectSummary, ResolveError> {
    if let Some(p) = list.iter().find(|p| p.id == spec) {
        return Ok(p);
    }
    let (owner, name) = match spec.split_once('/') {
        Some((o, n)) => (Some(o), n),
        None => (None, spec),
    };
    let hits: Vec<&ProjectSummary> = list
        .iter()
        .filter(|p| p.name == name)
        .filter(|p| {
            owner.is_none_or(|o| p.owner_email == o || p.owner_email.split('@').next() == Some(o))
        })
        .collect();
    match hits.as_slice() {
        [] => Err(ResolveError::NotFound(spec.to_owned())),
        [one] => Ok(one),
        many => Err(ResolveError::Ambiguous(
            spec.to_owned(),
            many.iter()
                .map(|p| format!("{}/{}", p.owner_email, p.name))
                .collect(),
        )),
    }
}

pub struct Api {
    agent: Agent,
    base: String,
    token: Option<String>,
}

impl Api {
    pub fn new(cfg: &CloudCfg, token: Option<String>) -> Self {
        Self {
            agent: agent(),
            base: cfg.url.clone(),
            token,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn auth<B>(&self, rb: RequestBuilder<B>) -> RequestBuilder<B> {
        match &self.token {
            Some(t) => rb.header("Authorization", format!("Bearer {t}")),
            None => rb,
        }
    }

    fn finish<T: DeserializeOwned>(
        &self,
        r: Result<Response<Body>, ureq::Error>,
    ) -> Result<T, ApiError> {
        let mut resp =
            r.map_err(|e| ApiError::Transport(format!("cannot reach {}: {e}", self.base)))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| ApiError::Transport(format!("reading the response failed: {e}")))?;
        if !(200..300).contains(&status) {
            return Err(map_status(&self.base, status, &text));
        }
        let t = if text.trim().is_empty() {
            "null"
        } else {
            &text
        };
        serde_json::from_str(t)
            .map_err(|e| ApiError::Decode(format!("unexpected response from {}: {e}", self.base)))
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.finish(self.auth(self.agent.get(self.url(path))).call())
    }

    fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.finish(self.auth(self.agent.delete(self.url(path))).call())
    }

    fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, ApiError> {
        self.finish(self.auth(self.agent.post(self.url(path))).send_json(body))
    }

    fn patch<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, ApiError> {
        self.finish(self.auth(self.agent.patch(self.url(path))).send_json(body))
    }

    // authenticated with the device flow session token or an enrollment key
    pub fn machine_challenge(&self, kem_key: &str) -> Result<MachineChallenge, ApiError> {
        self.post("/v1/machines/challenge", &json!({ "kem_key": kem_key }))
    }

    // authenticated with the device flow session token or an enrollment key; the server swaps it for a machine token
    pub fn register_machine(&self, spec: &MachineSpec) -> Result<Registered, ApiError> {
        self.post("/v1/machines", spec)
    }

    // a one-time key that lets another machine register without a browser; the machine it makes is ephemeral
    // and the server scopes it to this one project and role
    pub fn create_enrollment(
        &self,
        label: &str,
        project_id: &str,
        role: &str,
    ) -> Result<Enrollment, ApiError> {
        self.post("/v1/enrollments", &enrollment_body(label, project_id, role))
    }

    pub fn me(&self) -> Result<Me, ApiError> {
        self.get("/v1/me")
    }

    pub fn machines(&self) -> Result<Vec<MachineInfo>, ApiError> {
        self.get("/v1/machines")
    }

    pub fn machine_rows(&self) -> Result<Vec<MachineRow>, ApiError> {
        self.get("/v1/machines")
    }

    pub fn activity(&self, days: u32) -> Result<Activity, ApiError> {
        self.get(&format!("/v1/me/activity?days={days}"))
    }

    pub fn rename_machine(&self, id: &str, name: &str) -> Result<Value, ApiError> {
        self.patch(
            &format!("/v1/machines/{}", enc(id)),
            &json!({ "name": name }),
        )
    }

    // `self` revokes the machine this token belongs to
    pub fn revoke_machine(&self, id: &str) -> Result<Value, ApiError> {
        self.delete(&format!("/v1/machines/{}", enc(id)))
    }

    pub fn projects(&self) -> Result<Vec<ProjectSummary>, ApiError> {
        self.get("/v1/projects")
    }

    pub fn resolve_project(&self, spec: &str) -> Result<ProjectSummary, ApiError> {
        let all = self.projects()?;
        match pick_project(&all, spec) {
            Ok(p) => Ok(p.clone()),
            Err(e @ ResolveError::NotFound(_)) => Err(ApiError::NotFound(e.to_string())),
            Err(e) => Err(ApiError::Local(e.to_string())),
        }
    }

    pub fn create_project(
        &self,
        name: &str,
        mode: ProjectMode,
    ) -> Result<ProjectSummary, ApiError> {
        self.post(
            "/v1/projects",
            &json!({ "name": name, "mode": mode.as_str() }),
        )
    }

    pub fn project(&self, id: &str) -> Result<ProjectDetail, ApiError> {
        self.get(&format!("/v1/projects/{}", enc(id)))
    }

    pub fn update_project(&self, id: &str, patch: &ProjectPatch) -> Result<Value, ApiError> {
        self.patch(&format!("/v1/projects/{}", enc(id)), patch)
    }

    pub fn delete_project(&self, id: &str) -> Result<Value, ApiError> {
        self.delete(&format!("/v1/projects/{}", enc(id)))
    }

    // for ending a session on the way out: the global timeout would hold the process for 30 s
    pub fn delete_project_within(&self, id: &str, limit: Duration) -> Result<Value, ApiError> {
        let rb = self.auth(
            self.agent
                .delete(self.url(&format!("/v1/projects/{}", enc(id)))),
        );
        self.finish(rb.config().timeout_global(Some(limit)).build().call())
    }

    pub fn connect(&self, id: &str) -> Result<ConnectInfo, ApiError> {
        self.get(&format!("/v1/projects/{}/connect", enc(id)))
    }

    // a server without the host endpoint answers from the project: its mode and whether a relay host is online
    pub fn host(&self, id: &str) -> Result<HostInfo, ApiError> {
        match self.get(&format!("/v1/projects/{}/host", enc(id))) {
            Err(
                ApiError::NotFound(_)
                | ApiError::Status {
                    status: 404 | 405, ..
                },
            ) => {
                let p = self.project(id)?.project;
                let online = p.host_online || p.mode == "cloud";
                Ok(HostInfo {
                    mode: p.mode,
                    online,
                    ..HostInfo::default()
                })
            }
            other => other,
        }
    }

    pub fn sessions(&self, id: &str) -> Result<Vec<SessionInfo>, ApiError> {
        self.get(&format!("/v1/projects/{}/sessions", enc(id)))
    }

    pub fn roster(&self, id: &str) -> Result<Roster, ApiError> {
        self.get(&format!("/v1/projects/{}/members", enc(id)))
    }

    pub fn members(&self, id: &str) -> Result<Vec<Member>, ApiError> {
        self.roster(id).map(|r| r.members)
    }

    pub fn withdraw_invite(&self, id: &str, invite: &str) -> Result<Value, ApiError> {
        self.delete(&format!("/v1/projects/{}/invites/{}", enc(id), enc(invite)))
    }

    // access starts when the invitee accepts, whether or not the address has an account
    pub fn add_member(&self, id: &str, email: &str, role: &str) -> Result<Value, ApiError> {
        self.post(
            &format!("/v1/projects/{}/members", enc(id)),
            &json!({ "email": email, "role": role }),
        )
    }

    pub fn remove_member(&self, id: &str, user_id: &str) -> Result<Value, ApiError> {
        self.delete(&format!(
            "/v1/projects/{}/members/{}",
            enc(id),
            enc(user_id)
        ))
    }

    pub fn invites(&self) -> Result<Vec<Invite>, ApiError> {
        self.get("/v1/invites")
    }

    pub fn accept_invite(&self, id: &str) -> Result<Value, ApiError> {
        self.post(&format!("/v1/invites/{}/accept", enc(id)), &json!({}))
    }

    pub fn files(&self, id: &str, dir: &str) -> Result<Vec<Value>, ApiError> {
        self.get(&format!("/v1/projects/{}/files?dir={}", enc(id), enc(dir)))
    }

    pub fn versions(
        &self,
        id: &str,
        before: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Vec<VersionInfo>, ApiError> {
        let mut q = Vec::new();
        if let Some(b) = before {
            q.push(format!("before={b}"));
        }
        if let Some(l) = limit {
            q.push(format!("limit={l}"));
        }
        let q = if q.is_empty() {
            String::new()
        } else {
            format!("?{}", q.join("&"))
        };
        self.get(&format!("/v1/projects/{}/versions{q}", enc(id)))
    }

    pub fn version(&self, id: &str, version: i64) -> Result<Value, ApiError> {
        self.get(&format!("/v1/projects/{}/versions/{version}", enc(id)))
    }

    pub fn diff(&self, id: &str, version: i64, path: &str) -> Result<Value, ApiError> {
        self.get(&format!(
            "/v1/projects/{}/versions/{version}/diff?path={}",
            enc(id),
            enc(path)
        ))
    }

    pub fn restore(
        &self,
        id: &str,
        version: i64,
        paths: Option<&[String]>,
    ) -> Result<RestoreResult, ApiError> {
        let body = match paths {
            Some(p) => json!({ "version": version, "paths": p }),
            None => json!({ "version": version }),
        };
        self.post(&format!("/v1/projects/{}/restore", enc(id)), &body)
    }

    pub fn cache_tokens(&self) -> Result<Vec<CacheToken>, ApiError> {
        self.get("/v1/cache-tokens")
    }

    // with a namespace the server binds the token to that partition; without one it spans the account
    pub fn create_cache_token(
        &self,
        name: &str,
        namespace: Option<&str>,
    ) -> Result<NewCacheToken, ApiError> {
        self.post("/v1/cache-tokens", &cache_token_body(name, namespace))
    }

    pub fn revoke_cache_token(&self, id: &str) -> Result<Value, ApiError> {
        self.delete(&format!("/v1/cache-tokens/{}", enc(id)))
    }
}

fn enrollment_body(label: &str, project_id: &str, role: &str) -> Value {
    json!({ "label": label, "project_id": project_id, "role": role })
}

fn cache_token_body(name: &str, namespace: Option<&str>) -> Value {
    match namespace {
        Some(ns) => json!({ "name": name, "namespace": ns }),
        None => json!({ "name": name }),
    }
}

// a part body may take this long; the server cuts one off after two minutes
const PART_TIMEOUT: Duration = Duration::from_secs(150);
// one ranged read of an object body, from the response headers to its last byte
const BODY_TIMEOUT: Duration = Duration::from_secs(300);

// errors of the shared storage routes keep the server's code: several 409s call for different handling
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedError {
    NotSignedIn,
    PlanRequired {
        pricing: String,
        message: String,
    },
    Forbidden(String),
    NotFound(String),
    NoEpoch,
    RotateRequired,
    StaleEpoch(String),
    // a new epoch is accepted at most once per rotation window; the server names the seconds left
    EpochNotDue {
        retry_after: Option<u64>,
    },
    TooManyObjects(String),
    PartBusy,
    PartsMissing(String),
    Conflict(String),
    BadRequest(String),
    RequestTimeout,
    TooLarge(String),
    RangeNotSatisfiable,
    ContentMismatch(String),
    RateLimited {
        retry_after: Option<u64>,
    },
    QuotaExceeded(String),
    Unavailable(String),
    Status {
        status: u16,
        code: String,
        message: String,
    },
    Transport(String),
    Decode(String),
    // an upload kept for `waited_secs` of retrying without progress, then given up on and removed
    GaveUp {
        waited_secs: u64,
        cause: Box<SharedError>,
    },
}

impl SharedError {
    // how long to wait before the same request may succeed; None when sending it again cannot help
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            SharedError::RateLimited { retry_after } => {
                Some(Duration::from_secs(retry_after.unwrap_or(1).clamp(1, 60)))
            }
            SharedError::PartBusy => Some(Duration::from_secs(2)),
            SharedError::RequestTimeout
            | SharedError::Unavailable(_)
            | SharedError::Transport(_) => Some(Duration::from_secs(1)),
            _ => None,
        }
    }
}

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SharedError::NotSignedIn => f.write_str("not signed in; run `proj login`"),
            SharedError::PlanRequired { pricing, message } => write!(f, "{message}; see {pricing}"),
            SharedError::Forbidden(m) => write!(f, "not allowed: {m}"),
            SharedError::NotFound(m)
            | SharedError::TooManyObjects(m)
            | SharedError::Conflict(m)
            | SharedError::TooLarge(m)
            | SharedError::ContentMismatch(m)
            | SharedError::QuotaExceeded(m)
            | SharedError::Transport(m)
            | SharedError::Decode(m) => f.write_str(m),
            SharedError::NoEpoch => f.write_str(
                "the project has no shared key yet; proj creates it when an editor's machine next runs",
            ),
            SharedError::RotateRequired => f.write_str(
                "someone lost access to the project, so its shared key is being changed; try again in a moment",
            ),
            SharedError::StaleEpoch(m) => {
                write!(f, "the shared key changed while this ran ({m}); try again")
            }
            SharedError::EpochNotDue { .. } => f.write_str(
                "the project has a shared key already; a new one is made only after someone loses access",
            ),
            SharedError::PartBusy => {
                f.write_str("a part of this upload is still being stored; try again shortly")
            }
            SharedError::PartsMissing(m) => write!(f, "the upload is incomplete: {m}"),
            SharedError::BadRequest(m) => write!(f, "the server refused the request: {m}"),
            SharedError::RequestTimeout => {
                f.write_str("the upload was too slow and the server stopped waiting for it")
            }
            SharedError::RangeNotSatisfiable => {
                f.write_str("the requested byte range lies outside the object")
            }
            SharedError::RateLimited { retry_after } => match retry_after {
                Some(s) => write!(f, "the server is busy; try again in {s}s"),
                None => f.write_str("the server is busy; try again shortly"),
            },
            SharedError::Unavailable(m) => write!(f, "the server is unavailable: {m}"),
            SharedError::Status {
                status,
                code,
                message,
            } => write!(f, "{code}: {message} (HTTP {status})"),
            SharedError::GaveUp { waited_secs, cause } => write!(
                f,
                "the upload was removed after {} of retrying without progress: {cause}",
                wait_text(*waited_secs)
            ),
        }
    }
}

impl std::error::Error for SharedError {}

fn wait_text(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        _ => format!("{}m {:02}s", secs / 60, secs % 60),
    }
}

pub(crate) fn map_shared(
    base: &str,
    status: u16,
    body: &str,
    retry_after: Option<u64>,
) -> SharedError {
    let (code, message) = error_fields(status, body);
    match (status, code.as_str()) {
        (401, _) => SharedError::NotSignedIn,
        (402, _) => SharedError::PlanRequired {
            pricing: format!("{}/pricing", base.trim_end_matches('/')),
            message,
        },
        (403, _) => SharedError::Forbidden(message),
        (404, _) => SharedError::NotFound(message),
        (408, _) => SharedError::RequestTimeout,
        (409, "no_epoch") => SharedError::NoEpoch,
        (409, "rotate_required") => SharedError::RotateRequired,
        (409, "stale_epoch") => SharedError::StaleEpoch(message),
        (409, "epoch_not_due") => SharedError::EpochNotDue { retry_after },
        (409, "too_many_objects") => SharedError::TooManyObjects(message),
        (409, "part_busy") => SharedError::PartBusy,
        (409, "parts_missing") => SharedError::PartsMissing(message),
        (409, _) => SharedError::Conflict(message),
        (400, _) => SharedError::BadRequest(message),
        (413, _) => SharedError::TooLarge(message),
        (416, _) => SharedError::RangeNotSatisfiable,
        (422, "content_mismatch") => SharedError::ContentMismatch(message),
        (429, _) => SharedError::RateLimited { retry_after },
        (507, "quota_exceeded") => SharedError::QuotaExceeded(message),
        (502..=504, _) => SharedError::Unavailable(message),
        _ => SharedError::Status {
            status,
            code,
            message,
        },
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct SharedPublisher {
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub key_id: String,
    // only for the caller's own machines
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mine: bool,
}

// one row of shared storage as the server keeps it: ciphertext size and sealed meta, never a name
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SharedObject {
    pub id: String,
    pub scope: String,
    // uploading or ready
    pub state: String,
    pub size: u64,
    #[serde(default)]
    pub parts: u32,
    #[serde(default)]
    pub parts_done: u32,
    pub epoch: u32,
    pub meta: String,
    pub fk_wrap: String,
    #[serde(default)]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub age_secs: u64,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub session_bound: bool,
    #[serde(default)]
    pub publisher: SharedPublisher,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct SharedList {
    #[serde(default)]
    pub retention: String,
    #[serde(default)]
    pub epoch: Option<u32>,
    #[serde(default)]
    pub rotate: bool,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub ready_count: u64,
    #[serde(default)]
    pub ready_bytes: u64,
    #[serde(default)]
    pub temp_count: u64,
    #[serde(default)]
    pub objects: Vec<SharedObject>,
}

// body of POST /v1/projects/{id}/shared; meta and fk_wrap are base64, content_hash lowercase hex
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NewSharedObject {
    pub id: String,
    pub scope: String,
    pub size: u64,
    pub epoch: u32,
    pub meta: String,
    pub fk_wrap: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SharedCreated {
    pub id: String,
    pub part_size: u64,
    #[serde(default)]
    pub parts: u32,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PartAck {
    pub n: u32,
    #[serde(default)]
    pub parts_done: u32,
    #[serde(default)]
    pub duplicate: bool,
}

// body of PATCH .../shared/{obj}; `expires_at: Some(None)` sends null, which keeps the object until deleted
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SharedPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Option<String>>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SharedWrap {
    pub epoch: u32,
    pub wrapper_key_id: String,
    pub wrap: String,
    #[serde(default)]
    pub created_at: String,
}

// a roster machine without a wrap for the latest epoch
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MissingKey {
    pub key_id: String,
    #[serde(default)]
    pub machine_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub ephemeral: bool,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct SharedKeys {
    #[serde(default)]
    pub epoch: Option<u32>,
    #[serde(default)]
    pub rotate: bool,
    #[serde(default)]
    pub rotate_at: Option<String>,
    // the calling machine's own wraps, every epoch
    #[serde(default)]
    pub wraps: Vec<SharedWrap>,
    // editors only
    #[serde(default)]
    pub missing: Vec<MissingKey>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WrapPost {
    pub recipient_key_id: String,
    pub wrapper_key_id: String,
    pub wrap: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FkWrapPost {
    pub id: String,
    pub fk_wrap: String,
}

// body of POST .../shared/keys
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KeysPost {
    pub epoch: u32,
    pub new_epoch: bool,
    pub wraps: Vec<WrapPost>,
    pub fk_wraps: Vec<FkWrapPost>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct KeysSaved {
    pub epoch: u32,
    #[serde(default)]
    pub stored: u64,
    // recipients that keep a wrap another live machine made
    #[serde(default)]
    pub refused: u64,
    #[serde(default)]
    pub rewrapped: u64,
    #[serde(default)]
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct SharedAccount {
    pub used: u64,
    pub quota: u64,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct SharedSettings {
    pub retention: String,
    #[serde(default)]
    pub rotate: bool,
    #[serde(default)]
    pub last_session_at: Option<String>,
    #[serde(default)]
    pub objects: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub object_max: u64,
    #[serde(default)]
    pub objects_max: u64,
    #[serde(default)]
    pub readable: bool,
    #[serde(default)]
    pub writable: bool,
    // the owner's allowance across projects, shown to the owner only
    #[serde(default)]
    pub account: Option<SharedAccount>,
}

// the ciphertext of an object, whole or one byte range, as a stream
pub struct SharedBody {
    // first, last and total when the server answered a range
    pub range: Option<(u64, u64, u64)>,
    // the ciphertext blake3 in lowercase hex, without quotes
    pub etag: Option<String>,
    pub reader: Box<dyn std::io::Read + Send>,
}

impl fmt::Debug for SharedBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBody")
            .field("range", &self.range)
            .field("etag", &self.etag)
            .finish_non_exhaustive()
    }
}

// "bytes first-last/total"
fn content_range(v: &str) -> Option<(u64, u64, u64)> {
    let (span, total) = v.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (a, b) = span.split_once('-')?;
    let (a, b, t) = (a.parse().ok()?, b.parse().ok()?, total.parse().ok()?);
    (a <= b && b < t).then_some((a, b, t))
}

fn shared_path(id: &str, rest: &str) -> String {
    format!("/v1/projects/{}/shared{rest}", enc(id))
}

fn obj_path(id: &str, obj: &str, rest: &str) -> String {
    shared_path(id, &format!("/{}{rest}", enc(obj)))
}

impl Api {
    fn shared_error(&self, resp: &mut Response<Body>) -> SharedError {
        let status = resp.status().as_u16();
        let retry = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse().ok());
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        map_shared(&self.base, status, &text, retry)
    }

    fn shared_finish<T: DeserializeOwned>(
        &self,
        r: Result<Response<Body>, ureq::Error>,
    ) -> Result<T, SharedError> {
        let mut resp =
            r.map_err(|e| SharedError::Transport(format!("cannot reach {}: {e}", self.base)))?;
        if !resp.status().is_success() {
            return Err(self.shared_error(&mut resp));
        }
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| SharedError::Transport(format!("reading the response failed: {e}")))?;
        let t = if text.trim().is_empty() {
            "null"
        } else {
            &text
        };
        serde_json::from_str(t).map_err(|e| {
            SharedError::Decode(format!("unexpected response from {}: {e}", self.base))
        })
    }

    pub fn shared_list(&self, id: &str) -> Result<SharedList, SharedError> {
        self.shared_finish(
            self.auth(self.agent.get(self.url(&shared_path(id, ""))))
                .call(),
        )
    }

    pub fn shared_create(
        &self,
        id: &str,
        body: &NewSharedObject,
    ) -> Result<SharedCreated, SharedError> {
        self.shared_finish(
            self.auth(self.agent.post(self.url(&shared_path(id, ""))))
                .send_json(body),
        )
    }

    // exactly the part's bytes; the same body again is acknowledged as a duplicate
    pub fn shared_put_part(
        &self,
        id: &str,
        obj: &str,
        n: u32,
        data: &[u8],
    ) -> Result<PartAck, SharedError> {
        let rb = self
            .auth(
                self.agent
                    .put(self.url(&obj_path(id, obj, &format!("/parts/{n}")))),
            )
            .header("Content-Type", "application/octet-stream");
        self.shared_finish(
            rb.config()
                .timeout_global(Some(PART_TIMEOUT))
                .build()
                .send(data),
        )
    }

    pub fn shared_complete(
        &self,
        id: &str,
        obj: &str,
        content_hash: &str,
    ) -> Result<SharedObject, SharedError> {
        self.shared_finish(
            self.auth(self.agent.post(self.url(&obj_path(id, obj, "/complete"))))
                .send_json(json!({ "content_hash": content_hash })),
        )
    }

    // `range` is an inclusive first and last byte
    pub fn shared_body(
        &self,
        id: &str,
        obj: &str,
        range: Option<(u64, u64)>,
    ) -> Result<SharedBody, SharedError> {
        let mut rb = self.auth(self.agent.get(self.url(&obj_path(id, obj, "/body"))));
        if let Some((first, last)) = range {
            rb = rb.header("Range", format!("bytes={first}-{last}"));
        }
        let r = rb
            .config()
            .timeout_global(None)
            .timeout_connect(Some(TIMEOUT))
            .timeout_recv_response(Some(TIMEOUT))
            .timeout_recv_body(Some(BODY_TIMEOUT))
            .build()
            .call();
        let mut resp =
            r.map_err(|e| SharedError::Transport(format!("cannot reach {}: {e}", self.base)))?;
        if !resp.status().is_success() {
            return Err(self.shared_error(&mut resp));
        }
        let header = |k: &str| {
            resp.headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let range = if resp.status().as_u16() == 206 {
            Some(
                header("content-range")
                    .as_deref()
                    .and_then(content_range)
                    .ok_or_else(|| {
                        SharedError::Decode("a partial body without a valid Content-Range".into())
                    })?,
            )
        } else {
            None
        };
        let etag = header("etag").map(|t| t.trim().trim_matches('"').to_owned());
        Ok(SharedBody {
            range,
            etag,
            reader: Box::new(resp.into_body().into_reader()),
        })
    }

    pub fn shared_update(
        &self,
        id: &str,
        obj: &str,
        patch: &SharedPatch,
    ) -> Result<SharedObject, SharedError> {
        self.shared_finish(
            self.auth(self.agent.patch(self.url(&obj_path(id, obj, ""))))
                .send_json(patch),
        )
    }

    pub fn shared_delete(&self, id: &str, obj: &str) -> Result<(), SharedError> {
        self.shared_finish(
            self.auth(self.agent.delete(self.url(&obj_path(id, obj, ""))))
                .call(),
        )
    }

    pub fn shared_keys(&self, id: &str) -> Result<SharedKeys, SharedError> {
        self.shared_finish(
            self.auth(self.agent.get(self.url(&shared_path(id, "/keys"))))
                .call(),
        )
    }

    pub fn shared_save_keys(&self, id: &str, body: &KeysPost) -> Result<KeysSaved, SharedError> {
        self.shared_finish(
            self.auth(self.agent.post(self.url(&shared_path(id, "/keys"))))
                .send_json(body),
        )
    }

    pub fn shared_settings(&self, id: &str) -> Result<SharedSettings, SharedError> {
        self.shared_finish(
            self.auth(self.agent.get(self.url(&shared_path(id, "/settings"))))
                .call(),
        )
    }

    // owner only; `keep`, `after-session:<n>h|d` or `age:<n>h|d`
    pub fn shared_set_retention(&self, id: &str, retention: &str) -> Result<String, SharedError> {
        #[derive(Deserialize)]
        struct Answer {
            retention: String,
        }
        let a: Answer = self.shared_finish(
            self.auth(self.agent.patch(self.url(&shared_path(id, "/settings"))))
                .send_json(json!({ "retention": retention })),
        )?;
        Ok(a.retention)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_enrollment_request_names_its_project_and_role() {
        assert_eq!(
            enrollment_body("box-1", "prj_9", "editor"),
            json!({ "label": "box-1", "project_id": "prj_9", "role": "editor" })
        );
        assert_eq!(enrollment_body("b", "p", "viewer")["role"], "viewer");
    }

    #[test]
    fn a_cache_token_request_carries_its_namespace_only_when_given() {
        assert_eq!(
            cache_token_body("laptop web", Some("prj_9")),
            json!({ "name": "laptop web", "namespace": "prj_9" })
        );
        assert_eq!(
            cache_token_body("laptop", None),
            json!({ "name": "laptop" })
        );
    }

    #[test]
    fn an_enrollment_answer_reports_the_scope_and_tolerates_older_servers() {
        let e: Enrollment = serde_json::from_str(
            r#"{"token":"pje_x","expires_at":"2026-12-14T10:00:00Z","expires_in":1800,"project_id":"prj_9","role":"viewer"}"#,
        )
        .unwrap();
        assert_eq!(
            (e.project_id.as_str(), e.role.as_str()),
            ("prj_9", "viewer")
        );
        let old: Enrollment = serde_json::from_str(r#"{"token":"pje_x"}"#).unwrap();
        assert!(old.project_id.is_empty() && old.role.is_empty());
    }

    fn proj(id: &str, name: &str, owner: &str) -> ProjectSummary {
        ProjectSummary {
            id: id.into(),
            name: name.into(),
            mode: "cloud".into(),
            role: "owner".into(),
            owner_email: owner.into(),
            storage_bytes: 0,
            host_online: false,
            created_at: String::new(),
        }
    }

    #[test]
    fn status_401_means_login_and_402_points_at_pricing() {
        let e = map_status("https://proj.sh/", 401, r#"{"error":"unauthorized"}"#);
        assert!(matches!(e, ApiError::NotSignedIn));
        assert!(e.to_string().contains("proj login"));
        let e = map_status(
            "https://proj.sh/",
            402,
            r#"{"error":"plan_required","message":"x"}"#,
        );
        assert!(matches!(e, ApiError::PlanRequired { .. }));
        assert!(e.to_string().contains("https://proj.sh/pricing"));
    }

    #[test]
    fn status_409_and_others_carry_the_server_message() {
        let e = map_status(
            "https://x",
            409,
            r#"{"error":"name_taken","message":"name in use"}"#,
        );
        assert!(matches!(&e, ApiError::Conflict(m) if m == "name in use"));
        let e = map_status("https://x", 500, r#"{"error":"internal","message":"boom"}"#);
        assert!(
            matches!(&e, ApiError::Status { status: 500, code, message } if code == "internal" && message == "boom")
        );
        let e = map_status("https://x", 502, "<html>bad gateway</html>");
        assert!(matches!(&e, ApiError::Status { status: 502, code, .. } if code == "http_502"));
        let e = map_status(
            "https://x",
            404,
            r#"{"error":"not_found","message":"no such project"}"#,
        );
        assert!(matches!(&e, ApiError::NotFound(m) if m == "no such project"));
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(enc("src/a b&c.rs"), "src%2Fa%20b%26c.rs");
        assert_eq!(enc("Az09-_.~"), "Az09-_.~");
        assert_eq!(enc("é"), "%C3%A9");
    }

    #[test]
    fn projects_resolve_by_id_name_and_owner_qualified_name() {
        let list = vec![
            proj("p1", "web", "ann@x.io"),
            proj("p2", "web", "bob@y.io"),
            proj("p3", "docs", "ann@x.io"),
        ];
        assert_eq!(pick_project(&list, "p2").unwrap().id, "p2");
        assert_eq!(pick_project(&list, "docs").unwrap().id, "p3");
        assert_eq!(pick_project(&list, "bob/web").unwrap().id, "p2");
        assert_eq!(pick_project(&list, "ann@x.io/web").unwrap().id, "p1");
        match pick_project(&list, "web") {
            Err(ResolveError::Ambiguous(_, all)) => assert_eq!(all.len(), 2),
            other => panic!("expected ambiguity, got {other:?}"),
        }
        assert!(matches!(
            pick_project(&list, "nope"),
            Err(ResolveError::NotFound(_))
        ));
        assert!(matches!(
            pick_project(&list, "carl/web"),
            Err(ResolveError::NotFound(_))
        ));
    }

    #[test]
    fn responses_deserialize_with_optional_fields_missing() {
        let me: Me = serde_json::from_str(
            r#"{"user":{"id":"u1","email":"a@b.c","name":"A"},"plan":{"name":null,"state":"none"},"usage":{"storage_bytes":5}}"#,
        )
        .unwrap();
        assert_eq!(me.plan.state, "none");
        assert_eq!(me.plan.name, None);
        assert_eq!(me.usage.storage_bytes, 5);
        assert_eq!(me.usage.cache_quota, 0);

        let d: ProjectDetail = serde_json::from_str(
            r#"{"id":"p","name":"n","mode":"relay","role":"owner","owner_email":"a@b.c","members":[{"user_id":"u2","email":"z@z.z","role":"viewer"}]}"#,
        )
        .unwrap();
        assert_eq!(d.project.mode, "relay");
        assert_eq!(d.members[0].role, "viewer");

        let c: ConnectInfo =
            serde_json::from_str(r#"{"mode":"cloud","host_key":"AAAA","role":"editor"}"#).unwrap();
        assert!(!c.read_only);
        assert_eq!(c.host_machine, None);
        let null: ConnectInfo = serde_json::from_str(
            r#"{"mode":"cloud","host_key":"AAAA","role":"editor","host_machine":null}"#,
        )
        .unwrap();
        assert_eq!(null.host_machine, None);
        let relay: ConnectInfo = serde_json::from_str(
            r#"{"mode":"relay","host_key":"AAAA","role":"editor","host_machine":"m-1"}"#,
        )
        .unwrap();
        assert_eq!(relay.host_machine.as_deref(), Some("m-1"));
    }

    #[test]
    fn activity_deserializes_days_and_recent_versions() {
        let a: Activity = serde_json::from_str(
            r#"{"days":[{"date":"2026-11-28","edits":0},{"date":"2026-11-29","edits":3}],
                "recent":[{"project_id":"p1","project_name":"site","version_id":42,"created_at":"2026-11-29T10:00:00Z","author":"Zak","change_count":7},
                          {"project_id":"p2","version_id":9,"author":null}]}"#,
        )
        .unwrap();
        assert_eq!(a.days.len(), 2);
        assert_eq!(
            a.days[1],
            ActivityDay {
                date: "2026-11-29".into(),
                edits: 3
            }
        );
        assert_eq!(a.recent[0].author.as_deref(), Some("Zak"));
        assert_eq!(
            (a.recent[1].author.as_deref(), a.recent[1].change_count),
            (None, 0)
        );
        assert_eq!(
            serde_json::from_str::<Activity>("{}").unwrap(),
            Activity::default()
        );
    }

    fn shared(status: u16, code: &str) -> SharedError {
        let body = json!({ "error": code, "message": format!("m-{code}") }).to_string();
        map_shared("https://proj.sh/", status, &body, None)
    }

    #[test]
    fn every_shared_error_code_maps_to_its_own_variant() {
        use SharedError as E;
        assert_eq!(shared(401, "unauthorized"), E::NotSignedIn);
        assert_eq!(
            shared(402, "plan_required"),
            E::PlanRequired {
                pricing: "https://proj.sh/pricing".into(),
                message: "m-plan_required".into()
            }
        );
        assert_eq!(shared(403, "forbidden"), E::Forbidden("m-forbidden".into()));
        assert_eq!(shared(404, "not_found"), E::NotFound("m-not_found".into()));
        assert_eq!(shared(408, "request_timeout"), E::RequestTimeout);
        assert_eq!(shared(409, "no_epoch"), E::NoEpoch);
        assert_eq!(shared(409, "rotate_required"), E::RotateRequired);
        assert_eq!(
            shared(409, "stale_epoch"),
            E::StaleEpoch("m-stale_epoch".into())
        );
        assert_eq!(
            shared(409, "epoch_not_due"),
            E::EpochNotDue { retry_after: None }
        );
        assert_eq!(
            map_shared("https://x", 409, r#"{"error":"epoch_not_due"}"#, Some(42)),
            E::EpochNotDue {
                retry_after: Some(42)
            }
        );
        assert_eq!(
            shared(409, "too_many_objects"),
            E::TooManyObjects("m-too_many_objects".into())
        );
        assert_eq!(shared(409, "part_busy"), E::PartBusy);
        assert_eq!(
            shared(409, "parts_missing"),
            E::PartsMissing("m-parts_missing".into())
        );
        assert_eq!(shared(409, "conflict"), E::Conflict("m-conflict".into()));
        assert_eq!(
            shared(400, "bad_request"),
            E::BadRequest("m-bad_request".into())
        );
        assert_eq!(shared(413, "too_large"), E::TooLarge("m-too_large".into()));
        assert_eq!(shared(416, "range_not_satisfiable"), E::RangeNotSatisfiable);
        assert_eq!(
            shared(422, "content_mismatch"),
            E::ContentMismatch("m-content_mismatch".into())
        );
        assert_eq!(
            shared(429, "rate_limited"),
            E::RateLimited { retry_after: None }
        );
        assert_eq!(
            map_shared("https://x", 429, r#"{"error":"rate_limited"}"#, Some(7)),
            E::RateLimited {
                retry_after: Some(7)
            }
        );
        assert_eq!(
            shared(507, "quota_exceeded"),
            E::QuotaExceeded("m-quota_exceeded".into())
        );
        assert!(matches!(
            shared(507, "insufficient_storage"),
            E::Status { status: 507, .. }
        ));
        assert_eq!(
            shared(503, "unavailable"),
            E::Unavailable("m-unavailable".into())
        );
        assert!(matches!(
            map_shared("https://x", 502, "<html>bad gateway</html>", None),
            E::Unavailable(_)
        ));
        assert!(
            matches!(shared(500, "internal"), E::Status { status: 500, code, .. } if code == "internal")
        );
    }

    #[test]
    fn only_passing_conditions_are_retried() {
        assert_eq!(
            SharedError::RateLimited {
                retry_after: Some(9)
            }
            .retry_after(),
            Some(Duration::from_secs(9))
        );
        assert_eq!(
            SharedError::RateLimited {
                retry_after: Some(3600)
            }
            .retry_after(),
            Some(Duration::from_secs(60))
        );
        for e in [
            SharedError::PartBusy,
            SharedError::RequestTimeout,
            SharedError::Unavailable("x".into()),
            SharedError::Transport("x".into()),
        ] {
            assert!(e.retry_after().is_some(), "{e:?}");
        }
        for e in [
            SharedError::NoEpoch,
            SharedError::RotateRequired,
            SharedError::QuotaExceeded("x".into()),
            SharedError::ContentMismatch("x".into()),
            SharedError::Conflict("x".into()),
            SharedError::Forbidden("x".into()),
        ] {
            assert_eq!(e.retry_after(), None, "{e:?}");
        }
    }

    #[test]
    fn shared_errors_tell_the_user_what_happened() {
        let plan = shared(402, "plan_required").to_string();
        assert!(plan.contains("m-plan_required") && plan.contains("https://proj.sh/pricing"));
        assert!(
            SharedError::NoEpoch
                .to_string()
                .contains("no shared key yet")
        );
        assert!(
            SharedError::RotateRequired
                .to_string()
                .contains("try again")
        );
        assert!(
            SharedError::RateLimited {
                retry_after: Some(4)
            }
            .to_string()
            .contains("4s")
        );
        assert_eq!(
            shared(507, "quota_exceeded").to_string(),
            "m-quota_exceeded"
        );
        let gave_up = SharedError::GaveUp {
            waited_secs: 905,
            cause: Box::new(SharedError::Transport("connection reset".into())),
        };
        assert_eq!(
            gave_up.to_string(),
            "the upload was removed after 15m 05s of retrying without progress: connection reset"
        );
        assert_eq!(gave_up.retry_after(), None);
    }

    #[test]
    fn shared_request_bodies_have_the_server_shape() {
        assert_eq!(
            serde_json::to_value(SharedPatch::default()).unwrap(),
            json!({})
        );
        assert_eq!(
            serde_json::to_value(SharedPatch {
                scope: Some("temp".into()),
                expires_at: Some(None)
            })
            .unwrap(),
            json!({ "scope": "temp", "expires_at": null })
        );
        assert_eq!(
            serde_json::to_value(SharedPatch {
                scope: None,
                expires_at: Some(Some("2027-01-01T00:00:00Z".into()))
            })
            .unwrap(),
            json!({ "expires_at": "2027-01-01T00:00:00Z" })
        );
        let body = NewSharedObject {
            id: "ab".repeat(16),
            scope: "project".into(),
            size: 9,
            epoch: 2,
            meta: "bWV0YQ==".into(),
            fk_wrap: "Zms=".into(),
            content_hash: None,
        };
        let v = serde_json::to_value(&body).unwrap();
        assert!(v.get("content_hash").is_none());
        assert_eq!(v["epoch"], 2);
        let keys = KeysPost {
            epoch: 1,
            new_epoch: true,
            wraps: vec![WrapPost {
                recipient_key_id: "r".into(),
                wrapper_key_id: "w".into(),
                wrap: "x".into(),
            }],
            fk_wraps: vec![FkWrapPost {
                id: "o".into(),
                fk_wrap: "f".into(),
            }],
        };
        assert_eq!(
            serde_json::to_value(&keys).unwrap(),
            json!({ "epoch": 1, "new_epoch": true,
                    "wraps": [{ "recipient_key_id": "r", "wrapper_key_id": "w", "wrap": "x" }],
                    "fk_wraps": [{ "id": "o", "fk_wrap": "f" }] })
        );
    }

    #[test]
    fn shared_answers_decode_from_the_server_shape() {
        let l: SharedList = serde_json::from_str(
            r#"{"retention":"after-session:24h","epoch":null,"rotate":false,"count":1,"bytes":40,
                "ready_count":0,"ready_bytes":0,"temp_count":1,"objects":[{"id":"0123456789abcdef0123456789abcdef",
                "scope":"temp","state":"uploading","size":40,"parts":1,"parts_done":0,"epoch":1,"meta":"AA==",
                "fk_wrap":"AA==","content_hash":null,"created_at":"2026-12-14T10:00:00Z","age_secs":3,
                "expires_at":null,"session_bound":false,"publisher":{"machine_id":"m1","key_id":"k","name":null,"mine":true}}]}"#,
        )
        .unwrap();
        assert_eq!(l.epoch, None);
        assert_eq!(l.objects[0].content_hash, None);
        assert!(l.objects[0].publisher.mine);
        let k: SharedKeys = serde_json::from_str(
            r#"{"epoch":3,"rotate":true,"rotate_at":"2026-12-14T10:00:00Z",
                "wraps":[{"epoch":3,"wrapper_key_id":"w","wrap":"x","created_at":"t"}],
                "missing":[{"key_id":"k","machine_id":"m","name":"box","role":"editor","ephemeral":true}]}"#,
        )
        .unwrap();
        assert_eq!(
            (k.epoch, k.rotate, k.missing[0].ephemeral),
            (Some(3), true, true)
        );
        let s: SharedSettings = serde_json::from_str(
            r#"{"retention":"keep","rotate":false,"last_session_at":null,"objects":0,"bytes":0,
                "object_max":4294967296,"objects_max":1000,"readable":true,"writable":false,"account":null}"#,
        )
        .unwrap();
        assert_eq!((s.account, s.writable), (None, false));
        assert_eq!(content_range("bytes 0-9/10"), Some((0, 9, 10)));
        assert_eq!(content_range("bytes 5-4/10"), None);
        assert_eq!(content_range("bytes 0-10/10"), None);
        assert_eq!(content_range("bytes */10"), None);
    }

    type Reply = (u16, Vec<(&'static str, String)>, Vec<u8>);

    // a one-shot http server answering each connection with the next canned reply
    fn stub(replies: Vec<Reply>) -> (String, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, headers, body) in replies {
                let (mut s, _) = listener.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut raw = Vec::new();
                let mut b = [0u8; 4096];
                let head_end = loop {
                    let n = s.read(&mut b).unwrap();
                    assert!(n > 0, "the client closed early");
                    raw.extend_from_slice(&b[..n]);
                    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                while raw.len() < head_end + len {
                    let n = s.read(&mut b).unwrap();
                    raw.extend_from_slice(&b[..n]);
                }
                seen.push(raw);
                let mut reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    reply.push_str(&format!("{k}: {v}\r\n"));
                }
                reply.push_str("\r\n");
                s.write_all(reply.as_bytes()).unwrap();
                s.write_all(&body).unwrap();
            }
            seen
        });
        (url, t)
    }

    #[test]
    fn the_roster_reads_members_and_pending_invites_and_withdraws_one() {
        let ctype = ("Content-Type", "application/json".to_owned());
        let list = br#"{"members":[{"user_id":"u1","email":"a@b.io","name":"A","role":"owner","since":"x"}],"invites":[{"id":"i 1","email":"c@d.io","role":"editor","expires_at":"x"}]}"#;
        let (url, t) = stub(vec![
            (200, vec![ctype.clone()], list.to_vec()),
            (200, vec![ctype], br#"{"status":"withdrawn"}"#.to_vec()),
        ]);
        let api = Api::new(&CloudCfg::new(&url).unwrap(), Some("tok".into()));
        let r = api.roster("p 1").unwrap();
        assert_eq!(r.members.len(), 1);
        assert_eq!(r.members[0].role, "owner");
        assert_eq!(
            (r.invites[0].email.as_str(), r.invites[0].role.as_str()),
            ("c@d.io", "editor")
        );
        api.withdraw_invite("p 1", &r.invites[0].id).unwrap();
        let seen = t.join().unwrap();
        let first = String::from_utf8_lossy(&seen[0]).to_string();
        let second = String::from_utf8_lossy(&seen[1]).to_string();
        assert!(
            first.starts_with("GET /v1/projects/p%201/members "),
            "{first}"
        );
        assert!(
            second.starts_with("DELETE /v1/projects/p%201/invites/i%201 "),
            "{second}"
        );
    }

    #[test]
    fn shared_routes_send_exact_parts_ranges_and_read_retry_after() {
        use std::io::Read;
        let obj = "0123456789abcdef0123456789abcdef";
        let ack = br#"{"n":2,"parts_done":1,"duplicate":false}"#.to_vec();
        let ctype = ("Content-Type", "application/json".to_owned());
        let (url, t) = stub(vec![
            (200, vec![ctype.clone()], ack),
            (
                206,
                vec![
                    ("Content-Range", "bytes 3-7/10".to_owned()),
                    ("ETag", "\"abc\"".to_owned()),
                ],
                b"34567".to_vec(),
            ),
            (
                429,
                vec![ctype, ("Retry-After", "7".to_owned())],
                br#"{"error":"rate_limited","message":"too many requests"}"#.to_vec(),
            ),
            (204, vec![], Vec::new()),
        ]);
        let api = Api::new(&CloudCfg::new(&url).unwrap(), Some("tok".into()));
        let a = api.shared_put_part("p 1", obj, 2, b"hello").unwrap();
        assert_eq!((a.n, a.duplicate), (2, false));
        let mut body = api.shared_body("p 1", obj, Some((3, 7))).unwrap();
        assert_eq!(body.range, Some((3, 7, 10)));
        assert_eq!(body.etag.as_deref(), Some("abc"));
        let mut got = Vec::new();
        body.reader.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"34567");
        assert_eq!(
            api.shared_keys("p 1").unwrap_err(),
            SharedError::RateLimited {
                retry_after: Some(7)
            }
        );
        api.shared_delete("p 1", obj).unwrap();
        let seen = t.join().unwrap();
        let text: Vec<String> = seen
            .iter()
            .map(|r| String::from_utf8_lossy(r).to_ascii_lowercase())
            .collect();
        assert!(text[0].starts_with(&format!("put /v1/projects/p%201/shared/{obj}/parts/2 ")));
        assert!(text[0].contains("content-length: 5\r\n"));
        assert!(text[0].contains("authorization: bearer tok"));
        assert!(seen[0].ends_with(b"\r\n\r\nhello"));
        assert!(text[1].starts_with(&format!("get /v1/projects/p%201/shared/{obj}/body ")));
        assert!(text[1].contains("range: bytes=3-7\r\n"));
        assert!(text[2].starts_with("get /v1/projects/p%201/shared/keys "));
        assert!(text[3].starts_with(&format!("delete /v1/projects/p%201/shared/{obj} ")));
    }

    #[test]
    fn error_variants_render_actionable_messages() {
        assert!(
            ApiError::Conflict("x".into())
                .to_string()
                .contains("conflict")
        );
        let s = ApiError::Status {
            status: 418,
            code: "teapot".into(),
            message: "short".into(),
        };
        assert_eq!(s.to_string(), "teapot: short (HTTP 418)");
    }
}
