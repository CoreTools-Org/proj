// `proj sandbox`: run a proj project in an instabox box, with the instabox key kept on this machine

use super::{
    Account, DEFAULT_URL,
    api::{ApiError, ProjectSummary},
    instabox::{
        self, ApiKey, CreateMachine, ExecOut, ExecReq, InstaError, Instabox, KeySource, Machine,
        TEMPLATE,
    },
    require_account, secret,
};
use crate::{
    cli::{EXIT_AUTH, EXIT_ENV, EXIT_FAIL, EXIT_NO_MATCH, EXIT_OK, EXIT_USAGE},
    config::Dirs,
    links,
    output::{
        Mark, Out,
        sandbox::{self as view, BoxRow, KeyStatus},
    },
};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    io::{self, BufRead, Write},
    time::Duration,
};

pub const SERVICE: &str = "proj-join.service";
const UNIT_PATH: &str = "/etc/systemd/system/proj-join.service";
const META_PROJ: &str = "proj";
const META_PROJECT: &str = "proj_project";
// a relay project gets a new id every session, so a box is tied to its project by owner and name
const META_PROJECT_KEY: &str = "proj_project_key";
const META_SERVER: &str = "proj_server";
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
}

impl Fail {
    pub fn code(&self) -> u8 {
        match self {
            Fail::Usage(_) => EXIT_USAGE,
            Fail::Env(_) => EXIT_ENV,
            Fail::Auth(_) => EXIT_AUTH,
            Fail::NoMatch(_) => EXIT_NO_MATCH,
            Fail::Failed(_) => EXIT_FAIL,
        }
    }

    pub fn into_msg(self) -> String {
        match self {
            Fail::Usage(m) | Fail::Env(m) | Fail::Auth(m) | Fail::NoMatch(m) | Fail::Failed(m) => m,
        }
    }
}

impl From<InstaError> for Fail {
    fn from(e: InstaError) -> Self {
        let m = e.to_string();
        if e.is_auth() {
            Fail::Auth(m)
        } else if e.is_not_found() {
            Fail::NoMatch(m)
        } else if matches!(e, InstaError::Transport(_)) {
            Fail::Env(m)
        } else {
            Fail::Failed(m)
        }
    }
}

impl From<ApiError> for Fail {
    fn from(e: ApiError) -> Self {
        let m = e.to_string();
        match e {
            ApiError::NotSignedIn | ApiError::Transport(_) => Fail::Env(m),
            ApiError::PlanRequired { .. } => Fail::Auth(m),
            ApiError::NotFound(_) => Fail::NoMatch(m),
            _ => Fail::Failed(m),
        }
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

// everything the setup script and the unit file are rendered from
pub struct Setup<'a> {
    pub box_name: &'a str,
    pub version: &'a str,
    pub server: &'a str,
    pub project_spec: &'a str,
    pub user: &'a str,
    pub home: &'a str,
    pub mount: &'a str,
    pub cd: bool,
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
        Ok(())
    }

