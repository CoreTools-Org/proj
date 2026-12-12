// client for the instabox sandbox api; the key lives on this machine and never goes to proj cloud

use super::{
    CloudCfg,
    api::{agent, enc},
};
use crate::config::{self, Dirs};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fmt, io,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use ureq::{Agent, Body, RequestBuilder, http::Response, typestate::WithBody};
use zeroize::Zeroizing;

pub const KEY_ENV: &str = "INSTABOX_API_KEY";
pub const URL_ENV: &str = "INSTABOX_API_URL";
pub const DEFAULT_URL: &str = "https://api.instabox.sh";
pub const KEY_FILE: &str = "instabox.key";
pub const TEMPLATE: &str = "agent-browser";

const KEY_PREFIX: &str = "ibk_";
const KEY_MIN: usize = 8;
const KEY_MAX: usize = 256;
const KEY_FILE_MAX: u64 = 1024;
const ATTEMPTS: u32 = 4;
const RETRY_DEFAULT: Duration = Duration::from_secs(2);
const RETRY_CAP: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const OP_WAIT: Duration = Duration::from_secs(25);
const PAGES_MAX: usize = 50;
pub const STDIN_MAX: usize = 1 << 20;
pub const EXEC_TIMEOUT_MAX: u32 = 600;

// every route the client uses, in one place
mod route {
    use super::enc;

    pub const ME: &str = "/v1/me";
    pub const MACHINES: &str = "/v1/machines";

    pub fn machine(id: &str) -> String {
        format!("{MACHINES}/{}", enc(id))
    }

    pub fn operation(id: &str, wait_secs: u64) -> String {
        format!("/v1/operations/{}?wait={wait_secs}s", enc(id))
    }

    pub fn suspend(id: &str) -> String {
        format!("{}/suspend", machine(id))
    }

    pub fn resume(id: &str) -> String {
        format!("{}/resume", machine(id))
    }

    pub fn exec(id: &str) -> String {
        format!("{}/exec", machine(id))
    }

    pub fn files(id: &str, path: &str, mode: &str) -> String {
        format!(
            "{}/files?path={}&mode={}&parents=true",
            machine(id),
            enc(path),
            enc(mode)
        )
    }
}

#[derive(Clone)]
pub struct ApiKey(Zeroizing<String>);

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(..)")
    }
}

impl ApiKey {
    // the error never repeats the input
    pub fn parse(raw: &str) -> Result<Self, String> {
        let t = raw.trim();
        let shaped = t.starts_with(KEY_PREFIX)
            && (KEY_MIN..=KEY_MAX).contains(&t.len())
            && t.bytes().all(|b| b.is_ascii_graphic());
        if !shaped {
            return Err(format!(
                "that is not an instabox key; it starts with {KEY_PREFIX}"
            ));
        }
        Ok(Self(Zeroizing::new(t.to_owned())))
    }

    fn expose(&self) -> &str {
        &self.0
    }

