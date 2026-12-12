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
pub struct ProjectDetail {
    #[serde(flatten)]
    pub project: ProjectSummary,
    #[serde(default)]
    pub members: Vec<Member>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ConnectInfo {
    pub mode: String,
    // base64 x25519 key the guest pins for the noise handshake
    pub host_key: String,
    pub role: String,
    #[serde(default)]
    pub read_only: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
}

// answer of GET /v1/machines/challenge
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MachineChallenge {
    pub challenge: String,
    pub server_key: String,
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
pub(crate) fn map_status(base: &str, status: u16, body: &str) -> ApiError {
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

    // authenticated with the device flow session token
    pub fn machine_challenge(&self) -> Result<MachineChallenge, ApiError> {
        self.get("/v1/machines/challenge")
    }

    // authenticated with the device flow session token or an enrollment key; the server swaps it for a machine token
    pub fn register_machine(&self, spec: &MachineSpec) -> Result<Registered, ApiError> {
        self.post("/v1/machines", spec)
    }

    // a one-time key that lets another machine register without a browser; the machine it makes is ephemeral
    pub fn create_enrollment(&self, label: &str) -> Result<Enrollment, ApiError> {
        self.post("/v1/enrollments", &json!({ "label": label }))
    }

    pub fn me(&self) -> Result<Me, ApiError> {
        self.get("/v1/me")
    }

    pub fn machines(&self) -> Result<Vec<MachineInfo>, ApiError> {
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

    pub fn members(&self, id: &str) -> Result<Vec<Member>, ApiError> {
        self.get(&format!("/v1/projects/{}/members", enc(id)))
    }

    // an unknown email becomes a pending invite; the response says which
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

    pub fn create_cache_token(&self, name: &str) -> Result<NewCacheToken, ApiError> {
        self.post("/v1/cache-tokens", &json!({ "name": name }))
    }

    pub fn revoke_cache_token(&self, id: &str) -> Result<Value, ApiError> {
        self.delete(&format!("/v1/cache-tokens/{}", enc(id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