    // restart on failure, but not on the exit codes that a retry cannot fix: usage, environment, auth and a vanished project
    pub fn unit(&self) -> String {
        let prevent = [EXIT_USAGE, EXIT_ENV, EXIT_AUTH, EXIT_NO_MATCH]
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
            "RestartSec=5".to_owned(),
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
        s.push(format!(
            r#""$PROJ" login --enroll-stdin --name {} <&3"#,
            sh_quote(self.box_name)
        ));
        s.push("exec 3<&-".into());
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
    let text = match me {
        Some(me) => format!("saved the instabox key for {}", me.login),
        None => "saved the instabox key".to_owned(),
    };
    out.block(&view::line(out, Mark::Ok, &text));
    if env::var(instabox::KEY_ENV).is_ok_and(|v| !v.trim().is_empty()) {
        out.note("INSTABOX_API_KEY is set and overrides the stored key");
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
    if env::var(instabox::KEY_ENV).is_ok_and(|v| !v.trim().is_empty()) {
        out.note("INSTABOX_API_KEY is still set in the environment");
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
        ApiError::Status { status: 429, .. } => Fail::Failed(
            "too many enrollment keys are live; wait for one to expire (30 minutes) or for its machine to disconnect"
                .to_owned(),
        ),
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
    pub auto_suspend: Option<u64>,
    pub max_run: Option<u64>,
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
    let mut meta: BTreeMap<String, String> = m
        .metadata
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
        .collect();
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

fn create_box(
    out: &Out,
    ib: &Instabox,
    name: &str,
    acct: &Account,
    project: &ProjectSummary,
    a: &UpArgs,
) -> Result<Machine, Fail> {
    let req = CreateMachine {
        name: name.to_owned(),
        template_id: TEMPLATE.to_owned(),
        metadata: box_metadata(project, &acct.url),
        vcpus: a.vcpus,
        mem_mib: a.mem_mib,
        auto_suspend_after_seconds: a.auto_suspend,
        max_run_minutes: a.max_run,
    };
    let op = out
        .working("creating the box", || ib.create_machine(&req))
        .map_err(|e| quota_failure(ib, e))?;
    let done = out.working("waiting for the box to start", || {
        ib.wait_operation(op, OP_LIMIT)
    })?;
    let id = done.machine_id.unwrap_or_else(|| name.to_owned());
    Ok(ib.machine(&id)?)
}

// a suspended box is resumed before setup runs in it
fn revive(out: &Out, ib: &Instabox, m: Machine) -> Result<Machine, Fail> {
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

// uploads and runs the setup in the box; the error text is ready to print
fn provision(
    out: &Out,
    ib: &Instabox,
    box_id: &str,
    setup: &Setup<'_>,
    token: &str,
) -> Result<(), String> {
    setup.validate()?;
    let path = scratch_script_path();
    ib.put_file(box_id, &path, "0700", setup.script().into_bytes())
        .map_err(|e| format!("cannot upload the setup script: {e}"))?;
    let q = sh_quote(&path);
    let req = ExecReq::shell(
        format!("bash {q}; rc=$?; rm -f {q}; exit $rc"),
        SETUP_TIMEOUT,
    )
    .with_stdin(format!("{token}\n"));
    let res = out
        .working(
            "installing proj and mounting the project in the box",
            || ib.exec(box_id, &req),
        )
        .map_err(|e| format!("the setup did not complete: {e}"))?;
    if res.ok() {
        Ok(())
    } else {
        Err(exec_failure("the setup", &res, &[token]))
    }
}

pub fn up(out: &Out, dirs: &Dirs, a: UpArgs, interactive: bool) -> Result<u8, Fail> {
    let ib = connect(dirs)?;
    out.working("checking the instabox key", || ib.me())?;
    let acct = require_account(dirs)?;
    let project = resolve_project(dirs, &acct, a.project.as_deref())?;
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
    if let Some(m) = &existing {
        check_reusable(m, &project)?;
    }
    let enrollment = out
        .working("creating an enrollment key", || {
            acct.api().create_enrollment(&name)
        })
        .map_err(enroll_fail)?;
    if let Some(m) = &existing {
        retag(&ib, m, &acct.url, &project)?;
    }
    let machine = match existing {
        Some(m) => revive(out, &ib, m)?,
        None => create_box(out, &ib, &name, &acct, &project, &a)?,
    };
    match set_up(
        out,
        &ib,
        &machine,
        &name,
        &acct,
        &project,
        &a,
        &enrollment.token,
    ) {
        Ok(mount) => {
            out.block(&view::ready(out, &name, &project.name, &mount, a.cd));
            Ok(EXIT_OK)
        }
        Err(msg) => {
            out.error(&msg);
            out.note(&format!(
                "box '{name}' was kept; retry with `proj sandbox up --name {name}` or delete it with `proj sandbox rm {name}`"
            ));
            settle(out, &ib, &machine, &name, interactive);
            Ok(EXIT_FAIL)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn set_up(
    out: &Out,
    ib: &Instabox,
    machine: &Machine,
    name: &str,
    acct: &Account,
    project: &ProjectSummary,
    a: &UpArgs,
    token: &str,
) -> Result<String, String> {
    let probe = ib
        .exec(&machine.id, &ExecReq::shell(PROBE_CMD, 60))
        .map_err(|e| format!("cannot reach the box: {e}"))?;
    if !probe.ok() {
        return Err(exec_failure("reading the box user", &probe, &[]));
    }
    let (user, home) = parse_probe(&probe.stdout)?;
    let mount = resolve_mount(a.mount.as_deref(), &home, &project.name);
    let setup = Setup {
        box_name: name,
        version: env!("CARGO_PKG_VERSION"),
        server: &acct.url,
        project_spec: &project.id,
        user: &user,
        home: &home,
        mount: &mount,
        cd: a.cd,
    };
    provision(out, ib, &machine.id, &setup, token)?;
    Ok(mount)
}

// the box is kept after a failure; a person at a terminal may still delete or pause it
fn settle(out: &Out, ib: &Instabox, m: &Machine, name: &str, interactive: bool) {
    if !interactive {
        return;
    }
    let choice = ask_choice(out, name).unwrap_or(Choice::Keep);
    if let Err(e) = apply(out, ib, m, name, choice) {
        out.warn(&e.to_string());
    }
}

fn apply(
    out: &Out,
    ib: &Instabox,
    m: &Machine,
    name: &str,
    choice: Choice,
) -> Result<(), InstaError> {
    match choice {
        Choice::Delete => {
            let op = out.working("deleting the box", || ib.delete_machine(m))?;
            out.working("waiting for the box to go", || {
                ib.wait_operation(op, OP_LIMIT)
            })?;
            out.block(&view::line(out, Mark::Ok, &format!("deleted box {name}")));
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
    Ok(())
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
            Ok(r) if r.ok() => out.block(&view::line(
                out,
                Mark::Ok,
                "stopped proj in the box; the cloud removes its machine shortly after",
            )),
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
    apply(out, &ib, &m, name, choice)?;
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
    apply(out, &ib, &m, name, Choice::Delete)?;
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
        if let Err(e) = apply(out, &ib, m, &m.name, choice) {
            out.warn(&e.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "RestartSec=5",
            "RestartPreventExitStatus=2 3 4 6",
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
        let script = setup("/data/home/web", DEFAULT_URL, false).script();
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
            "$SUDO systemctl daemon-reload",
            "$SUDO systemctl enable --now proj-join.service",
            "$SUDO tee /etc/systemd/system/proj-join.service >/dev/null <<'PROJ_UNIT_EOF'",
        ] {
            assert!(l.contains(&want), "missing {want}\n{script}");
        }
        assert!(script.contains("command -v fusermount3"));
        assert!(script.contains("apt-get install -y -qq fuse3"));
        assert!(
            script.contains(r#"[ "$("$PROJ" --version 2>/dev/null || true)" != 'proj 0.3.0' ]"#)
        );
        assert!(script.contains(r#"mountpoint -q "$MOUNT""#));
        assert_eq!(script.matches("PROJ_UNIT_EOF").count(), 2);
        assert!(
            !script.contains("config set server"),
            "the default server needs no config"
        );
        assert!(!script.contains(".bashrc"), "no cd lines unless asked");
    }

    #[test]
    fn the_unit_text_is_embedded_whole_in_the_script() {
        let s = setup("/data/home/web", DEFAULT_URL, false);
        let script = s.script();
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
        let script = setup("/data/home/my web", DEFAULT_URL, true).script();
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
        for text in [s.script(), s.unit()] {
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
        assert_eq!(codes, [EXIT_USAGE, EXIT_ENV, EXIT_AUTH, EXIT_NO_MATCH]);
        assert!(!codes.contains(&EXIT_FAIL), "a plain failure is retried");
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
                .script()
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
}
