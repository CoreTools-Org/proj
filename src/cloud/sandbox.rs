// `proj sandbox`: run a proj project in an instabox box, with the instabox key kept on this machine

use super::{
    Account, DEFAULT_URL,
    api::{ApiError, MachineRow, ProjectSummary},
    dialer::{CloudDialer, PinSlot, Pins, account_tag, check_id},
    instabox::{
        self, ApiKey, CreateMachine, ExecOut, ExecReq, InstaError, Instabox, KeySource, Machine,
        Me, Pick,
    },
    require_account, secret,
    uplink::{self, RunningHost},
};
use crate::{
    cli::{EXIT_AUTH, EXIT_ENV, EXIT_FAIL, EXIT_NO_MATCH, EXIT_OK, EXIT_USAGE},
    config::{self, Dirs},
    crypto::{
        approvals::parse_ceiling,
        trust::{EXPORT_PREFIX, Identity, PeerKey, PublicKeys},
    },
    ctl::{self, CtlReq},
    links,
    net::conn::{CloseReason, Dial, Dialer, In},
    output::{
        Mark, Out, pretty,
        sandbox::{self as view, BoxRow, KeyStatus},
    },
    proto::{
        Bye, Bytes, Hello, Msg, Name, PROTO,
        hs::{Ceiling, HsHello, PairStep, Role},
    },
    update::parse_version,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap},
    env,
    io::{self, BufRead, Write},
    time::{Duration, Instant},
};

pub const SERVICE: &str = "proj-join.service";
const UNIT_PATH: &str = "/etc/systemd/system/proj-join.service";
const META_PROJ: &str = "proj";
const META_PROJECT: &str = "proj_project";
// a relay project gets a new id every session, so a box is tied to its project by owner and name
const META_PROJECT_KEY: &str = "proj_project_key";
const META_SERVER: &str = "proj_server";
const META_VERSION: &str = "proj_version";
const META_MACHINE: &str = "proj_machine";
const MACHINES_BEGIN: &str = "proj-machines-begin";
const MACHINES_END: &str = "proj-machines-end";
// the box registers scoped to its project and edits it; the server caps this at the caller's own role
const BOX_ROLE: &str = "editor";
// how long the creating machine waits for the host to take its vouch
const VOUCH_WAIT: Duration = Duration::from_secs(30);
const OP_LIMIT: Duration = Duration::from_secs(300);
const SETUP_TIMEOUT: u32 = 600;
const MOUNT_WAIT_SECS: u32 = 90;
const BOX_NAME_MAX: usize = 48;
const TAIL_LINES: usize = 30;
const HEREDOC_END: &str = "PROJ_UNIT_EOF";
const PROBE_CMD: &str = r#"printf '%s\n%s\n' "$(id -un)" "$HOME""#;
// a box whose setup failed before the unit was written has nothing to stop
const STOP_CMD: &str = r#"S=; [ "$(id -u)" = 0 ] || S=sudo; if $S systemctl cat proj-join.service >/dev/null 2>&1; then $S systemctl stop proj-join.service; fi"#;

// why a sandbox command failed, with the exit code the cli reports for it
#[derive(Debug)]
pub enum Fail {
    Usage(String),
    Env(String),
    Auth(String),
    NoMatch(String),
    Failed(String),
    // the same, with the `--json` error code and whether to try again
    Tagged(Box<Fail>, String, bool),
}

impl Fail {
    fn tagged(self, code: &str, retryable: bool) -> Self {
        Fail::Tagged(Box::new(self), code.to_owned(), retryable)
    }

    pub fn tag(&self) -> Option<(&str, bool)> {
        match self {
            Fail::Tagged(_, code, retryable) => Some((code, *retryable)),
            _ => None,
        }
    }

    pub fn code(&self) -> u8 {
        match self {
            Fail::Tagged(f, ..) => f.code(),
            Fail::Usage(_) => EXIT_USAGE,
            Fail::Env(_) => EXIT_ENV,
            Fail::Auth(_) => EXIT_AUTH,
            Fail::NoMatch(_) => EXIT_NO_MATCH,
            Fail::Failed(_) => EXIT_FAIL,
        }
    }

    // the same failure, and so the same exit code, with more to say
    fn with_note(self, more: &str) -> Self {
        let add = |m: String| format!("{m}\n{more}");
        match self {
            Fail::Usage(m) => Fail::Usage(add(m)),
            Fail::Env(m) => Fail::Env(add(m)),
            Fail::Auth(m) => Fail::Auth(add(m)),
            Fail::NoMatch(m) => Fail::NoMatch(add(m)),
            Fail::Failed(m) => Fail::Failed(add(m)),
            Fail::Tagged(f, code, retryable) => {
                Fail::Tagged(Box::new(f.with_note(more)), code, retryable)
            }
        }
    }

    pub fn into_msg(self) -> String {
        match self {
            Fail::Usage(m) | Fail::Env(m) | Fail::Auth(m) | Fail::NoMatch(m) | Fail::Failed(m) => m,
            Fail::Tagged(f, ..) => f.into_msg(),
        }
    }
}

impl From<InstaError> for Fail {
    fn from(e: InstaError) -> Self {
        let m = e.to_string();
        let tag = match &e {
            InstaError::Api(a) => Some((a.code.clone(), matches!(a.status, 408 | 429 | 500..=599))),
            InstaError::Transport(_) => Some(("network".to_owned(), true)),
            InstaError::Timeout(_) => Some(("timeout".to_owned(), true)),
            _ => None,
        };
        let fail = if e.is_auth() {
            Fail::Auth(m)
        } else if e.is_not_found() {
            // left untagged: callers match on it
            return Fail::NoMatch(m);
        } else if matches!(e, InstaError::Transport(_)) {
            Fail::Env(m)
        } else {
            Fail::Failed(m)
        };
        match tag {
            Some((code, retryable)) => fail.tagged(&code, retryable),
            None => fail,
        }
    }
}

impl From<ApiError> for Fail {
    fn from(e: ApiError) -> Self {
        let m = e.to_string();
        let (code, retryable) = e.tag();
        match e {
            ApiError::NotSignedIn | ApiError::Transport(_) => Fail::Env(m),
            ApiError::PlanRequired { .. } => Fail::Auth(m),
            // left untagged: callers match on it, and the exit code already says not_found
            ApiError::NotFound(_) => return Fail::NoMatch(m),
            _ => Fail::Failed(m),
        }
        .tagged(&code, retryable)
    }
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Failed(e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Delete,
    Pause,
    Keep,
}

// an empty answer keeps the box, the safe choice
pub fn parse_choice(s: &str) -> Option<Choice> {
    match s.trim().to_ascii_lowercase().as_str() {
        "" | "k" | "keep" => Some(Choice::Keep),
        "d" | "delete" => Some(Choice::Delete),
        "p" | "pause" | "suspend" => Some(Choice::Pause),
        _ => None,
    }
}

fn read_line() -> io::Result<Option<String>> {
    let mut line = String::new();
    Ok((io::stdin().lock().read_line(&mut line)? > 0).then_some(line))
}

fn ask_choice(out: &Out, name: &str) -> io::Result<Choice> {
    for _ in 0..3 {
        out.block(&view::choice_prompt(out, name));
        io::stdout().flush()?;
        let Some(line) = read_line()? else {
            return Ok(Choice::Keep);
        };
        if let Some(c) = parse_choice(&line) {
            return Ok(c);
        }
        out.warn("answer d, p or k");
    }
    Ok(Choice::Keep)
}

fn confirm_name(out: &Out, name: &str) -> io::Result<bool> {
    out.block(&view::confirm_prompt(out, name));
    io::stdout().flush()?;
    Ok(read_line()?.is_some_and(|l| l.trim() == name))
}

// single-quoted for a posix shell
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// quoted for a systemd unit; `exec` also doubles `$`, which ExecStart expands from the environment
fn unit_quote(s: &str, exec: bool) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            '$' if exec => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn exec_word(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._:@+=,-".contains(c));
    if plain {
        s.to_owned()
    } else {
        unit_quote(s, true)
    }
}

pub fn valid_box_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= BOX_NAME_MAX
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "'{name}' is not a usable box name: lowercase letters, digits and '-', at most {BOX_NAME_MAX} characters"
        ))
    }
}

pub fn default_box_name(project: &str) -> String {
    let mut slug = String::new();
    for c in project.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let room = BOX_NAME_MAX - "proj-".len();
    let slug: String = slug.chars().take(room).collect();
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "proj".to_owned()
    } else {
        format!("proj-{slug}")
    }
}

// a project name as one directory name
fn dir_name(project: &str) -> String {
    let s: String = project
        .chars()
        .map(|c| {
            if c.is_control() || c == '/' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim();
    if s.is_empty() {
        "project".to_owned()
    } else if s.starts_with(['.', '-']) {
        format!("_{s}")
    } else {
        s.to_owned()
    }
}

// the mount point inside the box: an absolute path as is, `~` and relative paths under home, default `<home>/<project>`
pub fn resolve_mount(flag: Option<&str>, home: &str, project: &str) -> String {
    let home = home.trim_end_matches('/');
    let raw = match flag.map(str::trim).filter(|f| !f.is_empty()) {
        None => return format!("{home}/{}", dir_name(project)),
        Some(f) => f,
    };
    let full = if raw == "~" {
        home.to_owned()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("{home}/{raw}")
    };
    let trimmed = full.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// the box user and home from PROBE_CMD
pub fn parse_probe(stdout: &str) -> Result<(String, String), String> {
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());
    match (lines.next(), lines.next()) {
        (Some(user), Some(home)) if home.starts_with('/') => Ok((user.to_owned(), home.to_owned())),
        _ => Err("the box did not report its user and home directory".to_owned()),
    }
}

fn host_of(url: &str) -> &str {
    url.split("://").nth(1).unwrap_or(url).trim_end_matches('/')
}

// the stable name of a project: owner and name, which outlive a relay session's id
pub fn project_key(project: &ProjectSummary) -> String {
    if project.owner_email.is_empty() {
        project.name.clone()
    } else {
        format!("{}/{}", project.owner_email, project.name)
    }
}

// what marks a box as made by proj and ties it to a project
pub fn box_metadata(project: &ProjectSummary, server_url: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (META_PROJ.to_owned(), "1".to_owned()),
        (META_PROJECT.to_owned(), project.id.clone()),
        (META_PROJECT_KEY.to_owned(), project_key(project)),
        (META_SERVER.to_owned(), host_of(server_url).to_owned()),
    ])
}

// whether a proj box serves this project, by id or, across relay sessions, by owner and name
pub fn serves(m: &Machine, project_id: &str, key: &str) -> bool {
    m.meta(META_PROJ) == Some("1")
        && (m.meta(META_PROJECT) == Some(project_id) || m.meta(META_PROJECT_KEY) == Some(key))
}

// the relay host key the box pins before it signs in, so it joins with no code to compare
pub struct HostPin<'a> {
    pub account: &'a str,
    pub machine: &'a str,
    // the host's proj-pub3: line, as this machine verified it
    pub key: &'a str,
}