    // text that may have picked the key up, safe to print
    pub fn redact(&self, text: &str) -> String {
        text.replace(self.expose(), "ibk_[redacted]")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySource {
    Env,
    File,
}

pub fn key_path(dirs: &Dirs) -> PathBuf {
    dirs.config.join(KEY_FILE)
}

// INSTABOX_API_KEY wins over the key file
pub fn load_key(dirs: &Dirs) -> Result<Option<(ApiKey, KeySource)>, String> {
    load_key_with(dirs, env::var(KEY_ENV).ok())
}

fn load_key_with(
    dirs: &Dirs,
    env_value: Option<String>,
) -> Result<Option<(ApiKey, KeySource)>, String> {
    if let Some(v) = env_value.filter(|v| !v.trim().is_empty()) {
        let key = ApiKey::parse(&v).map_err(|e| format!("{KEY_ENV}: {e}"))?;
        return Ok(Some((key, KeySource::Env)));
    }
    let path = key_path(dirs);
    let raw = match config::read_private(&path, KEY_FILE_MAX) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let text = String::from_utf8_lossy(&raw);
    let key = ApiKey::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((key, KeySource::File)))
}

// owner-only file in the owner-only config dir, replaced atomically
pub fn save_key(dirs: &Dirs, key: &ApiKey) -> io::Result<()> {
    config::write_private(&dirs.config, KEY_FILE, key.expose().as_bytes())
}

// false when there was no key file
pub fn remove_key(dirs: &Dirs) -> io::Result<bool> {
    match std::fs::remove_file(key_path(dirs)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiFailure {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub request_id: Option<String>,
    pub retryable: bool,
    pub retry_after: Option<u64>,
    pub hint: Option<String>,
}

impl ApiFailure {
    fn headline(&self) -> String {
        match (self.status, self.code.as_str()) {
            (_, "template_not_allowed") => format!(
                "your instabox plan does not allow the {TEMPLATE} template ({})",
                self.message
            ),
            (_, "spec_not_allowed") => format!(
                "that size is not allowed on your instabox plan ({}); `proj sandbox key status` lists the allowed sizes",
                self.message
            ),
            (401 | 403, _) => format!(
                "instabox rejected the key ({}: {})",
                self.code, self.message
            ),
            (429, "quota_exceeded") => format!("instabox quota reached: {}", self.message),
            (429, _) => format!("instabox is rate limiting requests: {}", self.message),
            (503, "no_capacity") => format!("instabox has no capacity right now: {}", self.message),
            (409, "operation_conflict") => {
                format!("another operation is running on that box: {}", self.message)
            }
            _ => format!("instabox: {}: {}", self.code, self.message),
        }
    }
}

impl fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.headline())?;
        if let Some(s) = self.retry_after {
            write!(f, "; retry in {s}s")?;
        } else if self.retryable {
            f.write_str("; try again shortly")?;
        }
        if let Some(h) = &self.hint {
            write!(f, "; {h}")?;
        }
        if let Some(id) = &self.request_id {
            write!(f, " (request {id})")?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum InstaError {
    Api(ApiFailure),
    Transport(String),
    Decode(String),
    // an accepted operation that ended in failure
    Operation(String),
    Timeout(String),
    Local(String),
}

impl fmt::Display for InstaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstaError::Api(a) => fmt::Display::fmt(a, f),
            InstaError::Transport(m)
            | InstaError::Decode(m)
            | InstaError::Operation(m)
            | InstaError::Timeout(m)
            | InstaError::Local(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for InstaError {}

impl InstaError {
    pub fn status(&self) -> Option<u16> {
        match self {
            InstaError::Api(a) => Some(a.status),
            _ => None,
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            InstaError::Api(a) => Some(&a.code),
            _ => None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    pub fn is_quota(&self) -> bool {
        self.code() == Some("quota_exceeded")
    }

    pub fn is_auth(&self) -> bool {
        matches!(self.status(), Some(401 | 403))
            && !matches!(
                self.code(),
                Some("template_not_allowed" | "spec_not_allowed")
            )
    }

    fn retryable(&self) -> bool {
        match self {
            InstaError::Api(a) => a.retryable,
            InstaError::Transport(_) => true,
            _ => false,
        }
    }

    fn retry_delay(&self) -> Duration {
        match self {
            InstaError::Api(ApiFailure {
                retry_after: Some(s),
                ..
            }) => Duration::from_secs(*s).min(RETRY_CAP),
            _ => RETRY_DEFAULT,
        }
    }
}

// error bodies are {"error": {"code", "message", "requestId", "retryable", "retryAfterSeconds"?, "hint"?}}
pub fn parse_failure(status: u16, body: &str, header_retry: Option<u64>) -> ApiFailure {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let body_err = v.get("error").filter(|e| e.is_object());
    let text = |k: &str| {
        body_err
            .and_then(|e| e.get(k))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let code = text("code")
        .or_else(|| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| format!("http_{status}"));
    let message = text("message").unwrap_or_else(|| {
        let t = body.trim();
        if t.is_empty() || t.len() > 200 || t.starts_with('<') {
            format!("request failed with HTTP {status}")
        } else {
            t.to_owned()
        }
    });
    let retryable = body_err
        .and_then(|e| e.get("retryable"))
        .and_then(Value::as_bool)
        .unwrap_or(matches!(
            code.as_str(),
            "no_capacity" | "operation_conflict"
        ));
    ApiFailure {
        status,
        request_id: text("requestId"),
        hint: text("hint"),
        retry_after: body_err
            .and_then(|e| e.get("retryAfterSeconds"))
            .and_then(Value::as_u64)
            .or(header_retry),
        retryable,
        code,
        message,
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub allowed_specs: Vec<Value>,
}

// one allowed size as shown to people, whatever shape the api gives it
pub fn describe_spec(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_owned();
    }
    let num = |k: &str| v.get(k).and_then(Value::as_u64);
    match (num("vcpus"), num("memMiB")) {
        (Some(c), Some(m)) => format!("{c} vcpu, {m} MiB"),
        _ => v.to_string(),
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Machine {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, alias = "status")]
    pub state: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
    #[serde(default)]
    pub spec: Option<MachineSpec>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct MachineSpec {
    #[serde(default)]
    pub vcpus: u32,
    #[serde(default, rename = "memMiB")]
    pub mem_mib: u32,
}

impl Machine {
    pub fn meta(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(Value::as_str)
    }

    pub fn suspended(&self) -> bool {
        self.state.to_ascii_lowercase().contains("suspend")
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub error: Option<Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OpStep {
    Done,
    Failed(String),
    Pending,
}

fn failure_text(e: Option<&Value>) -> String {
    let from = |v: &Value| {
        v.as_str().map(str::to_owned).or_else(|| {
            ["message", "code"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_str).map(str::to_owned))
        })
    };
    e.filter(|v| !v.is_null())
        .and_then(from)
        .unwrap_or_else(|| "the operation failed".to_owned())
}

pub fn op_step(op: &Operation) -> OpStep {
    match op.state.to_ascii_lowercase().as_str() {
        "succeeded" => OpStep::Done,
        "failed" => OpStep::Failed(failure_text(op.error.as_ref())),
        "canceled" | "cancelled" => OpStep::Failed("the operation was cancelled".to_owned()),
        _ => OpStep::Pending,
    }
}

// follows an operation to its end; `fetch` returns the next view of it
pub fn poll_operation(
    first: Operation,
    fetch: &mut dyn FnMut(&str) -> Result<Operation, InstaError>,
) -> Result<Operation, InstaError> {
    let mut op = first;
    loop {
        match op_step(&op) {
            OpStep::Done => return Ok(op),
            OpStep::Failed(m) => return Err(InstaError::Operation(m)),
            OpStep::Pending => op = fetch(&op.id)?,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMachine {
    pub name: String,
    pub template_id: String,
    pub metadata: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u32>,
    #[serde(rename = "memMiB", skip_serializing_if = "Option::is_none")]
    pub mem_mib: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_suspend_after_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_run_minutes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecReq {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub envs: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

impl ExecReq {
    pub fn shell(cmd: impl Into<String>, timeout_seconds: u32) -> Self {
        Self {
            cmd: Some(cmd.into()),
            timeout_seconds: Some(timeout_seconds),
            ..Self::default()
        }
    }

    pub fn with_stdin(mut self, stdin: String) -> Self {
        self.stdin = Some(stdin);
        self
    }

    fn check(&self) -> Result<(), InstaError> {
        if self.cmd.is_some() == self.argv.is_some() {
            return Err(InstaError::Local("exec needs either cmd or argv".into()));
        }
        if self.stdin.as_ref().is_some_and(|s| s.len() > STDIN_MAX) {
            return Err(InstaError::Local("exec stdin is limited to 1 MiB".into()));
        }
        if self
            .timeout_seconds
            .is_some_and(|t| !(1..=EXEC_TIMEOUT_MAX).contains(&t))
        {
            return Err(InstaError::Local(format!(
                "exec timeout must be 1 to {EXEC_TIMEOUT_MAX} seconds"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExecOut {
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub exit_code: i64,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub truncated: bool,
}

impl ExecOut {
    pub fn ok(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }
}

// the query of GET /v1/machines: `metadata=key:value` repeated, ANDed
pub fn machines_query(filters: &[(&str, &str)], cursor: Option<&str>) -> String {
    let mut parts: Vec<String> = filters
        .iter()
        .map(|(k, v)| format!("metadata={}:{}", enc(k), enc(v)))
        .collect();
    if let Some(c) = cursor {
        parts.push(format!("cursor={}", enc(c)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

// a page of machines is a bare array or an object holding one, with the cursor of the next page
pub fn parse_machine_page(v: &Value) -> Result<(Vec<Machine>, Option<String>), String> {
    let list = match v {
        Value::Array(_) => v,
        Value::Object(o) => ["machines", "items", "data", "results"]
            .iter()
            .find_map(|k| o.get(*k).filter(|x| x.is_array()))
            .ok_or("the machine list has no array of machines")?,
        _ => return Err("the machine list is not an array".into()),
    };
    let machines =
        serde_json::from_value(list.clone()).map_err(|e| format!("unexpected machine: {e}"))?;
    let next = v
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    Ok((machines, next))
}

fn idem_key() -> Result<String, InstaError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|_| InstaError::Local("system random source failed".into()))?;
    Ok(format!("proj-{}", crate::crypto::trust::hex(&b)))
}

#[derive(Clone, Copy)]
enum Verb {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

enum Payload {
    Empty,
    Json(Value),
    Raw(Vec<u8>),
}

struct Call {
    verb: Verb,
    path: String,
    payload: Payload,
    idem: Option<String>,
    confirm: Option<String>,
    timeout: Duration,
}

impl Call {
    fn get(path: String) -> Self {
        Self {
            verb: Verb::Get,
            path,
            payload: Payload::Empty,
            idem: None,
            confirm: None,
            timeout: CALL_TIMEOUT,
        }
    }

    // a mutating call carries one idempotency key for all its attempts
    fn mutating(verb: Verb, path: String, payload: Payload) -> Result<Self, InstaError> {
        Ok(Self {
            verb,
            path,
            payload,
            idem: Some(idem_key()?),
            confirm: None,
            timeout: CALL_TIMEOUT,
        })
    }
}

pub struct Instabox {
    agent: Agent,
    base: String,
    key: ApiKey,
    pause: fn(Duration),
}

// the base url from INSTABOX_API_URL, else the public api; plain http only for loopback
pub fn base_url() -> Result<String, String> {
    let raw = env::var(URL_ENV).ok().filter(|v| !v.trim().is_empty());
    CloudCfg::new(raw.as_deref().unwrap_or(DEFAULT_URL))
        .map(|c| c.url)
        .map_err(|e| format!("{URL_ENV}: {e}"))
}

impl Instabox {
    pub fn new(key: ApiKey) -> Result<Self, String> {
        Self::with_base(&base_url()?, key)
    }

    pub fn with_base(base: &str, key: ApiKey) -> Result<Self, String> {
        let cfg = CloudCfg::new(base).map_err(|e| format!("instabox url: {e}"))?;
        Ok(Self {
            agent: agent(),
            base: cfg.url,
            key,
            pause: thread::sleep,
        })
    }

    #[cfg(test)]
    fn without_pauses(mut self) -> Self {
        self.pause = |_| {};
        self
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn dress<B>(&self, rb: RequestBuilder<B>, c: &Call) -> RequestBuilder<B> {
        let mut rb = rb
            .header("X-API-Key", self.key.expose())
            .header("Accept", "application/json");
        if let Some(k) = &c.idem {
            rb = rb.header("Idempotency-Key", k);
        }
        if let Some(t) = &c.confirm {
            rb = rb.header("X-Confirm-Delete", t);
        }
        rb
    }

    fn with_body(rb: RequestBuilder<WithBody>, p: &Payload) -> Result<Response<Body>, ureq::Error> {
        match p {
            Payload::Empty => rb.send_empty(),
            Payload::Json(v) => rb.send_json(v),
            Payload::Raw(b) => rb
                .header("Content-Type", "application/octet-stream")
                .send(&b[..]),
        }
    }

    fn send(&self, c: &Call) -> Result<(u16, String, Option<u64>), InstaError> {
        let full = format!("{}{}", self.base, c.path);
        let url = full.as_str();
        let to = Some(c.timeout);
        let sent = match c.verb {
            Verb::Get => self
                .dress(self.agent.get(url), c)
                .config()
                .timeout_global(to)
                .build()
                .call(),
            Verb::Delete => self
                .dress(self.agent.delete(url), c)
                .config()
                .timeout_global(to)
                .build()
                .call(),
            Verb::Post => Self::with_body(
                self.dress(self.agent.post(url), c)
                    .config()
                    .timeout_global(to)
                    .build(),
                &c.payload,
            ),
            Verb::Put => Self::with_body(
                self.dress(self.agent.put(url), c)
                    .config()
                    .timeout_global(to)
                    .build(),
                &c.payload,
            ),
            Verb::Patch => Self::with_body(
                self.dress(self.agent.patch(url), c)
                    .config()
                    .timeout_global(to)
                    .build(),
                &c.payload,
            ),
        };
        let mut resp = sent.map_err(|e| {
            InstaError::Transport(self.key.redact(&format!("cannot reach {}: {e}", self.base)))
        })?;
        let status = resp.status().as_u16();
        let retry = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let text = resp.body_mut().read_to_string().map_err(|e| {
            InstaError::Transport(
                self.key
                    .redact(&format!("reading the response failed: {e}")),
            )
        })?;
        Ok((status, text, retry))
    }

    // the body of a 2xx answer; `retry` repeats a retryable failure with the same idempotency key
    fn call(&self, c: &Call, retry: bool) -> Result<String, InstaError> {
        let mut attempt = 1;
        loop {
            let r = self.send(c).and_then(|(status, text, retry_after)| {
                if (200..300).contains(&status) {
                    Ok(text)
                } else {
                    let body = self.key.redact(&text);
                    Err(InstaError::Api(parse_failure(status, &body, retry_after)))
                }
            });
            match r {
                Err(e) if retry && attempt < ATTEMPTS && e.retryable() => {
                    (self.pause)(e.retry_delay());
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    fn json<T: DeserializeOwned>(&self, c: &Call, retry: bool) -> Result<T, InstaError> {
        let text = self.call(c, retry)?;
        let t = if text.trim().is_empty() {
            "null"
        } else {
            &text
        };
        serde_json::from_str(t)
            .map_err(|e| InstaError::Decode(format!("unexpected response from instabox: {e}")))
    }

    pub fn me(&self) -> Result<Me, InstaError> {
        self.json(&Call::get(route::ME.to_owned()), true)
    }

    // every machine whose metadata has all the given pairs, across pages
    pub fn machines(&self, filters: &[(&str, &str)]) -> Result<Vec<Machine>, InstaError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..PAGES_MAX {
            let path = format!(
                "{}{}",
                route::MACHINES,
                machines_query(filters, cursor.as_deref())
            );
            let page: Value = self.json(&Call::get(path), true)?;
            let (mut got, next) = parse_machine_page(&page).map_err(InstaError::Decode)?;
            all.append(&mut got);
            match next {
                Some(n) => cursor = Some(n),
                None => return Ok(all),
            }
        }
        Err(InstaError::Decode(
            "the machine list has too many pages".into(),
        ))
    }

    pub fn machine(&self, id_or_name: &str) -> Result<Machine, InstaError> {
        let v: Value = self.json(&Call::get(route::machine(id_or_name)), true)?;
        let inner = v.get("machine").filter(|m| m.is_object()).unwrap_or(&v);
        serde_json::from_value(inner.clone())
            .map_err(|e| InstaError::Decode(format!("unexpected machine: {e}")))
    }

    pub fn create_machine(&self, req: &CreateMachine) -> Result<Operation, InstaError> {
        let body = serde_json::to_value(req).map_err(|e| InstaError::Local(e.to_string()))?;
        let c = Call::mutating(Verb::Post, route::MACHINES.to_owned(), Payload::Json(body))?;
        self.json(&c, true)
    }

    pub fn delete_machine(&self, m: &Machine) -> Result<Operation, InstaError> {
        let mut c = Call::mutating(Verb::Delete, route::machine(&m.id), Payload::Empty)?;
        c.confirm = Some(m.id.clone());
        self.json(&c, true)
    }

    // PATCH replaces the whole metadata map, so callers pass every key the box keeps
    pub fn set_metadata(
        &self,
        id: &str,
        metadata: &BTreeMap<String, String>,
    ) -> Result<Machine, InstaError> {
        let body = serde_json::json!({ "metadata": metadata });
        let c = Call::mutating(Verb::Patch, route::machine(id), Payload::Json(body))?;
        let v: Value = self.json(&c, true)?;
        let inner = v.get("machine").filter(|m| m.is_object()).unwrap_or(&v);
        serde_json::from_value(inner.clone())
            .map_err(|e| InstaError::Decode(format!("unexpected machine: {e}")))
    }

    pub fn suspend_machine(&self, id: &str) -> Result<Operation, InstaError> {
        let c = Call::mutating(Verb::Post, route::suspend(id), Payload::Empty)?;
        self.json(&c, true)
    }

    pub fn resume_machine(&self, id: &str) -> Result<Operation, InstaError> {
        let c = Call::mutating(Verb::Post, route::resume(id), Payload::Empty)?;
        self.json(&c, true)
    }

    pub fn operation(&self, id: &str) -> Result<Operation, InstaError> {
        let mut c = Call::get(route::operation(id, OP_WAIT.as_secs()));
        c.timeout = OP_WAIT + CALL_TIMEOUT;
        self.json(&c, true)
    }

    // long-polls the operation until it succeeds, fails or `limit` passes
    pub fn wait_operation(&self, op: Operation, limit: Duration) -> Result<Operation, InstaError> {
        let deadline = Instant::now() + limit;
        poll_operation(op, &mut |id| {
            if Instant::now() >= deadline {
                return Err(InstaError::Timeout(format!(
                    "instabox did not finish operation {id} within {}s",
                    limit.as_secs()
                )));
            }
            let began = Instant::now();
            let next = self.operation(id)?;
            let floor = Duration::from_secs(1);
            if op_step(&next) == OpStep::Pending && began.elapsed() < floor {
                (self.pause)(floor - began.elapsed());
            }
            Ok(next)
        })
    }

    // never retried: a second run could repeat what the first already did
    pub fn exec(&self, id: &str, req: &ExecReq) -> Result<ExecOut, InstaError> {
        req.check()?;
        let body = serde_json::to_value(req).map_err(|e| InstaError::Local(e.to_string()))?;
        let mut c = Call::mutating(Verb::Post, route::exec(id), Payload::Json(body))?;
        let run = u64::from(req.timeout_seconds.unwrap_or(EXEC_TIMEOUT_MAX));
        c.timeout = Duration::from_secs(run) + CALL_TIMEOUT;
        self.json(&c, false)
    }

    pub fn put_file(
        &self,
        id: &str,
        path: &str,
        mode: &str,
        data: Vec<u8>,
    ) -> Result<(), InstaError> {
        let c = Call::mutating(Verb::Put, route::files(id, path, mode), Payload::Raw(data))?;
        self.call(&c, true).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    const KEY: &str = "ibk_testkey_0123456789";

    fn key() -> ApiKey {
        ApiKey::parse(KEY).unwrap()
    }

    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    struct Stub {
        url: String,
        seen: Arc<Mutex<Vec<Seen>>>,
        thread: thread::JoinHandle<()>,
    }

    impl Stub {
        fn finish(self) -> Vec<Seen> {
            self.thread.join().unwrap();
            self.seen.lock().unwrap().clone()
        }
    }

    fn read_request(s: &mut std::net::TcpStream) -> Seen {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let head_end = loop {
            if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "client closed early");
            raw.extend_from_slice(&buf[..n]);
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let first = lines.next().unwrap();
        let (method, rest) = first.split_once(' ').unwrap();
        let target = rest.split(' ').next().unwrap();
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        let len = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .unwrap_or(0);
        while raw.len() < head_end + len {
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "client closed early");
            raw.extend_from_slice(&buf[..n]);
        }
        Seen {
            method: method.to_owned(),
            target: target.to_owned(),
            headers,
            body: String::from_utf8_lossy(&raw[head_end..head_end + len]).into_owned(),
        }
    }

    fn serve(replies: Vec<(u16, &'static str)>) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let thread = thread::spawn(move || {
            for (status, body) in replies {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "the client never connected");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("accept: {e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                log.lock().unwrap().push(read_request(&mut stream));
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        Stub { url, seen, thread }
    }

    fn client(stub: &Stub) -> Instabox {
        Instabox::with_base(&stub.url, key())
            .unwrap()
            .without_pauses()
    }

    #[test]
    fn keys_are_checked_without_echoing_them_and_redacted_from_text() {
        assert!(ApiKey::parse(" ibk_abcdefgh \n").is_ok());
        for bad in ["", "abc", "ibk_", "ibk_a b c d e", "pje_abcdefghij"] {
            let e = ApiKey::parse(bad).unwrap_err();
            assert!(e.contains("ibk_"), "{e}");
            assert!(bad.len() < 6 || !e.contains(bad), "{e}");
        }
        let k = key();
        let shown = k.redact(&format!("boom {KEY} twice {KEY}"));
        assert!(!shown.contains(KEY) && shown.contains("ibk_[redacted]"));
        assert!(!format!("{k:?}").contains(KEY));
    }

    #[test]
    fn the_key_file_is_private_and_the_environment_overrides_it() {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let base = env::temp_dir().join(format!("proj-ibkey-{}", crate::crypto::trust::hex(&r)));
        let dirs = Dirs::under(&base);
        assert!(load_key_with(&dirs, None).unwrap().is_none());
        assert!(!remove_key(&dirs).unwrap());

        save_key(&dirs, &key()).unwrap();
        #[cfg(unix)]
        assert_eq!(crate::sys::mode_of(key_path(&dirs)) & 0o777, 0o600);
        assert!(crate::sys::private::is_private(&key_path(&dirs)));
        let (loaded, source) = load_key_with(&dirs, None).unwrap().unwrap();
        assert_eq!((loaded.expose(), source), (KEY, KeySource::File));

        let other = "ibk_from_the_environment";
        let (loaded, source) = load_key_with(&dirs, Some(other.into())).unwrap().unwrap();
        assert_eq!((loaded.expose(), source), (other, KeySource::Env));
        let blank = load_key_with(&dirs, Some("  ".into())).unwrap().unwrap();
        assert_eq!(blank.1, KeySource::File);
        let e = load_key_with(&dirs, Some("not a key".into())).unwrap_err();
        assert!(e.contains(KEY_ENV) && !e.contains("not a key"), "{e}");

        assert!(remove_key(&dirs).unwrap());
        assert!(load_key_with(&dirs, None).unwrap().is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn error_envelopes_map_to_clear_messages() {
        let body = |code: &str, extra: &str| {
            format!(r#"{{"error":{{"code":"{code}","message":"m","requestId":"req_1"{extra}}}}}"#)
        };
        let show = |status, b: String| parse_failure(status, &b, None).to_string();

        let auth = show(401, body("invalid_api_key", ""));
        assert!(
            auth.contains("instabox rejected the key") && auth.contains("req_1"),
            "{auth}"
        );
        assert!(show(403, body("forbidden", "")).contains("rejected the key"));
        let tpl = show(403, body("template_not_allowed", ""));
        assert!(
            tpl.contains("does not allow the agent-browser template"),
            "{tpl}"
        );
        assert!(!tpl.contains("rejected"), "{tpl}");
        assert!(show(400, body("spec_not_allowed", "")).contains("proj sandbox key status"));
        let quota = show(429, body("quota_exceeded", r#","retryAfterSeconds":30"#));
        assert!(
            quota.contains("quota reached") && quota.contains("retry in 30s"),
            "{quota}"
        );
        let rate = parse_failure(429, &body("rate_limited", ""), Some(7));
        assert_eq!(rate.retry_after, Some(7));
        assert!(
            rate.to_string().contains("rate limiting") && rate.to_string().contains("retry in 7s")
        );
        let cap = parse_failure(503, &body("no_capacity", ""), None);
        assert!(cap.retryable && cap.to_string().contains("no capacity"));
        let conflict = parse_failure(409, &body("operation_conflict", ""), None);
        assert!(conflict.retryable && conflict.to_string().contains("another operation"));
        let hinted = show(400, body("bad_request", r#","hint":"check the name""#));
        assert!(
            hinted.contains("bad_request") && hinted.contains("check the name"),
            "{hinted}"
        );
        assert!(!parse_failure(400, &body("bad_request", ""), None).retryable);
        let explicit = parse_failure(500, &body("internal", r#","retryable":true"#), None);
        assert!(explicit.retryable);

        let html = parse_failure(502, "<html>bad gateway</html>", None);
        assert_eq!((html.status, html.code.as_str()), (502, "http_502"));
        assert!(!html.message.contains('<'));
        let plain = parse_failure(500, r#"{"error":"oops"}"#, None);
        assert_eq!(plain.code, "oops");
    }

    #[test]
    fn auth_errors_are_told_apart_from_plan_errors() {
        let e = |status, code: &str| {
            InstaError::Api(parse_failure(
                status,
                &format!(r#"{{"error":{{"code":"{code}","message":"m"}}}}"#),
                None,
            ))
        };
        assert!(e(401, "invalid_api_key").is_auth());
        assert!(!e(403, "template_not_allowed").is_auth());
        assert!(e(429, "quota_exceeded").is_quota());
        assert!(e(404, "not_found").is_not_found());
    }

    #[test]
    fn metadata_filters_are_encoded_and_repeated() {
        assert_eq!(machines_query(&[], None), "");
        assert_eq!(
            machines_query(&[("proj", "1"), ("proj_project", "a b&c")], None),
            "?metadata=proj:1&metadata=proj_project:a%20b%26c"
        );
        assert_eq!(
            machines_query(&[("proj", "1")], Some("cur/sor")),
            "?metadata=proj:1&cursor=cur%2Fsor"
        );
    }

    #[test]
    fn machine_pages_parse_in_both_shapes() {
        let bare =
            serde_json::json!([{"id":"m1","name":"a","state":"running","metadata":{"proj":"1"}}]);
        let (list, next) = parse_machine_page(&bare).unwrap();
        assert_eq!((list.len(), next), (1, None));
        assert_eq!(list[0].meta("proj"), Some("1"));
        let wrapped = serde_json::json!({
            "machines": [{"id":"m2","name":"b","status":"suspended","spec":{"memMiB":2048,"vcpus":2}}],
            "nextCursor": "c2"
        });
        let (list, next) = parse_machine_page(&wrapped).unwrap();
        assert_eq!(next.as_deref(), Some("c2"));
        assert_eq!(
            (list[0].state.as_str(), list[0].spec.map(|s| s.mem_mib)),
            ("suspended", Some(2048))
        );
        assert!(parse_machine_page(&serde_json::json!({"nope": 1})).is_err());
        assert!(parse_machine_page(&serde_json::json!("x")).is_err());
    }

    fn op(state: &str, error: Option<Value>) -> Operation {
        Operation {
            id: "op_1".into(),
            machine_id: Some("m1".into()),
            state: state.into(),
            error,
        }
    }

    #[test]
    fn operation_states_map_to_steps() {
        assert_eq!(op_step(&op("succeeded", None)), OpStep::Done);
        assert_eq!(op_step(&op("pending", None)), OpStep::Pending);
        assert_eq!(op_step(&op("running", None)), OpStep::Pending);
        assert_eq!(op_step(&op("", None)), OpStep::Pending);
        let msg = serde_json::json!({"code": "boot_failed", "message": "no disk"});
        assert_eq!(
            op_step(&op("failed", Some(msg))),
            OpStep::Failed("no disk".into())
        );
        assert_eq!(
            op_step(&op("failed", Some(serde_json::json!("plain")))),
            OpStep::Failed("plain".into())
        );
        assert_eq!(
            op_step(&op("failed", None)),
            OpStep::Failed("the operation failed".into())
        );
        assert!(matches!(op_step(&op("cancelled", None)), OpStep::Failed(_)));
    }

    #[test]
    fn polling_follows_an_operation_to_its_end() {
        let mut script = vec![op("running", None), op("succeeded", None)].into_iter();
        let mut asked = Vec::new();
        let done = poll_operation(op("pending", None), &mut |id| {
            asked.push(id.to_owned());
            Ok(script.next().unwrap())
        })
        .unwrap();
        assert_eq!(done.state, "succeeded");
        assert_eq!(asked, ["op_1", "op_1"]);

        let failed = poll_operation(op("pending", None), &mut |_| {
            Ok(op("failed", Some(serde_json::json!("out of disk"))))
        });
        assert!(matches!(failed, Err(InstaError::Operation(m)) if m == "out of disk"));

        let never = poll_operation(op("pending", None), &mut |_| {
            Err(InstaError::Timeout("late".into()))
        });
        assert!(matches!(never, Err(InstaError::Timeout(_))));
        let at_once = poll_operation(op("succeeded", None), &mut |_| panic!("no fetch needed"));
        assert!(at_once.is_ok());
    }

    #[test]
    fn a_create_request_is_camel_case_with_the_key_and_an_idempotency_key() {
        let stub = serve(vec![(
            202,
            r#"{"id":"op_9","machineId":"m9","state":"pending","error":null}"#,
        )]);
        let mut metadata = BTreeMap::new();
        metadata.insert("proj".to_owned(), "1".to_owned());
        let req = CreateMachine {
            name: "proj-web".into(),
            template_id: TEMPLATE.into(),
            metadata,
            vcpus: None,
            mem_mib: None,
            auto_suspend_after_seconds: None,
            max_run_minutes: None,
        };
        let op = client(&stub).create_machine(&req).unwrap();
        assert_eq!(
            (op.id.as_str(), op.machine_id.as_deref()),
            ("op_9", Some("m9"))
        );
        let seen = stub.finish();
        assert_eq!(seen.len(), 1);
        let s = &seen[0];
        assert_eq!(
            (s.method.as_str(), s.target.as_str()),
            ("POST", "/v1/machines")
        );
        assert_eq!(s.header("x-api-key"), Some(KEY));
        assert!(
            s.header("idempotency-key")
                .is_some_and(|k| k.starts_with("proj-") && k.len() > 16)
        );
        assert!(
            s.header("content-type")
                .unwrap()
                .starts_with("application/json")
        );
        let body: Value = serde_json::from_str(&s.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "name": "proj-web",
                "templateId": "agent-browser",
                "metadata": {"proj": "1"}
            })
        );
    }

    #[test]
    fn size_and_lifetime_fields_are_sent_only_when_given() {
        let stub = serve(vec![(202, r#"{"id":"op_1","state":"pending"}"#)]);
        let req = CreateMachine {
            name: "b".into(),
            template_id: TEMPLATE.into(),
            metadata: BTreeMap::new(),
            vcpus: Some(2),
            mem_mib: Some(2048),
            auto_suspend_after_seconds: Some(900),
            max_run_minutes: Some(60),
        };
        client(&stub).create_machine(&req).unwrap();
        let body: Value = serde_json::from_str(&stub.finish()[0].body).unwrap();
        assert_eq!(body["vcpus"], 2);
        assert_eq!(body["memMiB"], 2048);
        assert_eq!(body["autoSuspendAfterSeconds"], 900);
        assert_eq!(body["maxRunMinutes"], 60);
    }

    #[test]
    fn a_delete_confirms_with_the_machine_id_and_carries_an_idempotency_key() {
        let stub = serve(vec![(
            202,
            r#"{"id":"op_d","machineId":"m1","state":"pending"}"#,
        )]);
        let m = Machine {
            id: "m1".into(),
            name: "proj-web".into(),
            state: "running".into(),
            metadata: BTreeMap::new(),
            spec: None,
        };
        client(&stub).delete_machine(&m).unwrap();
        let s = &stub.finish()[0];
        assert_eq!(
            (s.method.as_str(), s.target.as_str()),
            ("DELETE", "/v1/machines/m1")
        );
        assert_eq!(s.header("x-confirm-delete"), Some("m1"));
        assert!(s.header("idempotency-key").is_some());
        assert_eq!(s.header("x-api-key"), Some(KEY));
    }

    #[test]
    fn suspend_and_resume_hit_their_routes_with_idempotency_keys() {
        let stub = serve(vec![
            (202, r#"{"id":"op_s","state":"pending"}"#),
            (202, r#"{"id":"op_r","state":"pending"}"#),
        ]);
        let c = client(&stub);
        c.suspend_machine("m 1").unwrap();
        c.resume_machine("m1").unwrap();
        let seen = stub.finish();
        assert_eq!(seen[0].target, "/v1/machines/m%201/suspend");
        assert_eq!(seen[1].target, "/v1/machines/m1/resume");
        assert!(
            seen.iter()
                .all(|s| s.method == "POST" && s.header("idempotency-key").is_some())
        );
        assert_ne!(
            seen[0].header("idempotency-key"),
            seen[1].header("idempotency-key")
        );
    }

    #[test]
    fn a_list_query_filters_by_metadata_and_follows_the_cursor() {
        let stub = serve(vec![
            (
                200,
                r#"{"machines":[{"id":"m1","name":"a","state":"running"}],"nextCursor":"c2"}"#,
            ),
            (
                200,
                r#"{"machines":[{"id":"m2","name":"b","state":"suspended"}]}"#,
            ),
        ]);
        let all = client(&stub).machines(&[("proj", "1")]).unwrap();
        assert_eq!(
            all.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["m1", "m2"]
        );
        let seen = stub.finish();
        assert_eq!(seen[0].target, "/v1/machines?metadata=proj:1");
        assert_eq!(seen[1].target, "/v1/machines?metadata=proj:1&cursor=c2");
        assert!(
            seen.iter()
                .all(|s| s.method == "GET" && s.header("idempotency-key").is_none())
        );
    }

    #[test]
    fn an_operation_is_long_polled_until_it_succeeds() {
        let stub = serve(vec![
            (200, r#"{"id":"op_1","state":"running"}"#),
            (200, r#"{"id":"op_1","machineId":"m1","state":"succeeded"}"#),
        ]);
        let first = Operation {
            id: "op_1".into(),
            machine_id: None,
            state: "pending".into(),
            error: None,
        };
        let done = client(&stub)
            .wait_operation(first, Duration::from_secs(60))
            .unwrap();
        assert_eq!(done.machine_id.as_deref(), Some("m1"));
        let seen = stub.finish();
        assert_eq!(seen.len(), 2);
        assert!(
            seen.iter()
                .all(|s| s.target == "/v1/operations/op_1?wait=25s")
        );
    }

    #[test]
    fn a_retryable_failure_is_repeated_with_the_same_idempotency_key() {
        let stub = serve(vec![
            (
                503,
                r#"{"error":{"code":"no_capacity","message":"full","retryable":true,"retryAfterSeconds":1}}"#,
            ),
            (202, r#"{"id":"op_1","state":"pending"}"#),
        ]);
        let req = CreateMachine {
            name: "b".into(),
            template_id: TEMPLATE.into(),
            metadata: BTreeMap::new(),
            vcpus: None,
            mem_mib: None,
            auto_suspend_after_seconds: None,
            max_run_minutes: None,
        };
        client(&stub).create_machine(&req).unwrap();
        let seen = stub.finish();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].header("idempotency-key").is_some());
        assert_eq!(
            seen[0].header("idempotency-key"),
            seen[1].header("idempotency-key")
        );
    }

    #[test]
    fn a_rejected_request_surfaces_the_mapped_error_without_retrying() {
        let stub = serve(vec![(
            401,
            r#"{"error":{"code":"invalid_api_key","message":"bad key","requestId":"r1"}}"#,
        )]);
        let e = client(&stub).me().unwrap_err();
        assert!(e.is_auth());
        assert!(e.to_string().contains("instabox rejected the key"));
        assert_eq!(stub.finish().len(), 1);
    }

    #[test]
    fn exec_sends_stdin_and_the_timeout_and_is_never_retried() {
        let stub = serve(vec![(
            503,
            r#"{"error":{"code":"no_capacity","message":"full","retryable":true}}"#,
        )]);
        let req = ExecReq::shell("bash /tmp/x.sh", 600).with_stdin("pje_secret\n".into());
        let e = client(&stub).exec("m1", &req).unwrap_err();
        assert_eq!(e.code(), Some("no_capacity"));
        let seen = stub.finish();
        assert_eq!(seen.len(), 1, "an exec must not be repeated");
        let s = &seen[0];
        assert_eq!(s.target, "/v1/machines/m1/exec");
        assert!(s.header("idempotency-key").is_some());
        let body: Value = serde_json::from_str(&s.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"cmd": "bash /tmp/x.sh", "stdin": "pje_secret\n", "timeoutSeconds": 600})
        );
    }

    #[test]
    fn exec_requests_are_validated_before_sending() {
        let k = key();
        let c = Instabox::with_base("http://127.0.0.1:9", k).unwrap();
        let both = ExecReq {
            cmd: Some("x".into()),
            argv: Some(vec![]),
            ..ExecReq::default()
        };
        assert!(matches!(c.exec("m", &both), Err(InstaError::Local(_))));
        assert!(matches!(
            c.exec("m", &ExecReq::default()),
            Err(InstaError::Local(_))
        ));
        assert!(matches!(
            c.exec("m", &ExecReq::shell("x", 0)),
            Err(InstaError::Local(_))
        ));
        assert!(matches!(
            c.exec("m", &ExecReq::shell("x", 601)),
            Err(InstaError::Local(_))
        ));
        let big = ExecReq::shell("x", 5).with_stdin("a".repeat(STDIN_MAX + 1));
        assert!(matches!(c.exec("m", &big), Err(InstaError::Local(_))));
    }

    #[test]
    fn exec_answers_deserialize() {
        let out: ExecOut = serde_json::from_str(
            r#"{"stdout":"hi","stderr":"","exitCode":3,"timedOut":false,"truncated":true}"#,
        )
        .unwrap();
        assert_eq!((out.exit_code, out.truncated, out.ok()), (3, true, false));
        assert!(ExecOut::default().ok());
        assert!(
            !ExecOut {
                timed_out: true,
                ..ExecOut::default()
            }
            .ok()
        );
    }

    #[test]
    fn a_file_upload_is_a_raw_put_with_path_and_mode() {
        let stub = serve(vec![(200, "{}")]);
        client(&stub)
            .put_file("m1", "/tmp/setup.sh", "0700", b"echo hi\n".to_vec())
            .unwrap();
        let s = &stub.finish()[0];
        assert_eq!(s.method, "PUT");
        assert_eq!(
            s.target,
            "/v1/machines/m1/files?path=%2Ftmp%2Fsetup.sh&mode=0700&parents=true"
        );
        assert_eq!(s.body, "echo hi\n");
        assert!(s.header("idempotency-key").is_some());
    }

    #[test]
    fn transport_errors_never_contain_the_key() {
        let c = Instabox::with_base("http://127.0.0.1:1", key())
            .unwrap()
            .without_pauses();
        let e = c.me().unwrap_err();
        assert!(matches!(e, InstaError::Transport(_)));
        assert!(!e.to_string().contains(KEY), "{e}");
    }

    #[test]
    fn plain_http_is_refused_for_a_remote_instabox_url() {
        assert!(Instabox::with_base("http://example.com", key()).is_err());
        assert!(Instabox::with_base("https://api.instabox.sh/", key()).is_ok());
    }

    #[test]
    fn allowed_sizes_read_in_any_shape() {
        assert_eq!(
            describe_spec(&serde_json::json!({"vcpus":2,"memMiB":2048})),
            "2 vcpu, 2048 MiB"
        );
        assert_eq!(describe_spec(&serde_json::json!("small")), "small");
        assert_eq!(describe_spec(&serde_json::json!({"x":1})), r#"{"x":1}"#);
        let me: Me = serde_json::from_str(
            r#"{"userId":59027059,"login":"zed","email":"z@z.z","allowedSpecs":[{"vcpus":1,"memMiB":1024}],"plan":"free"}"#,
        )
        .unwrap();
        assert_eq!((me.login.as_str(), me.allowed_specs.len()), ("zed", 1));
    }
}