// everything the setup scripts and the unit file are rendered from
pub struct Setup<'a> {
    pub box_name: &'a str,
    pub version: &'a str,
    pub server: &'a str,
    pub project_spec: &'a str,
    pub user: &'a str,
    pub home: &'a str,
    pub mount: &'a str,
    pub cd: bool,
    // relay projects only; proj cloud hosts are pinned per project on first connect
    pub host_pin: Option<HostPin<'a>>,
    // the key id of the machine creating the box: exec from it runs without a prompt
    pub creator: &'a str,
}

impl Setup<'_> {
    pub fn bin(&self) -> String {
        format!("{}/.local/bin/proj", self.home.trim_end_matches('/'))
    }

    pub fn validate(&self) -> Result<(), String> {
        valid_box_name(self.box_name)?;
        let plain = |what: &str, v: &str| {
            if v.is_empty() || v.chars().any(char::is_control) {
                Err(format!("the {what} is empty or has control characters"))
            } else {
                Ok(())
            }
        };
        plain("mount path", self.mount)?;
        plain("home directory", self.home)?;
        plain("project", self.project_spec)?;
        plain("server url", self.server)?;
        if !self.mount.starts_with('/') || !self.home.starts_with('/') {
            return Err("the mount path and home directory must be absolute".into());
        }
        let user_ok = !self.user.is_empty()
            && self
                .user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !user_ok {
            return Err(format!("'{}' is not a usable user name", self.user));
        }
        let version_ok = !self.version.is_empty()
            && self
                .version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c));
        if !version_ok {
            return Err(format!("'{}' is not a usable proj version", self.version));
        }
        if PeerKey::from_b64(self.creator).is_none() {
            return Err("the creating machine's key id is not usable".into());
        }
        if let Some(pin) = &self.host_pin {
            let account_ok = !pin.account.is_empty()
                && pin.account.len() <= 64
                && pin
                    .account
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !account_ok || check_id(pin.machine).is_err() {
                return Err("the relay host account or machine id is not usable".into());
            }
            if PublicKeys::from_export(pin.key).is_none() {
                return Err("the relay host key is not a proj-pub3: key".into());
            }
        }
        Ok(())
    }

    // restart on failure, but not on the exit codes that a retry cannot fix: usage, auth and a vanished project.
    // the environment code also covers a network that is not up yet, so it is retried, slowly
    pub fn unit(&self) -> String {
        let prevent = [EXIT_USAGE, EXIT_AUTH, EXIT_NO_MATCH]
            .map(|c| c.to_string())
            .join(" ");
        let lines = [
            "[Unit]".to_owned(),
            format!("Description=proj join for sandbox box {}", self.box_name),
            "After=network-online.target".to_owned(),
            "Wants=network-online.target".to_owned(),
            String::new(),
            "[Service]".to_owned(),
            format!("User={}", self.user),
            format!(
                "Environment={}",
                unit_quote(&format!("HOME={}", self.home), false)
            ),
            format!(
                "ExecStart={} join --cloud {} --no-tui {}",
                exec_word(&self.bin()),
                exec_word(self.project_spec),
                exec_word(self.mount)
            ),
            format!(
                "ExecStopPost=-/usr/bin/fusermount3 -uz {}",
                exec_word(self.mount)
            ),
            "Restart=on-failure".to_owned(),
            "RestartSec=15".to_owned(),
            format!("RestartPreventExitStatus={prevent}"),
            "TimeoutStopSec=30".to_owned(),
            String::new(),
            "[Install]".to_owned(),
            "WantedBy=multi-user.target".to_owned(),
        ];
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }

    // first phase: install, pin the relay host, sign in, print this box's key so it can be approved before it joins,
    // and let the creator run commands in the box without a prompt;
    // the enrollment key arrives on the script's stdin, which is parked on fd 3 so no earlier command can read it
    pub fn script(&self) -> String {
        let mut s: Vec<String> = vec![
            "#!/usr/bin/env bash".into(),
            "set -euo pipefail".into(),
            "exec 3<&0 0</dev/null".into(),
            "SUDO=".into(),
            r#"[ "$(id -u)" = 0 ] || SUDO=sudo"#.into(),
            format!("PROJ={}", sh_quote(&self.bin())),
            format!("MOUNT={}", sh_quote(self.mount)),
            format!("$SUDO systemctl stop {SERVICE} 2>/dev/null || true"),
            r#"$SUDO fusermount3 -uz "$MOUNT" 2>/dev/null || true"#.into(),
            "if ! command -v fusermount3 >/dev/null 2>&1; then".into(),
            "  $SUDO apt-get update -qq".into(),
            "  $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq fuse3".into(),
            "fi".into(),
            "[ -e /dev/fuse ] || $SUDO modprobe fuse".into(),
            format!(
                r#"if [ "$("$PROJ" --version 2>/dev/null || true)" != {} ]; then"#,
                sh_quote(&format!("proj {}", self.version))
            ),
            format!(
                "  curl -fsSL {} | PROJ_VERSION={} sh",
                sh_quote(&format!("{}/install.sh", self.server)),
                sh_quote(self.version)
            ),
            "fi".into(),
            r#"[ -x "$PROJ" ] || { echo "proj is not at $PROJ after the install" >&2; exit 1; }"#
                .into(),
        ];
        if self.server != DEFAULT_URL {
            s.push(format!(
                r#""$PROJ" config set server {}"#,
                sh_quote(self.server)
            ));
        }
        if let Some(pin) = &self.host_pin {
            s.push(format!(
                r#""$PROJ" trust pin-host {} {} {}"#,
                sh_quote(pin.account),
                sh_quote(pin.machine),
                sh_quote(pin.key)
            ));
        }
        s.push(format!(
            r#""$PROJ" login --enroll-stdin --name {} <&3"#,
            sh_quote(self.box_name)
        ));
        s.push("exec 3<&-".into());
        s.push(format!("echo {MACHINES_BEGIN}"));
        s.push(r#""$PROJ" machines --json || true"#.into());
        s.push(format!("echo {MACHINES_END}"));
        s.push(r#""$PROJ" key show --export"#.into());
        s.push(format!(
            r#""$PROJ" exec policy init --sandbox --creator {}"#,
            sh_quote(self.creator)
        ));
        let mut text = s.join("\n");
        text.push('\n');
        text
    }

    // second phase, once the box is approved: install the unit, start it and wait for the mount
    pub fn start_script(&self) -> String {
        let mut s: Vec<String> = vec![
            "#!/usr/bin/env bash".into(),
            "set -euo pipefail".into(),
            "SUDO=".into(),
            r#"[ "$(id -u)" = 0 ] || SUDO=sudo"#.into(),
            format!("MOUNT={}", sh_quote(self.mount)),
        ];
        s.push(r#"mkdir -p "$MOUNT""#.into());
        s.push(format!(
            "$SUDO tee {UNIT_PATH} >/dev/null <<'{HEREDOC_END}'"
        ));
        s.push(self.unit().trim_end().to_owned());
        s.push(HEREDOC_END.into());
        s.push("$SUDO systemctl daemon-reload".into());
        s.push(format!("$SUDO systemctl enable --now {SERVICE}"));
        if self.cd {
            let line = format!("cd {} 2>/dev/null || true", sh_quote(self.mount));
            let home = self.home.trim_end_matches('/');
            s.push(format!(
                "for rc in {} {}; do",
                sh_quote(&format!("{home}/.bashrc")),
                sh_quote(&format!("{home}/.profile"))
            ));
            s.push(format!(
                r#"  grep -qxF {l} "$rc" 2>/dev/null || printf '%s\n' {l} >> "$rc""#,
                l = sh_quote(&line)
            ));
            s.push("done".into());
        }
        s.push("i=0".into());
        s.push(format!(r#"while [ "$i" -lt {MOUNT_WAIT_SECS} ]; do"#));
        s.push(
            r#"  if mountpoint -q "$MOUNT"; then echo "proj: mounted $MOUNT"; exit 0; fi"#.into(),
        );
        s.push(format!(
            "  if ! $SUDO systemctl is-active --quiet {SERVICE}; then break; fi"
        ));
        s.push("  i=$((i + 1))".into());
        s.push("  sleep 1".into());
        s.push("done".into());
        s.push(r#"echo "proj: $MOUNT is not mounted; the service log follows" >&2"#.into());
        s.push(format!(
            "$SUDO journalctl -u {SERVICE} -n 40 --no-pager >&2 || true"
        ));
        s.push("exit 1".into());
        let mut text = s.join("\n");
        text.push('\n');
        text
    }
}

// the box's own key, which `"$PROJ" key show --export` printed last in the first phase
pub fn parse_export(stdout: &str) -> Option<PublicKeys> {
    stdout
        .lines()
        .map(str::trim)
        .rfind(|l| l.starts_with(EXPORT_PREFIX))
        .and_then(PublicKeys::from_export)
}

// the id the box registered under, from the machine list the first phase printed
fn parse_machine_id(stdout: &str) -> Option<String> {
    let (_, rest) = stdout.split_once(MACHINES_BEGIN)?;
    let (list, _) = rest.split_once(MACHINES_END)?;
    let list: Vec<serde_json::Value> = serde_json::from_str(list.trim()).ok()?;
    list.iter()
        .find(|m| m.get("current").and_then(serde_json::Value::as_bool) == Some(true))
        .and_then(|m| m.get("id")?.as_str())
        .map(str::to_owned)
}

fn string_metadata(m: &Machine) -> BTreeMap<String, String> {
    m.metadata
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
        .collect()
}

// sets or clears one label; the box works without it, so a failure is only reported
fn record(out: &Out, ib: &Instabox, box_id: &str, key: &str, value: Option<&str>) {
    let done = ib.machine(box_id).and_then(|m| {
        let mut meta = string_metadata(&m);
        match value {
            Some(v) => meta.insert(key.to_owned(), v.to_owned()),
            None => meta.remove(key),
        };
        ib.set_metadata(&m.id, &meta).map(drop)
    });
    if let Err(e) = done {
        out.warn(&format!("could not record {key} on the box: {e}"));
    }
}

// the last lines of what a failed command printed, without any secret it might have echoed
pub fn tail_of(out: &ExecOut, secrets: &[&str]) -> String {
    let mut text = format!("{}\n{}", out.stdout, out.stderr);
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(s, "[hidden]");
    }
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

fn exec_failure(what: &str, out: &ExecOut, secrets: &[&str]) -> String {
    let why = if out.timed_out {
        "timed out".to_owned()
    } else {
        format!("exit code {}", out.exit_code)
    };
    let tail = tail_of(out, secrets);
    if tail.is_empty() {
        format!("{what} failed ({why})")
    } else {
        format!("{what} failed ({why}); its last output:\n{tail}")
    }
}

fn connect(dirs: &Dirs) -> Result<Instabox, Fail> {
    let (key, _) = instabox::load_key(dirs)
        .map_err(Fail::Usage)?
        .ok_or_else(|| {
            Fail::Env(
                "no instabox key; run `proj sandbox key set` (or set INSTABOX_API_KEY)".to_owned(),
            )
        })?;
    Instabox::new(key).map_err(Fail::Usage)
}

fn read_key_input() -> Result<String, Fail> {
    let raw = match secret::read_secret("instabox API key (input is hidden): ") {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
            return Err(Fail::Failed("cancelled".into()));
        }
        Err(e) => {
            eprintln!("proj: cannot hide the input ({e}); what you type is visible");
            eprint!("instabox API key: ");
            io::stderr().flush().ok();
            read_line()?.unwrap_or_default()
        }
    };
    if raw.trim().is_empty() {
        return Err(Fail::Usage("no key given".into()));
    }
    Ok(raw)
}

pub fn key_set(out: &Out, dirs: &Dirs) -> Result<u8, Fail> {
    let key = ApiKey::parse(&read_key_input()?).map_err(Fail::Usage)?;
    let ib = Instabox::new(key.clone()).map_err(Fail::Usage)?;
    let me = match out.working("checking the key", || ib.me()) {
        Ok(me) => Some(me),
        Err(e) if e.is_auth() => {
            return Err(Fail::Auth(format!("{e}; the key was not saved")));
        }
        Err(e) => {
            out.warn(&format!("could not check the key ({e}); saving it anyway"));
            None
        }
    };
    instabox::save_key(dirs, &key)
        .map_err(|e| Fail::Failed(format!("cannot store the key: {e}")))?;
    let login = me.map(|me| me.login);
    let text = match &login {
        Some(login) => format!("saved the instabox key for {login}"),
        None => "saved the instabox key".to_owned(),
    };
    out.block(&view::line(out, Mark::Ok, &text));
    let overridden = env::var(instabox::KEY_ENV).is_ok_and(|v| !v.trim().is_empty());
    if overridden {
        out.note("INSTABOX_API_KEY is set and overrides the stored key");
    }
    if out.json() {
        print_object(
            out,
            json!({"key": "saved", "login": login, "env_override": overridden}),
        );
    }
    Ok(EXIT_OK)
}

pub fn key_rm(out: &Out, dirs: &Dirs) -> Result<u8, Fail> {
    let had = instabox::remove_key(dirs)
        .map_err(|e| Fail::Failed(format!("cannot remove the key: {e}")))?;
    let text = if had {
        "removed the stored instabox key"
    } else {
        "no instabox key was stored"
    };
    out.block(&view::line(out, Mark::Ok, text));
    let overridden = env::var(instabox::KEY_ENV).is_ok_and(|v| !v.trim().is_empty());
    if overridden {
        out.note("INSTABOX_API_KEY is still set in the environment");
    }
    if out.json() {
        let key = if had { "removed" } else { "none" };
        print_object(out, json!({"key": key, "env_override": overridden}));
    }
    Ok(EXIT_OK)
}

pub fn key_status(out: &Out, dirs: &Dirs) -> Result<u8, Fail> {
    let Some((key, source)) = instabox::load_key(dirs).map_err(Fail::Usage)? else {
        out.block(&view::line_with_hint(
            out,
            Mark::Info,
            "no instabox key is set",
            "run `proj sandbox key set`",
        ));
        return Ok(EXIT_NO_MATCH);
    };
    let from = match source {
        KeySource::Env => instabox::KEY_ENV.to_owned(),
        KeySource::File => instabox::key_path(dirs).display().to_string(),
    };
    let ib = Instabox::new(key).map_err(Fail::Usage)?;
    let me = out.working("checking the key", || ib.me())?;
    out.block(&view::key_status(
        out,
        &KeyStatus {
            source: from,
            login: me.login,
            email: me.email,
            sizes: me
                .allowed_specs
                .iter()
                .map(instabox::describe_spec)
                .collect(),
        },
    ));
    Ok(EXIT_OK)
}

// what a new box may start from and at which sizes on this key's plan
pub fn options(out: &Out, dirs: &Dirs) -> Result<u8, Fail> {
    let ib = connect(dirs)?;
    let (me, templates, snapshots) = out.working("reading what the plan allows", || {
        Ok::<_, InstaError>((ib.me()?, ib.templates()?, ib.snapshots()?))
    })?;
    out.block(&view::options(
        out,
        &instabox::options(&me, &templates, &snapshots),
    ));
    Ok(EXIT_OK)
}

fn resolve_project(
    dirs: &Dirs,
    acct: &Account,
    spec: Option<&str>,
) -> Result<ProjectSummary, Fail> {
    let wanted = match spec {
        Some(s) => s.to_owned(),
        None => {
            let cwd = env::current_dir()
                .map_err(|e| Fail::Failed(format!("cannot read the current directory: {e}")))?;
            let link = links::nearest(dirs, &cwd)
                .map_err(|e| Fail::Failed(format!("cannot read the links: {e}")))?
                .ok_or_else(|| {
                    Fail::Usage(
                        "pass a PROJECT, or run this in a directory linked to a cloud project (see `proj link`)"
                            .to_owned(),
                    )
                })?;
            if link.url != acct.url {
                return Err(Fail::Usage(format!(
                    "{} is linked to a project on {}, but this machine is signed in to {}",
                    link.path.display(),
                    link.url,
                    acct.url
                )));
            }
            link.project_id
        }
    };
    Ok(acct.api().resolve_project(&wanted)?)
}

fn enroll_fail(e: ApiError) -> Fail {
    match &e {
        ApiError::Status {
            status: 429, code, ..
        } => Fail::Failed(
            "too many enrollment keys are live; wait for one to expire (30 minutes) or for its machine to disconnect"
                .to_owned(),
        )
        .tagged(code, true),
        ApiError::Status { status: 403, .. } => {
            Fail::Auth("your proj plan cannot use cloud; see `proj whoami`".to_owned())
        }
        _ => Fail::from(e),
    }
}

pub struct UpArgs {
    pub project: Option<String>,
    pub name: Option<String>,
    pub mount: Option<String>,
    pub cd: bool,
    pub vcpus: Option<u32>,
    pub mem_mib: Option<u32>,
    // a built-in template, `TEMPLATE` or `TEMPLATE@VERSION`
    pub template: Option<String>,
    // a personal snapshot, by id or name
    pub snapshot: Option<String>,
    pub auto_suspend: Option<u64>,
    pub max_run: Option<u64>,
}

// what a new box is made from and the size it is sent with, both checked against the plan
struct Launch {
    pick: Pick,
    size: Option<(u32, u32)>,
}

// the box a run sets up: one that exists, or one to create
enum Target {
    Reuse(Machine),
    Create(Launch),
}

fn plan_start(out: &Out, ib: &Instabox, me: &Me, a: &UpArgs) -> Result<Launch, Fail> {
    let pick = if let Some(t) = &a.template {
        let all = out.working("reading the templates", || ib.templates())?;
        instabox::resolve_template(t, me.tier(), &all).map_err(Fail::Usage)?
    } else if let Some(s) = &a.snapshot {
        let all = out.working("reading the snapshots", || ib.snapshots())?;
        instabox::resolve_snapshot(s, &all).map_err(Fail::Usage)?
    } else {
        Pick::builtin()
    };
    let size = instabox::resolve_size(a.vcpus, a.mem_mib, &me.sizes(), pick.fixed_size)
        .map_err(Fail::Usage)?;
    Ok(Launch { pick, size })
}

// a box that exists keeps what it was made from
fn refuse_start_flags(m: &Machine, a: &UpArgs) -> Result<(), Fail> {
    if a.template.is_none() && a.snapshot.is_none() {
        return Ok(());
    }
    Err(Fail::Usage(format!(
        "a box named '{0}' already exists, so --template and --snapshot cannot change what it is made from; pick another --name or remove it with `proj sandbox rm {0}`",
        m.name
    )))
}

// a box with this name already exists: it must be ours and for the same project
fn check_reusable(m: &Machine, project: &ProjectSummary) -> Result<(), Fail> {
    if m.meta(META_PROJ) != Some("1") {
        return Err(Fail::Usage(format!(
            "a box named '{}' exists and was not made by proj; pick another --name",
            m.name
        )));
    }
    let unmarked = m.meta(META_PROJECT).is_none() && m.meta(META_PROJECT_KEY).is_none();
    if unmarked || serves(m, &project.id, &project_key(project)) {
        Ok(())
    } else {
        Err(Fail::Usage(format!(
            "box '{}' belongs to another project; pick another --name or remove it with `proj sandbox rm {}`",
            m.name, m.name
        )))
    }
}

// a reused box keeps its other labels and takes this project's current id
fn retag(
    ib: &Instabox,
    m: &Machine,
    server_url: &str,
    project: &ProjectSummary,
) -> Result<(), Fail> {
    let mut meta = string_metadata(m);
    let want = box_metadata(project, server_url);
    if want.iter().all(|(k, v)| meta.get(k) == Some(v)) {
        return Ok(());
    }
    meta.extend(want);
    ib.set_metadata(&m.id, &meta)?;
    Ok(())
}

fn quota_failure(ib: &Instabox, e: InstaError) -> Fail {
    if !e.is_quota() {
        return e.into();
    }
    let existing = ib.machines(&[]).unwrap_or_default();
    if existing.is_empty() {
        return e.into();
    }
    let names: Vec<String> = existing
        .iter()
        .map(|m| format!("{} ({})", m.name, m.state))
        .collect();
    Fail::Failed(format!(
        "{e}\na box already exists on your instabox account: {}\nreuse it with `proj sandbox up --name NAME` if proj made it, or delete it with `proj sandbox rm NAME`",
        names.join(", ")
    ))
}

fn create_request(
    name: &str,
    metadata: BTreeMap<String, String>,
    a: &UpArgs,
    l: &Launch,
) -> CreateMachine {
    CreateMachine {
        name: name.to_owned(),
        template_id: l.pick.template_id.clone(),
        snapshot_id: l.pick.snapshot_id.clone(),
        org_id: l.pick.org_id.clone(),
        metadata,
        vcpus: l.size.map(|(vcpus, _)| vcpus),
        mem_mib: l.size.map(|(_, mem_mib)| mem_mib),
        auto_suspend_after_seconds: a.auto_suspend,
        max_run_minutes: a.max_run,
    }
}

fn create_box(
    out: &Out,
    ib: &Instabox,
    name: &str,
    acct: &Account,
    project: &ProjectSummary,
    a: &UpArgs,
    l: &Launch,
) -> Result<Machine, Fail> {
    let req = create_request(name, box_metadata(project, &acct.url), a, l);
    let op = out
        .working("creating the box", || ib.create_machine(&req))
        .map_err(|e| quota_failure(ib, e))?;
    // said before the wait, so an interrupted run has already named the box
    out.note(&format!(
        "box '{name}' now exists; if this stops early, `proj sandbox up --name {name}` finishes it and `proj sandbox rm {name}` removes it"
    ));
    let started = || -> Result<Machine, Fail> {
        let done = out.working("waiting for the box to start", || {
            ib.wait_operation(op, OP_LIMIT)
        })?;
        let id = done.machine_id.unwrap_or_else(|| name.to_owned());
        Ok(ib.wait_settled(&id, OP_LIMIT)?)
    };
    started().map_err(|e| {
        e.with_note(&format!(
            "box '{name}' exists; remove it with `proj sandbox rm {name}`"
        ))
    })
}

// a box between states is waited for, and a suspended one is resumed before setup runs in it
fn revive(out: &Out, ib: &Instabox, mut m: Machine) -> Result<Machine, Fail> {
    if m.settling() {
        m = out.working("waiting for the box to settle", || {
            ib.wait_settled(&m.id, OP_LIMIT)
        })?;
    }
    if !m.suspended() {
        return Ok(m);
    }
    let op = out.working("resuming the box", || ib.resume_machine(&m.id))?;
    out.working("waiting for the box to resume", || {
        ib.wait_operation(op, OP_LIMIT)
    })?;
    Ok(ib.machine(&m.id)?)
}

fn scratch_script_path() -> String {
    let mut b = [0u8; 6];
    let tag = getrandom::fill(&mut b)
        .map(|()| crate::crypto::trust::hex(&b))
        .unwrap_or_else(|_| "setup".to_owned());
    format!("/tmp/proj-setup-{tag}.sh")
}

fn run_script(
    ib: &Instabox,
    box_id: &str,
    script: String,
    stdin: Option<String>,
) -> Result<ExecOut, String> {
    let path = scratch_script_path();
    ib.put_file(box_id, &path, "0700", script.into_bytes())
        .map_err(|e| format!("cannot upload the setup script: {e}"))?;
    let q = sh_quote(&path);
    let mut req = ExecReq::shell(
        format!("bash {q}; rc=$?; rm -f {q}; exit $rc"),
        SETUP_TIMEOUT,
    );
    if let Some(i) = stdin {
        req = req.with_stdin(i);
    }
    ib.exec(box_id, &req)
        .map_err(|e| format!("the setup did not complete: {e}"))
}

// whom the box must be approved by before it joins a relay project
pub struct RelayPlan {
    pub account: String,
    pub machine: String,
    pub host_key: PublicKeys,
    // this machine hosts the project: the box is approved over the control socket, else vouched for
    pub creator_is_host: bool,
}

// uploads and runs both phases in the box, approving it in between; the error text is ready to print
fn provision(
    out: &Out,
    ib: &Instabox,
    box_id: &str,
    setup: &Setup<'_>,
    token: &str,
    approve: &dyn Fn(&PublicKeys) -> Result<(), String>,
) -> Result<(), String> {
    setup.validate()?;
    let res = out.working("installing proj and signing the box in", || {
        run_script(ib, box_id, setup.script(), Some(format!("{token}\n")))
    })?;
    if !res.ok() {
        return Err(exec_failure("the setup", &res, &[token]));
    }
    record(
        out,
        ib,
        box_id,
        META_MACHINE,
        parse_machine_id(&res.stdout).as_deref(),
    );
    let key = parse_export(&res.stdout)
        .ok_or_else(|| "the box did not print its proj-pub3: key after signing in".to_owned())?;
    out.working("approving the box on the host", || approve(&key))?;
    let res = out.working("mounting the project in the box", || {
        run_script(ib, box_id, setup.start_script(), None)
    })?;
    if res.ok() {
        record(out, ib, box_id, META_VERSION, Some(setup.version));
        Ok(())
    } else {
        Err(exec_failure("the setup", &res, &[token]))
    }
}

fn user_id(acct: &Account) -> Result<String, Fail> {
    if !acct.user_id.is_empty() {
        return Ok(acct.user_id.clone());
    }
    let me = acct.api().me()?;
    if me.user.id.is_empty() {
        return Err(Fail::Auth(
            "the account has no user id; run `proj login` again".into(),
        ));
    }
    Ok(me.user.id)
}

// a relay project's box pins the host this machine verified, or this machine itself when it is the host
fn relay_plan(
    dirs: &Dirs,
    acct: &Account,
    project: &ProjectSummary,
) -> Result<Option<RelayPlan>, Fail> {
    let info = acct.api().connect(&project.id)?;
    let bound = Pins::new(&dirs.state)
        .bound(&project.id)
        .map_err(|e| Fail::Failed(format!("the host binding: {e}")))?;
    let Some(machine) = host_machine(project, bound, info.host_machine)? else {
        return Ok(None);
    };
    let reported = PublicKeys::from_export(&info.host_key)
        .ok_or_else(|| Fail::Failed("the server sent an unusable host key".into()))?;
    let account = user_id(acct)?;
    let creator_is_host = machine == acct.machine_id;
    let host_key = if creator_is_host {
        let own = Identity::load(dirs.trust_dir())
            .map_err(|e| Fail::Env(format!("identity key: {e}")))?;
        if own.public != reported {
            return Err(Fail::Failed(
                "the server reports another key for this machine; run `proj login` again".into(),
            ));
        }
        own.public
    } else {
        let slot = PinSlot::Host {
            account: account_tag(&acct.url, &account),
            machine: machine.clone(),
        };
        let pinned = Pins::new(&dirs.state)
            .pinned_at(&slot)
            .map_err(|e| Fail::Failed(format!("the pinned host key: {e}")))?
            .ok_or_else(|| {
                Fail::Usage(format!(
                    "this machine has not verified the host of '{}' yet: join it once with `proj join --cloud {}` and compare the code, then run this again",
                    project.name, project.id
                ))
            })?;
        if pinned != reported {
            return Err(Fail::Failed(format!(
                "the server reports a different key for the host of '{}' than this machine pinned ({} now, {} pinned); refusing to pass it to the box",
                project.name,
                reported.fpr_hex(),
                pinned.fpr_hex()
            )));
        }
        pinned
    };
    Ok(Some(RelayPlan {
        account,
        machine,
        host_key,
        creator_is_host,
    }))
}

// the relay host the server names, refused when it is not the one this machine verified the project with
fn host_machine(
    project: &ProjectSummary,
    bound: Option<String>,
    named: Option<String>,
) -> Result<Option<String>, Fail> {
    match (named, bound) {
        (None, None) if project.mode != "relay" => Ok(None),
        (Some(m), None) => Ok(Some(m)),
        (Some(m), Some(b)) if m == b => Ok(Some(m)),
        _ => Err(host_moved(project)),
    }
}

// the server's answer contradicts the host machine this machine verified for the project
fn host_moved(project: &ProjectSummary) -> Fail {
    Fail::Auth(format!(
        "the server no longer names the host machine '{}' was verified with; refusing to set up a box for it. \
         If the project really moved, run `proj trust reset-cloud {}`, then join it again and compare the code",
        project.name, project.id
    ))
}

// the box scope role caps what the box may do, and so the ceiling it is approved at
pub fn box_ceiling() -> Ceiling {
    parse_ceiling(BOX_ROLE).unwrap_or(Ceiling::Viewer)
}

// this machine hosts the project: its running host approves the box directly
fn approve_on_host(
    dirs: &Dirs,
    project: &ProjectSummary,
    public: &PublicKeys,
    name: &str,
) -> Result<(), String> {
    let roots: Vec<_> = links::list(dirs)
        .map_err(|e| format!("cannot read the links: {e}"))?
        .into_iter()
        .filter(|l| l.project_id == project.id)
        .collect();
    let req = CtlReq::Approve {
        public: public.clone(),
        ceiling: box_ceiling(),
        name: Some(name.to_owned()),
    };
    for l in &roots {
        let Ok(paths) = dirs.ctl_socket_candidates("host", &config::path_id(&l.path)) else {
            continue;
        };
        for p in paths.iter().filter(|p| p.exists()) {
            match ctl::request(p, &req) {
                Ok(r) if r.trim() == "approved" => return Ok(()),
                Ok(r) => return Err(format!("the host refused the box: {}", r.trim())),
                Err(_) => {}
            }
        }
    }
    Err(format!(
        "the relay host of '{}' is not running on this machine; start `proj host --cloud` first",
        project.name
    ))
}

// a guest vouches for the box over its own end-to-end session; the host takes it only from an editor or owner
fn vouch_for(
    dirs: &Dirs,
    acct: &Account,
    project: &ProjectSummary,
    host: &PublicKeys,
    public: &PublicKeys,
) -> Result<(), String> {
    let identity = Identity::load(dirs.trust_dir()).map_err(|e| format!("identity key: {e}"))?;
    let me = HsHello {
        proto: PROTO,
        role: Role::Guest,
        name: config::machine_name(None)?,
        verify: false,
    };
    let dialer = CloudDialer::new(acct.clone(), project.id.clone(), project.name.clone());
    let sess = dialer
        .dial(&identity, Dial::Pair, &me)
        .map_err(|e| format!("cannot reach the host: {e:?}"))?;
    // the box key goes only to the host this machine verified, never to one the server picked since
    if dialer.verifying() || sess.link.peer_keys() != host {
        sess.link.close(CloseReason::Local);
        return Err(format!(
            "the host answering for '{}' is not the one this machine verified; nothing was vouched for",
            project.name
        ));
    }
    let build = Name::new(env!("CARGO_PKG_VERSION")).map_err(|_| "invalid build name")?;
    let sent = sess
        .link
        .send(Msg::Vouch {
            public: Bytes(public.to_bytes()),
            ceiling: box_ceiling(),
        })
        .and_then(|()| {
            sess.link.send(Msg::Hello(Hello {
                proto: PROTO,
                build,
                have: None,
            }))
        });
    let r = match sent {
        Err(_) => Err("the host closed the session".to_owned()),
        Ok(()) => vouch_answer(&sess.inbox),
    };
    sess.link.close(CloseReason::Local);
    r
}

// the welcome comes after the host read the vouch, so it is the receipt
fn vouch_answer(inbox: &crossbeam_channel::Receiver<In>) -> Result<(), String> {
    let deadline = Instant::now() + VOUCH_WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match inbox.recv_timeout(left) {
            Ok(In::Msg(Msg::Welcome(_))) => return Ok(()),
            Ok(In::Msg(Msg::Pair(PairStep::Verify))) => {
                return Err(
                    "this machine is not approved on the host yet: join the project once and compare the code, then run this again"
                        .into(),
                );
            }
            Ok(In::Msg(Msg::Pair(PairStep::Rejected))) => {
                return Err("the host is approving another machine; run this again".into());
            }
            Ok(In::Msg(Msg::Bye(Bye::Revoked)) | In::Closed(CloseReason::Revoked)) => {
                return Err("the host revoked this machine".into());
            }
            Ok(In::Closed(_)) | Err(_) => {
                return Err("the host did not answer the vouch".into());
            }
            Ok(_) => {}
        }
    }
}

// a bare word stays bare in a printed command; anything else is quoted
fn shell_word(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    if plain { s.to_owned() } else { sh_quote(s) }
}

// only a yes takes a host online; an empty answer, end of input or anything else leaves it on the lan
fn wants_upgrade(answer: Option<&str>) -> bool {
    answer.is_some_and(|a| matches!(a.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

// the running host this run is for when it serves the lan only, so no project exists in the cloud for a box to join
fn lan_only_host(dirs: &Dirs, spec: Option<&str>) -> Option<RunningHost> {
    let hosts = uplink::running_hosts(dirs);
    let cwd = env::current_dir().ok();
    uplink::pick_host(&hosts, spec, cwd.as_deref())
        .ok()
        .filter(|h| h.lan && h.online.is_none())
        .cloned()
}

// a box joins through the cloud: with a person at the terminal the host is offered the relay front, otherwise the command is named
fn upgrade_lan_host(
    out: &Out,
    acct: &Account,
    host: &RunningHost,
    interactive: bool,
) -> Result<ProjectSummary, Fail> {
    let name = &host.project;
    let command = format!("proj host --upgrade {}", shell_word(name));
    if !interactive {
        return Err(Fail::Usage(format!(
            "'{name}' is hosted over the lan only and a box joins through the cloud; run `{command}`, then run this again"
        )));
    }
    out.block(&view::upgrade_prompt(out, name));
    io::stdout().flush()?;
    if !wants_upgrade(read_line()?.as_deref()) {
        return Err(Fail::Usage(format!(
            "'{name}' stays on the lan; run `{command}` when you want a box to join it"
        )));
    }
    let answer = out.working("taking the host online", || uplink::ask(host, true));
    match answer {
        Ok(Some((id, label))) => {
            out.block(&view::line(
                out,
                Mark::Ok,
                &format!("'{name}' is online as {label}; its lan guests stay connected"),
            ));
            Ok(acct.api().resolve_project(&id)?)
        }
        Ok(None) => Err(Fail::Failed(
            "the host did not name its relay project".into(),
        )),
        Err(why) if why.contains("proj login") => Err(Fail::Env(why)),
        Err(why) => Err(Fail::Failed(why)),
    }
}

pub fn up(out: &Out, dirs: &Dirs, a: UpArgs, interactive: bool) -> Result<u8, Fail> {
    let ib = connect(dirs)?;
    let me = out.working("checking the instabox key", || ib.me())?;
    let acct = require_account(dirs)?;
    let project = match resolve_project(dirs, &acct, a.project.as_deref()) {
        Ok(p) => p,
        Err(e @ (Fail::Usage(_) | Fail::NoMatch(_))) => {
            match lan_only_host(dirs, a.project.as_deref()) {
                Some(host) => upgrade_lan_host(out, &acct, &host, interactive)?,
                None => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let name = match &a.name {
        Some(n) => {
            valid_box_name(n).map_err(Fail::Usage)?;
            n.clone()
        }
        None => default_box_name(&project.name),
    };
    let existing = match ib.machine(&name) {
        Ok(m) => Some(m),
        Err(e) if e.is_not_found() => None,
        Err(e) => return Err(e.into()),
    };
    let target = match existing {
        Some(m) => {
            check_reusable(&m, &project)?;
            refuse_start_flags(&m, &a)?;
            Target::Reuse(m)
        }
        None => Target::Create(plan_start(out, &ib, &me, &a)?),
    };
    let plan = relay_plan(dirs, &acct, &project)?;
    let enrollment = out
        .working("creating an enrollment key", || {
            acct.api().create_enrollment(&name, &project.id, BOX_ROLE)
        })
        .map_err(enroll_fail)?;
    let machine = match target {
        Target::Reuse(m) => {
            let m = revive(out, &ib, m)?;
            retag(&ib, &m, &acct.url, &project)?;
            m
        }
        Target::Create(l) => create_box(out, &ib, &name, &acct, &project, &a, &l)?,
    };
    let ctx = Ctx {
        dirs,
        acct: &acct,
        project: &project,
        plan: plan.as_ref(),
    };
    match set_up(out, &ib, &machine, &name, &ctx, &a, &enrollment.token) {
        Ok(mount) => {
            if out.json() {
                print_object(
                    out,
                    json!({
                        "name": name,
                        "id": machine.id,
                        "project": project.name,
                        "project_id": project.id,
                        "mount": mount,
                        "cd": a.cd,
                    }),
                );
            } else {
                out.block(&view::ready(out, &name, &project.name, &mount, a.cd));
            }
            Ok(EXIT_OK)
        }
        Err(msg) => {
            let kept = format!(
                "box '{name}' was kept; retry with `proj sandbox up --name {name}` or delete it with `proj sandbox rm {name}`"
            );
            if out.json() {
                return Err(Fail::Failed(format!("{msg}\n{kept}")));
            }
            out.error(&msg);
            out.note(&kept);
            settle(out, dirs, &ib, &machine, &name, interactive);
            Ok(EXIT_FAIL)
        }
    }
}

// what a setup needs to know about the project and who approves the box
struct Ctx<'a> {
    dirs: &'a Dirs,
    acct: &'a Account,
    project: &'a ProjectSummary,
    plan: Option<&'a RelayPlan>,
}

fn set_up(
    out: &Out,
    ib: &Instabox,
    machine: &Machine,
    name: &str,
    c: &Ctx<'_>,
    a: &UpArgs,
    token: &str,
) -> Result<String, String> {
    let (acct, project) = (c.acct, c.project);
    let probe = ib
        .exec(&machine.id, &ExecReq::shell(PROBE_CMD, 60))
        .map_err(|e| format!("cannot reach the box: {e}"))?;
    if !probe.ok() {
        return Err(exec_failure("reading the box user", &probe, &[]));
    }
    let (user, home) = parse_probe(&probe.stdout)?;
    let mount = resolve_mount(a.mount.as_deref(), &home, &project.name);
    let host_key = c.plan.map(|p| p.host_key.export());
    let creator = Identity::load(c.dirs.trust_dir())
        .map_err(|e| format!("identity key: {e}"))?
        .id()
        .to_b64();
    let setup = Setup {
        box_name: name,
        version: env!("CARGO_PKG_VERSION"),
        server: &acct.url,
        project_spec: &project.id,
        user: &user,
        home: &home,
        mount: &mount,
        cd: a.cd,
        host_pin: c.plan.zip(host_key.as_deref()).map(|(p, key)| HostPin {
            account: &p.account,
            machine: &p.machine,
            key,
        }),
        creator: &creator,
    };
    let approve = |public: &PublicKeys| -> Result<(), String> {
        match c.plan {
            None => Ok(()),
            Some(p) if p.creator_is_host => approve_on_host(c.dirs, project, public, name),
            Some(p) => vouch_for(c.dirs, acct, project, &p.host_key, public),
        }
    };
    if c.plan.is_some_and(|p| !p.creator_is_host) {
        out.note("the host takes the box at once only with `relay.vouch = auto`; otherwise it asks its user, so approve the sandbox there when its prompt shows");
    }
    provision(out, ib, &machine.id, &setup, token, &approve)?;
    Ok(mount)
}

// the box is kept after a failure; a person at a terminal may still delete or pause it
fn settle(out: &Out, dirs: &Dirs, ib: &Instabox, m: &Machine, name: &str, interactive: bool) {
    if !interactive {
        return;
    }
    let choice = ask_choice(out, name).unwrap_or(Choice::Keep);
    if let Err(e) = apply(out, dirs, ib, m, name, choice) {
        out.warn(&e.to_string());
    }
}

// the one ephemeral machine of this name, for a box that did not record its own
fn only_ephemeral<'a>(all: &'a [MachineRow], name: &str) -> Result<Option<&'a MachineRow>, String> {
    let mut named = all.iter().filter(|m| m.ephemeral && m.name == name);
    match (named.next(), named.next()) {
        (found, None) => Ok(found),
        _ => Err(format!(
            "several machines are named '{name}', so none was revoked; find the box's one with `proj machines` and run `proj machines revoke ID`"
        )),
    }
}

// the box itself said which machine it is, so what it named is only revoked when it is a sandbox
fn revocable<'a>(
    all: &'a [MachineRow],
    recorded: Option<&str>,
    name: &str,
) -> Result<Option<&'a MachineRow>, String> {
    let Some(id) = recorded else {
        return only_ephemeral(all, name);
    };
    match all.iter().find(|m| m.id == id) {
        Some(m) if !m.ephemeral => Err(format!(
            "the box says it is '{}', which is not a sandbox, so nothing was revoked; find the box's machine with `proj machines` and run `proj machines revoke ID`",
            m.name
        )),
        found => Ok(found),
    }
}

// a deleted box's token must stop working; true when a machine was revoked, false when none was left
fn revoke_box(dirs: &Dirs, m: &Machine) -> Result<bool, String> {
    let recorded = m.meta(META_MACHINE);
    let by_hand = format!(
        "run `proj machines revoke {}`",
        recorded.map_or_else(|| shell_word(&m.name), shell_word)
    );
    let failed = |why: String| format!("its machine was not revoked: {why}; {by_hand}");
    let acct = require_account(dirs).map_err(|e| failed(e.to_string()))?;
    if let Some(server) = m.meta(META_SERVER)
        && server != host_of(&acct.url)
    {
        return Err(failed(format!(
            "the box signed in to {server}, not {}",
            host_of(&acct.url)
        )));
    }
    let api = acct.api();
    let all = api.machine_rows().map_err(|e| failed(e.to_string()))?;
    let Some(target) = revocable(&all, recorded, &m.name)? else {
        return Ok(false);
    };
    match api.revoke_machine(&target.id) {
        Ok(_) => Ok(true),
        Err(ApiError::NotFound(_)) => Ok(false),
        Err(e) => Err(failed(e.to_string())),
    }
}

fn apply(
    out: &Out,
    dirs: &Dirs,
    ib: &Instabox,
    m: &Machine,
    name: &str,
    choice: Choice,
) -> Result<bool, InstaError> {
    // whether the box's machine was revoked too
    let mut machine_revoked = false;
    match choice {
        Choice::Delete => {
            // read again: setup may have recorded the machine since `m` was fetched
            let latest = ib.machine(&m.id).unwrap_or_else(|_| m.clone());
            let op = out.working("deleting the box", || ib.delete_machine(&latest))?;
            out.working("waiting for the box to go", || {
                ib.wait_operation(op, OP_LIMIT)
            })?;
            match out.working("revoking the box's machine", || revoke_box(dirs, &latest)) {
                Ok(revoked) => {
                    machine_revoked = revoked;
                    let also = if revoked {
                        " and revoked its machine"
                    } else {
                        ""
                    };
                    out.block(&view::line(
                        out,
                        Mark::Ok,
                        &format!("deleted box {name}{also}"),
                    ));
                }
                Err(why) => out.warn(&format!("box {name} was deleted, but {why}")),
            }
        }
        Choice::Pause => {
            let op = out.working("pausing the box", || ib.suspend_machine(&m.id))?;
            out.working("waiting for the box to pause", || {
                ib.wait_operation(op, OP_LIMIT)
            })?;
            out.block(&view::line(out, Mark::Ok, &format!("paused box {name}")));
        }
        Choice::Keep => {
            out.block(&view::line(
                out,
                Mark::Info,
                &format!("keeping box {name} running"),
            ));
        }
    }
    Ok(machine_revoked)
}

// the one object a command prints with --json
fn print_object(out: &Out, v: serde_json::Value) {
    out.block(&format!("{}\n", pretty(&v)));
}

fn print_change(out: &Out, m: &Machine, name: &str, choice: Choice, machine_revoked: bool) {
    let action = match choice {
        Choice::Delete => "deleted",
        Choice::Pause => "paused",
        Choice::Keep => "kept",
    };
    print_object(
        out,
        json!({"name": name, "id": m.id, "action": action, "machine_revoked": machine_revoked}),
    );
}

// a box that proj made, by name
fn proj_box(ib: &Instabox, name: &str) -> Result<Machine, Fail> {
    let m = match ib.machine(name) {
        Ok(m) => m,
        Err(e) if e.is_not_found() => {
            return Err(Fail::NoMatch(format!(
                "no box named '{name}'; see `proj sandbox ls`"
            )));
        }
        Err(e) => return Err(e.into()),
    };
    if m.meta(META_PROJ) != Some("1") {
        return Err(Fail::Usage(format!(
            "box '{name}' was not made by proj; manage it in instabox"
        )));
    }
    Ok(m)
}

pub fn down(
    out: &Out,
    dirs: &Dirs,
    name: &str,
    flag: Option<Choice>,
    yes: bool,
    interactive: bool,
) -> Result<u8, Fail> {
    let ib = connect(dirs)?;
    let m = proj_box(&ib, name)?;
    if flag == Some(Choice::Delete) && !yes {
        if !interactive {
            return Err(Fail::Usage("pass --yes to delete without a prompt".into()));
        }
        if !confirm_name(out, name)? {
            return Err(Fail::Failed("not confirmed; nothing deleted".into()));
        }
    }
    if !m.suspended() {
        let res = out.working("stopping proj in the box", || {
            ib.exec(&m.id, &ExecReq::shell(STOP_CMD, 60))
        });
        match res {
            Ok(r) if r.ok() => out.block(&view::line(out, Mark::Ok, "stopped proj in the box")),
            Ok(r) => out.warn(&exec_failure("stopping the service", &r, &[])),
            Err(e) => out.warn(&format!("could not stop proj in the box: {e}")),
        }
    }
    let choice = match flag {
        Some(c) => c,
        None if interactive => ask_choice(out, name)?,
        None => {
            out.note(&format!(
                "keeping box {name} running; pass --delete or --pause to change that"
            ));
            Choice::Keep
        }
    };
    let revoked = apply(out, dirs, &ib, &m, name, choice)?;
    if out.json() {
        print_change(out, &m, name, choice, revoked);
    }
    Ok(EXIT_OK)
}

pub fn rm(out: &Out, dirs: &Dirs, name: &str, yes: bool, interactive: bool) -> Result<u8, Fail> {
    let ib = connect(dirs)?;
    let m = proj_box(&ib, name)?;
    if !yes {
        if !interactive {
            return Err(Fail::Usage("pass --yes to delete without a prompt".into()));
        }
        if !confirm_name(out, name)? {
            return Err(Fail::Failed("not confirmed; nothing deleted".into()));
        }
    }
    let revoked = apply(out, dirs, &ib, &m, name, Choice::Delete)?;
    if out.json() {
        print_change(out, &m, name, Choice::Delete, revoked);
    }
    Ok(EXIT_OK)
}

pub fn list(out: &Out, dirs: &Dirs) -> Result<u8, Fail> {
    let ib = connect(dirs)?;
    let boxes = out.working("listing boxes", || ib.machines(&[(META_PROJ, "1")]))?;
    // project names come from the proj account when there is one; ids are shown otherwise
    let names: HashMap<String, String> = Account::load(dirs)
        .ok()
        .flatten()
        .and_then(|a| a.api().projects().ok())
        .map(|ps| ps.into_iter().map(|p| (p.id, p.name)).collect())
        .unwrap_or_default();
    let rows: Vec<BoxRow> = boxes
        .iter()
        .map(|m| {
            let project_id = m.meta(META_PROJECT).unwrap_or_default().to_owned();
            BoxRow {
                name: m.name.clone(),
                id: m.id.clone(),
                state: m.state.clone(),
                project: names.get(&project_id).cloned().unwrap_or_default(),
                project_id,
                server: m.meta(META_SERVER).unwrap_or_default().to_owned(),
                version: m.meta(META_VERSION).unwrap_or_default().to_owned(),
                outdated: older_than_this(m.meta(META_VERSION)),
            }
        })
        .collect();
    out.block(&view::boxes(out, &rows));
    Ok(if rows.is_empty() && !out.json() {
        EXIT_NO_MATCH
    } else {
        EXIT_OK
    })
}

fn older_than_this(version: Option<&str>) -> bool {
    let this = parse_version(env!("CARGO_PKG_VERSION"));
    version
        .and_then(parse_version)
        .zip(this)
        .is_some_and(|(theirs, ours)| theirs < ours)
}

// the boxes of a project, when an instabox key is configured; any problem means none
pub fn boxes_for_project(dirs: &Dirs, project_id: &str, project_key: &str) -> Vec<Machine> {
    let Ok(Some((key, _))) = instabox::load_key(dirs) else {
        return Vec::new();
    };
    let Ok(ib) = Instabox::new(key) else {
        return Vec::new();
    };
    ib.machines(&[(META_PROJ, "1")])
        .unwrap_or_default()
        .into_iter()
        .filter(|m| serves(m, project_id, project_key))
        .collect()
}

// after `proj host --cloud` ends: ask what to do with the project's boxes on a terminal, else hint
pub fn offer_after_host(
    out: &Out,
    dirs: &Dirs,
    project_id: &str,
    project_key: &str,
    interactive: bool,
) {
    let boxes = boxes_for_project(dirs, project_id, project_key);
    if boxes.is_empty() {
        return;
    }
    if !interactive {
        let names: Vec<&str> = boxes.iter().map(|m| m.name.as_str()).collect();
        out.note(&format!(
            "sandbox boxes still use this project: {}; end one with `proj sandbox down NAME`",
            names.join(", ")
        ));
        return;
    }
    let Ok(Some((key, _))) = instabox::load_key(dirs) else {
        return;
    };
    let Ok(ib) = Instabox::new(key) else {
        return;
    };
    for m in &boxes {
        let Ok(choice) = ask_choice(out, &m.name) else {
            return;
        };
        if let Err(e) = apply(out, dirs, &ib, m, &m.name, choice) {
            out.warn(&e.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lan_host(project: &str) -> RunningHost {
        RunningHost {
            sock: std::path::PathBuf::from("/run/host.sock"),
            project: project.into(),
            root: std::path::PathBuf::from("/src/web"),
            lan: true,
            online: None,
        }
    }

    #[test]
    fn a_lan_only_host_without_a_terminal_is_told_the_exact_command_instead_of_prompted() {
        let out = Out::detect(false, false);
        let acct = Account {
            url: "https://proj.test".into(),
            machine_id: "m".into(),
            token: "t".into(),
            email: String::new(),
            user_id: String::new(),
        };
        match upgrade_lan_host(&out, &acct, &lan_host("web"), false) {
            Err(Fail::Usage(m)) => {
                assert!(
                    m.contains("run `proj host --upgrade web`, then run this again"),
                    "{m}"
                );
                assert!(m.contains("'web' is hosted over the lan only"), "{m}");
            }
            other => panic!("{other:?}"),
        }
        match upgrade_lan_host(&out, &acct, &lan_host("my web"), false) {
            Err(Fail::Usage(m)) => assert!(m.contains("`proj host --upgrade 'my web'`"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_a_yes_takes_a_lan_host_online() {
        for yes in ["y", "Y\n", " yes ", "YES"] {
            assert!(wants_upgrade(Some(yes)), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "maybe", "yep"] {
            assert!(!wants_upgrade(Some(no)), "{no:?}");
        }
        assert!(!wants_upgrade(None), "end of input is a no");
    }

    // the key id of PeerKey([5; 32])
    const CREATOR: &str = "BQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQU=";

    fn setup<'a>(mount: &'a str, server: &'a str, cd: bool) -> Setup<'a> {
        Setup {
            box_name: "proj-web",
            version: "0.3.0",
            server,
            project_spec: "prj_123",
            user: "zed",
            home: "/data/home",
            mount,
            cd,
            host_pin: None,
            creator: CREATOR,
        }
    }

    fn lines_of(s: &str) -> Vec<&str> {
        s.lines().collect()
    }

    #[test]
    fn box_names_are_slugged_from_the_project_and_validated() {
        assert_eq!(default_box_name("web"), "proj-web");
        assert_eq!(default_box_name("My App_2.0"), "proj-my-app-2-0");
        assert_eq!(default_box_name("  --  "), "proj");
        assert_eq!(default_box_name("\u{e9}\u{e9}"), "proj");
        let long = default_box_name(&"a".repeat(100));
        assert_eq!(long.len(), BOX_NAME_MAX);
        assert!(valid_box_name(&long).is_ok());
        for name in ["proj-web", "a", "x1-y2"] {
            assert!(valid_box_name(name).is_ok(), "{name}");
        }
        let too_long = "a".repeat(49);
        for bad in [
            "",
            "Web",
            "-a",
            "a-",
            "a b",
            "a_b",
            "a/b",
            too_long.as_str(),
        ] {
            assert!(valid_box_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_mount_defaults_to_the_project_under_home() {
        assert_eq!(resolve_mount(None, "/data/home", "web"), "/data/home/web");
        assert_eq!(resolve_mount(None, "/data/home/", "web"), "/data/home/web");
        assert_eq!(
            resolve_mount(Some(""), "/data/home", "web"),
            "/data/home/web"
        );
        assert_eq!(resolve_mount(None, "/h", "a/b"), "/h/a_b");
        assert_eq!(resolve_mount(None, "/h", ".git"), "/h/_.git");
        assert_eq!(resolve_mount(None, "/h", "my app"), "/h/my app");
    }

    #[test]
    fn a_mount_flag_may_be_absolute_relative_or_tilde() {
        let m = |f| resolve_mount(Some(f), "/data/home", "web");
        assert_eq!(m("/srv/code/"), "/srv/code");
        assert_eq!(m("code"), "/data/home/code");
        assert_eq!(m("~/code"), "/data/home/code");
        assert_eq!(m("~"), "/data/home");
        assert_eq!(m("/"), "/");
    }

    #[test]
    fn the_probe_reports_user_and_home() {
        assert_eq!(
            parse_probe("zed\n/data/home\n").unwrap(),
            ("zed".to_owned(), "/data/home".to_owned())
        );
        assert!(parse_probe("zed\nrelative\n").is_err());
        assert!(parse_probe("zed\n").is_err());
        assert!(parse_probe("").is_err());
    }

    #[test]
    fn metadata_marks_proj_boxes_and_names_the_project_and_server() {
        let mut p = project("prj_1");
        p.owner_email = "a@b.c".into();
        let m = box_metadata(&p, "https://proj.sh/");
        assert_eq!(m.get("proj").map(String::as_str), Some("1"));
        assert_eq!(m.get("proj_project").map(String::as_str), Some("prj_1"));
        assert_eq!(
            m.get("proj_project_key").map(String::as_str),
            Some("a@b.c/web")
        );
        assert_eq!(m.get("proj_server").map(String::as_str), Some("proj.sh"));
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn quoting_survives_hostile_values() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote("$(x)"), "'$(x)'");
        assert_eq!(unit_quote(r#"a"b\c%d$e"#, true), r#""a\"b\\c%%d$$e""#);
        assert_eq!(unit_quote("a$b", false), r#""a$b""#);
        assert_eq!(exec_word("/data/home/web"), "/data/home/web");
        assert_eq!(exec_word("/data/my web"), r#""/data/my web""#);
        assert_eq!(exec_word("/d/50%"), r#""/d/50%%""#);
    }

    #[test]
    fn the_unit_runs_proj_as_the_box_user_and_stops_retrying_on_final_failures() {
        let s = setup("/data/home/web", DEFAULT_URL, false);
        let unit = s.unit();
        let l = lines_of(&unit);
        for want in [
            "User=zed",
            r#"Environment="HOME=/data/home""#,
            "ExecStart=/data/home/.local/bin/proj join --cloud prj_123 --no-tui /data/home/web",
            "Restart=on-failure",
            "RestartSec=15",
            "RestartPreventExitStatus=2 4 6",
            "WantedBy=multi-user.target",
            "Wants=network-online.target",
        ] {
            assert!(l.contains(&want), "missing {want}\n{unit}");
        }
        assert!(l.contains(&"[Unit]") && l.contains(&"[Service]") && l.contains(&"[Install]"));
        assert!(unit.ends_with('\n'));
    }

    #[test]
    fn the_unit_quotes_a_mount_with_spaces() {
        let s = setup("/data/home/my web", DEFAULT_URL, false);
        let unit = s.unit();
        assert!(unit.contains(r#"--no-tui "/data/home/my web""#), "{unit}");
        assert!(unit.contains(r#"fusermount3 -uz "/data/home/my web""#));
    }

    #[test]
    fn the_script_installs_logs_in_from_stdin_and_starts_the_service() {
        let s = setup("/data/home/web", DEFAULT_URL, false);
        let script = s.script();
        let l = lines_of(&script);
        assert_eq!(l[0], "#!/usr/bin/env bash");
        for want in [
            "set -euo pipefail",
            "exec 3<&0 0</dev/null",
            r#"PROJ='/data/home/.local/bin/proj'"#,
            r#"MOUNT='/data/home/web'"#,
            "[ -e /dev/fuse ] || $SUDO modprobe fuse",
            "  curl -fsSL 'https://proj.sh/install.sh' | PROJ_VERSION='0.3.0' sh",
            r#""$PROJ" login --enroll-stdin --name 'proj-web' <&3"#,
            "exec 3<&-",
            r#""$PROJ" key show --export"#,
        ] {
            assert!(l.contains(&want), "missing {want}\n{script}");
        }
        assert!(script.contains("command -v fusermount3"));
        assert!(script.contains("apt-get install -y -qq fuse3"));
        assert!(
            script.contains(r#"[ "$("$PROJ" --version 2>/dev/null || true)" != 'proj 0.3.0' ]"#)
        );
        assert!(
            !script.contains("config set server"),
            "the default server needs no config"
        );
        assert!(
            !script.contains("systemctl enable"),
            "the box joins only in the second phase, after it is approved"
        );
        let n = l.len();
        assert_eq!(
            l[n - 2],
            r#""$PROJ" key show --export"#,
            "the box key is the last thing the first phase prints"
        );
        assert_eq!(
            l[n - 1],
            format!(r#""$PROJ" exec policy init --sandbox --creator '{CREATOR}'"#),
            "the creator may run commands before the join service starts"
        );
        assert_eq!(PeerKey([5; 32]).to_b64(), CREATOR);

        let start = s.start_script();
        let l = lines_of(&start);
        assert_eq!(l[0], "#!/usr/bin/env bash");
        for want in [
            "set -euo pipefail",
            r#"MOUNT='/data/home/web'"#,
            r#"mkdir -p "$MOUNT""#,
            "$SUDO systemctl daemon-reload",
            "$SUDO systemctl enable --now proj-join.service",
            "$SUDO tee /etc/systemd/system/proj-join.service >/dev/null <<'PROJ_UNIT_EOF'",
        ] {
            assert!(l.contains(&want), "missing {want}\n{start}");
        }
        assert!(start.contains(r#"mountpoint -q "$MOUNT""#));
        assert_eq!(start.matches("PROJ_UNIT_EOF").count(), 2);
        assert!(!start.contains("<&3") && !start.contains("login"));
        assert!(!start.contains(".bashrc"), "no cd lines unless asked");
    }

    #[test]
    fn a_relay_box_pins_the_verified_host_before_it_signs_in() {
        let key = crate::crypto::trust::test_keys(7).export();
        let mut s = setup("/data/home/web", "https://proj.example.com", false);
        s.host_pin = Some(HostPin {
            account: "user-1",
            machine: "m_42",
            key: &key,
        });
        assert!(s.validate().is_ok());
        let script = s.script();
        let pin = format!(r#""$PROJ" trust pin-host 'user-1' 'm_42' '{key}'"#);
        let at = script.find(&pin).unwrap_or_else(|| panic!("{script}"));
        assert!(at < script.find("login --enroll-stdin").unwrap());
        assert!(at > script.find("config set server").unwrap());
        assert!(
            !setup("/h/w", DEFAULT_URL, false)
                .script()
                .contains("pin-host")
        );

        for (account, machine, key) in [
            ("", "m_42", key.as_str()),
            ("user 1", "m_42", key.as_str()),
            ("user-1", "../m", key.as_str()),
            ("user-1", "m_42", "proj-pub3:AAAA"),
        ] {
            s.host_pin = Some(HostPin {
                account,
                machine,
                key,
            });
            assert!(s.validate().is_err(), "{account} {machine}");
        }
    }

    #[test]
    fn the_box_key_is_the_last_export_line_of_the_first_phase() {
        let host = crate::crypto::trust::test_keys(1);
        let boxed = crate::crypto::trust::test_keys(2);
        let out = format!(
            "installing proj\npinned host machine m_42 {}\nsigned in\n{}\n",
            host.fpr_hex(),
            boxed.export()
        );
        assert_eq!(parse_export(&out), Some(boxed.clone()));
        assert_eq!(
            parse_export(&format!("  {}  \r\n", boxed.export())),
            Some(boxed)
        );
        assert_eq!(parse_export("signed in\n"), None);
        assert_eq!(parse_export("proj-pub3:garbage\n"), None);
        assert_eq!(box_ceiling(), Ceiling::Editor);
    }

    #[test]
    fn the_unit_text_is_embedded_whole_in_the_script() {
        let s = setup("/data/home/web", DEFAULT_URL, false);
        let script = s.start_script();
        let start = script.find("<<'PROJ_UNIT_EOF'\n").unwrap() + "<<'PROJ_UNIT_EOF'\n".len();
        let end = script[start..].find("PROJ_UNIT_EOF").unwrap() + start;
        assert_eq!(&script[start..end], s.unit());
    }

    #[test]
    fn a_non_default_server_is_configured_before_login() {
        let script = setup("/h/w", "https://proj.example.com", false).script();
        let cfg = script
            .find(r#""$PROJ" config set server 'https://proj.example.com'"#)
            .unwrap();
        let login = script.find("login --enroll-stdin").unwrap();
        assert!(cfg < login);
        assert!(script.contains("curl -fsSL 'https://proj.example.com/install.sh'"));
    }

    #[test]
    fn cd_lines_are_added_to_both_shell_startup_files_once() {
        let script = setup("/data/home/my web", DEFAULT_URL, true).start_script();
        assert!(script.contains("for rc in '/data/home/.bashrc' '/data/home/.profile'; do"));
        assert!(
            script
                .contains(r#"grep -qxF 'cd '\''/data/home/my web'\'' 2>/dev/null || true' "$rc""#)
        );
        assert!(script.contains("printf '%s\\n'"));
    }

    #[test]
    fn no_token_can_appear_in_the_script_or_unit() {
        let s = setup("/data/home/web", "https://proj.example.com", true);
        for text in [s.script(), s.start_script(), s.unit()] {
            assert!(!text.contains("pje_"));
            assert!(!text.contains("TOKEN"));
        }
        assert!(
            s.script().contains("<&3"),
            "the key is read from the saved stdin only"
        );
    }

    #[test]
    fn setup_values_are_validated_before_rendering() {
        assert!(
            setup("/data/home/web", DEFAULT_URL, false)
                .validate()
                .is_ok()
        );
        assert!(setup("relative", DEFAULT_URL, false).validate().is_err());
        assert!(setup("/a\nb", DEFAULT_URL, false).validate().is_err());
        let mut s = setup("/a", DEFAULT_URL, false);
        s.user = "ro ot";
        assert!(s.validate().is_err());
        let mut s = setup("/a", DEFAULT_URL, false);
        s.version = "1.0; rm -rf /";
        assert!(s.validate().is_err());
        let mut s = setup("/a", DEFAULT_URL, false);
        s.box_name = "Bad Name";
        assert!(s.validate().is_err());
        let mut s = setup("/a", DEFAULT_URL, false);
        s.creator = "'; rm -rf / #";
        assert!(s.validate().is_err());
    }

    #[test]
    fn the_exec_policy_is_set_before_the_join_service_and_after_the_key_is_printed() {
        let s = setup("/data/home/web", DEFAULT_URL, false);
        let script = s.script();
        let init = format!(r#""$PROJ" exec policy init --sandbox --creator '{CREATOR}'"#);
        let at = script.find(&init).unwrap_or_else(|| panic!("{script}"));
        assert!(at > script.find("key show --export").unwrap());
        assert!(at > script.find("login --enroll-stdin").unwrap());
        assert!(
            !s.start_script().contains("exec policy"),
            "the unit starts only after it"
        );
        let boxed = crate::crypto::trust::test_keys(2);
        let out = format!(
            "signed in\n{}\nexec policy: allow-all for approved editors\n",
            boxed.export()
        );
        assert_eq!(
            parse_export(&out),
            Some(boxed),
            "the policy line does not hide the key"
        );
    }

    #[test]
    fn restart_prevention_matches_the_cli_exit_codes() {
        let unit = setup("/h/w", DEFAULT_URL, false).unit();
        let line = unit
            .lines()
            .find(|l| l.starts_with("RestartPreventExitStatus="))
            .unwrap();
        let codes: Vec<u8> = line["RestartPreventExitStatus=".len()..]
            .split(' ')
            .map(|c| c.parse().unwrap())
            .collect();
        assert_eq!(codes, [EXIT_USAGE, EXIT_AUTH, EXIT_NO_MATCH]);
        assert!(!codes.contains(&EXIT_FAIL), "a plain failure is retried");
        assert!(!codes.contains(&EXIT_ENV), "dns may not be up at boot");
        assert!(unit.lines().any(|l| l == "RestartSec=15"), "{unit}");
    }

    #[test]
    fn the_box_machine_id_is_read_from_the_list_the_setup_prints() {
        let out = format!(
            "signed in\n{MACHINES_BEGIN}\n[\n  {{\"id\": \"mch_1\", \"current\": true}}\n]\n{MACHINES_END}\nproj-pub3:x\n"
        );
        assert_eq!(parse_machine_id(&out).as_deref(), Some("mch_1"));
        let none = format!("{MACHINES_BEGIN}\n{MACHINES_END}\n");
        assert_eq!(parse_machine_id(&none), None);
        assert_eq!(parse_machine_id("signed in\n"), None);
        let script = setup("/h/w", DEFAULT_URL, false).script();
        assert!(
            script.find("machines --json").unwrap() > script.find("login --enroll-stdin").unwrap()
        );
    }

    #[test]
    fn a_box_that_names_a_machine_of_its_owner_revokes_nothing() {
        let row = |id: &str, ephemeral| MachineRow {
            id: id.into(),
            name: "n".into(),
            ephemeral,
        };
        let all = [row("laptop", false), row("box", true)];
        assert!(revocable(&all, Some("laptop"), "n").is_err());
        assert_eq!(
            revocable(&all, Some("box"), "n").unwrap().unwrap().id,
            "box"
        );
        assert!(revocable(&all, Some("gone"), "n").unwrap().is_none());
    }

    #[test]
    fn a_box_without_a_recorded_machine_revokes_only_an_unambiguous_one() {
        let row = |id: &str, name: &str, ephemeral| MachineRow {
            id: id.into(),
            name: name.into(),
            ephemeral,
        };
        let all = [
            row("a", "laptop", false),
            row("b", "proj-web", true),
            row("c", "proj-web", false),
            row("d", "proj-two", true),
            row("e", "proj-two", true),
        ];
        assert_eq!(
            only_ephemeral(&all, "proj-web").unwrap().map(|m| &*m.id),
            Some("b")
        );
        assert_eq!(only_ephemeral(&all, "laptop").unwrap(), None);
        let e = only_ephemeral(&all, "proj-two").unwrap_err();
        assert!(e.contains("proj machines revoke"), "{e}");
    }

    #[test]
    fn only_a_recorded_older_version_is_marked_outdated() {
        assert!(older_than_this(Some("0.0.1")));
        assert!(!older_than_this(Some(env!("CARGO_PKG_VERSION"))));
        assert!(!older_than_this(Some("999.0.0")));
        assert!(!older_than_this(None));
        assert!(!older_than_this(Some("")));
    }

    #[test]
    fn answers_map_to_choices_and_empty_keeps_the_box() {
        assert_eq!(parse_choice(""), Some(Choice::Keep));
        assert_eq!(parse_choice("\n"), Some(Choice::Keep));
        assert_eq!(parse_choice("K"), Some(Choice::Keep));
        assert_eq!(parse_choice(" d \n"), Some(Choice::Delete));
        assert_eq!(parse_choice("Delete"), Some(Choice::Delete));
        assert_eq!(parse_choice("p"), Some(Choice::Pause));
        assert_eq!(parse_choice("suspend"), Some(Choice::Pause));
        assert_eq!(parse_choice("x"), None);
    }

    #[test]
    fn failures_carry_the_right_exit_codes() {
        let api = |status: u16, code: &str| {
            InstaError::Api(instabox::parse_failure(
                status,
                &format!(r#"{{"error":{{"code":"{code}","message":"m"}}}}"#),
                None,
            ))
        };
        assert_eq!(Fail::from(api(401, "invalid_api_key")).code(), EXIT_AUTH);
        assert_eq!(Fail::from(api(404, "not_found")).code(), EXIT_NO_MATCH);
        assert_eq!(Fail::from(api(429, "quota_exceeded")).code(), EXIT_FAIL);
        assert_eq!(
            Fail::from(InstaError::Transport("offline".into())).code(),
            EXIT_ENV
        );
        assert_eq!(Fail::from(ApiError::NotSignedIn).code(), EXIT_ENV);
        assert_eq!(
            Fail::from(ApiError::PlanRequired {
                pricing: "x".into()
            })
            .code(),
            EXIT_AUTH
        );
        assert_eq!(Fail::Usage("x".into()).code(), EXIT_USAGE);
    }

    #[test]
    fn enrollment_failures_are_explained() {
        let status = |s| ApiError::Status {
            status: s,
            code: "x".into(),
            message: "m".into(),
        };
        assert!(
            enroll_fail(status(429))
                .into_msg()
                .contains("too many enrollment keys")
        );
        let plan = enroll_fail(status(403));
        assert_eq!(plan.code(), EXIT_AUTH);
        assert!(plan.into_msg().contains("plan"));
        assert_eq!(
            enroll_fail(ApiError::PlanRequired {
                pricing: "x".into()
            })
            .code(),
            EXIT_AUTH
        );
    }

    fn machine(name: &str, meta: &[(&str, &str)]) -> Machine {
        Machine {
            id: format!("id-{name}"),
            name: name.into(),
            state: "running".into(),
            metadata: meta
                .iter()
                .map(|(k, v)| ((*k).to_owned(), serde_json::Value::String((*v).to_owned())))
                .collect(),
            spec: None,
        }
    }

    fn project(id: &str) -> ProjectSummary {
        ProjectSummary {
            id: id.into(),
            name: "web".into(),
            mode: "cloud".into(),
            role: "owner".into(),
            owner_email: String::new(),
            storage_bytes: 0,
            host_online: false,
            created_at: String::new(),
        }
    }

    #[test]
    fn a_box_is_set_up_only_for_the_relay_host_this_machine_verified() {
        let cloud = project("p1");
        let relay = ProjectSummary {
            mode: "relay".into(),
            ..project("p1")
        };
        let m = |s: &str| Some(s.to_owned());
        assert_eq!(host_machine(&cloud, None, None).unwrap(), None);
        assert_eq!(host_machine(&relay, None, m("m1")).unwrap(), m("m1"));
        assert_eq!(host_machine(&relay, m("m1"), m("m1")).unwrap(), m("m1"));
        // the server drops the host of a project this machine verified on one, or swaps it
        for (p, bound, named) in [
            (&cloud, m("m1"), None),
            (&relay, None, None),
            (&relay, m("m1"), m("m2")),
            (&cloud, m("m1"), m("m2")),
        ] {
            let f = host_machine(p, bound, named).unwrap_err();
            assert_eq!(f.code(), EXIT_AUTH);
            assert!(f.into_msg().contains("proj trust reset-cloud p1"));
        }
    }

    #[test]
    fn only_a_proj_box_for_the_same_project_is_reused() {
        let p = project("p1");
        assert!(
            check_reusable(&machine("a", &[("proj", "1"), ("proj_project", "p1")]), &p).is_ok()
        );
        assert!(check_reusable(&machine("a", &[("proj", "1")]), &p).is_ok());
        let foreign = check_reusable(&machine("a", &[]), &p).unwrap_err();
        assert!(foreign.into_msg().contains("not made by proj"));
        let other = check_reusable(&machine("a", &[("proj", "1"), ("proj_project", "p2")]), &p);
        assert!(other.unwrap_err().into_msg().contains("another project"));
        // a relay project hosted again has a new id but the same owner and name
        let key = project_key(&p);
        let next_session = machine(
            "a",
            &[
                ("proj", "1"),
                ("proj_project", "old"),
                ("proj_project_key", &key),
            ],
        );
        assert!(check_reusable(&next_session, &p).is_ok());
        assert!(serves(&next_session, "new", &key));
        assert!(!serves(&next_session, "new", "someone@else/web"));
    }

    #[test]
    fn failed_output_is_trimmed_to_the_tail_and_scrubbed() {
        let out = ExecOut {
            stdout: (1..=50).map(|i| format!("line {i}\n")).collect(),
            stderr: "token pje_abc leaked\n".into(),
            exit_code: 1,
            timed_out: false,
            truncated: false,
        };
        let tail = tail_of(&out, &["pje_abc"]);
        assert_eq!(tail.lines().count(), TAIL_LINES);
        assert!(tail.contains("line 50") && !tail.contains("line 1\n"));
        assert!(tail.contains("[hidden] leaked") && !tail.contains("pje_abc"));
        let msg = exec_failure("the setup", &out, &["pje_abc"]);
        assert!(msg.starts_with("the setup failed (exit code 1)"), "{msg}");
        let timed = ExecOut {
            timed_out: true,
            ..ExecOut::default()
        };
        assert_eq!(exec_failure("x", &timed, &[]), "x failed (timed out)");
    }

    #[test]
    fn the_stop_command_names_the_service_the_unit_installs() {
        assert!(STOP_CMD.contains(SERVICE));
        assert!(UNIT_PATH.ends_with(SERVICE));
        assert!(
            setup("/h/w", DEFAULT_URL, false)
                .start_script()
                .contains(UNIT_PATH)
        );
    }

    #[test]
    fn the_script_path_is_unique_per_run_and_safe_to_quote() {
        let a = scratch_script_path();
        assert!(a.starts_with("/tmp/proj-setup-") && a.ends_with(".sh"));
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "/-.".contains(c))
        );
        assert_ne!(a, scratch_script_path());
    }

    fn up_args() -> UpArgs {
        UpArgs {
            project: None,
            name: None,
            mount: None,
            cd: false,
            vcpus: None,
            mem_mib: None,
            template: None,
            snapshot: None,
            auto_suspend: None,
            max_run: None,
        }
    }

    #[test]
    fn a_plain_up_creates_from_the_builtin_template_at_the_plan_size() {
        let l = Launch {
            pick: Pick::builtin(),
            size: None,
        };
        let req = create_request("proj-web", BTreeMap::new(), &up_args(), &l);
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::json!({"name": "proj-web", "templateId": "agent-browser", "metadata": {}})
        );
    }

    #[test]
    fn a_snapshot_create_sends_its_id_org_and_size_and_no_template() {
        let l = Launch {
            pick: Pick {
                template_id: None,
                snapshot_id: Some("sn_1".into()),
                org_id: Some("org_1".into()),
                fixed_size: None,
            },
            size: Some((8, 16384)),
        };
        let a = UpArgs {
            auto_suspend: Some(900),
            max_run: Some(60),
            ..up_args()
        };
        let req = create_request("b", BTreeMap::new(), &a, &l);
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::json!({
                "name": "b",
                "snapshotId": "sn_1",
                "orgId": "org_1",
                "metadata": {},
                "vcpus": 8,
                "memMiB": 16384,
                "autoSuspendAfterSeconds": 900,
                "maxRunMinutes": 60
            })
        );
    }

    #[test]
    fn a_template_or_snapshot_cannot_be_applied_to_a_box_that_exists() {
        let m = machine("proj-web", &[("proj", "1")]);
        assert!(refuse_start_flags(&m, &up_args()).is_ok());
        let sized = UpArgs {
            vcpus: Some(2),
            mem_mib: Some(2048),
            ..up_args()
        };
        assert!(
            refuse_start_flags(&m, &sized).is_ok(),
            "a size is ignored for a reused box as before"
        );
        for a in [
            UpArgs {
                template: Some("android".into()),
                ..up_args()
            },
            UpArgs {
                snapshot: Some("tuned".into()),
                ..up_args()
            },
        ] {
            let e = refuse_start_flags(&m, &a).unwrap_err();
            assert_eq!(e.code(), EXIT_USAGE);
            let msg = e.into_msg();
            assert!(
                msg.contains("'proj-web' already exists")
                    && msg.contains("proj sandbox rm proj-web"),
                "{msg}"
            );
        }
    }
}
