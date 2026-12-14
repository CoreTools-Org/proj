// who may run what on this machine: the local exec policy file and the decision every request goes through
use crate::crypto::{
    approvals::{Approvals, Standing},
    trust::{PeerKey, ensure_private_dir, read_private_text, write_atomic},
};
use crate::exec::pattern::{
    Analysis, NESTED_RULE, Pattern, PatternError, ResolvedProgram, shell_commands,
};
use crate::proto::{Name, RelPath, hs::Ceiling};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};
use toml::{Table, Value};

pub const POLICY_FILE: &str = "exec-policy.toml";
pub const VERSION: i64 = 1;
// the most output one job may keep
pub const RING_MAX: u64 = 64 << 20;
// the longest exact shell string an entry may hold, the same as a request may carry
pub const SHELL_MAX: usize = 32 << 10;
const PROMPT_TIMEOUT_MAX: Duration = Duration::from_secs(24 * 3600);
// the longest wall-clock limit a policy may set
pub const WALL_MAX: Duration = Duration::from_secs(30 * 24 * 3600);

// allow-all runs any command an approved editor sends; the deny rules still refuse argv commands, also
// inside the wrappers they recognise, and the simple commands a conservative lexer finds in a shell
// string, but variables, eval, aliases, scripts and any wrapper they do not know get past them there
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    Ask,
    AllowList,
    AllowAll,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::AllowList => "allow-list",
            Self::AllowAll => "allow-all",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "ask" => Some(Self::Ask),
            "allow-list" => Some(Self::AllowList),
            "allow-all" => Some(Self::AllowAll),
            _ => None,
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Limits {
    pub jobs: u32,
    pub jobs_per_caller: u32,
    pub spawns_per_min: u32,
    pub wall: Duration,
    pub ring: u64,
    pub cpu: Option<Duration>,
    pub mem: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            jobs: 4,
            jobs_per_caller: 2,
            spawns_per_min: 10,
            wall: Duration::from_secs(12 * 3600),
            ring: 8 << 20,
            cpu: None,
            mem: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EnvPolicy {
    // taken from the node's own environment
    pub pass: Vec<String>,
    // the variables a caller may set
    pub caller: Vec<String>,
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self {
            pass: crate::exec::env::EnvPolicy::standard().pass,
            caller: Vec::new(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CallerEntry {
    pub key: PeerKey,
    pub name: Option<Name>,
    // overrides the default mode when set
    pub mode: Option<Mode>,
    pub allow: Vec<Pattern>,
    pub deny: Vec<Pattern>,
    // exact literal shell strings
    pub shell: Vec<String>,
}

impl CallerEntry {
    fn new(key: PeerKey) -> Self {
        Self {
            key,
            name: None,
            mode: None,
            allow: Vec::new(),
            deny: Vec::new(),
            shell: Vec::new(),
        }
    }
}

// the lists of a caller's entry that take text
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum List {
    Allow,
    Deny,
    Shell,
}

impl List {
    pub fn word(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Shell => "shell",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Policy {
    pub mode: Mode,
    pub prompt_timeout: Duration,
    pub allow_root: bool,
    pub cwd_any: bool,
    pub limits: Limits,
    pub env: EnvPolicy,
    pub callers: Vec<CallerEntry>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            prompt_timeout: Duration::from_secs(120),
            allow_root: false,
            cwd_any: false,
            limits: Limits::default(),
            env: EnvPolicy::default(),
            callers: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub enum PolicyError {
    Io {
        path: PathBuf,
        err: io::Error,
    },
    Parse {
        path: PathBuf,
        key: Option<String>,
        msg: String,
    },
    Pattern {
        pattern: String,
        err: PatternError,
    },
    Invalid(String),
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, err } => write!(f, "{}: {err}", path.display()),
            Self::Parse {
                path,
                key: Some(k),
                msg,
            } => write!(f, "{}: key '{k}': {msg}", path.display()),
            Self::Parse {
                path,
                key: None,
                msg,
            } => write!(f, "{}: {msg}", path.display()),
            Self::Pattern { pattern, err } => write!(f, "pattern '{pattern}': {err}"),
            Self::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PolicyError {}

fn pattern(src: &str) -> Result<Pattern, PolicyError> {
    Pattern::parse(src).map_err(|err| PolicyError::Pattern {
        pattern: src.to_owned(),
        err,
    })
}

fn check_shell(s: &str) -> Result<(), String> {
    if s.trim().is_empty() {
        return Err("empty shell string".into());
    }
    if s.contains('\0') {
        return Err("shell strings cannot contain NUL".into());
    }
    if s.len() > SHELL_MAX {
        return Err(format!("shell string longer than {SHELL_MAX} bytes"));
    }
    Ok(())
}

fn check_env_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.contains(['=', '\0']) || s.chars().any(char::is_whitespace) {
        return Err(format!("'{s}' is not an environment variable name"));
    }
    Ok(())
}

// a caller may never set a refused name, so a glob that reaches one is a mistake in the file
fn check_caller_glob(s: &str) -> Result<(), String> {
    if crate::exec::env::glob_reaches_refused(s) {
        return Err(format!(
            "'{s}' would let a caller set a refused variable (such as PATH, HOME or a *_TOKEN); name the variables instead"
        ));
    }
    Ok(())
}

pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("'{s}' is not a duration (examples: 120s, 5m, 12h)"))?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        u => return Err(format!("unknown duration unit '{u}' (use s, m, h or d)")),
    };
    let secs = n
        .checked_mul(mult)
        .ok_or_else(|| format!("'{s}' is out of range"))?;
    if secs == 0 {
        return Err("a duration must be longer than zero".into());
    }
    Ok(Duration::from_secs(secs))
}

pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    for (unit, n) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if s.is_multiple_of(n) {
            return format!("{}{unit}", s / n);
        }
    }
    format!("{s}s")
}

pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("'{s}' is not a size (examples: 8M, 2G)"))?;
    let mult: u64 = match unit {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        u => return Err(format!("unknown size unit '{u}' (use K, M or G)")),
    };
    let b = n
        .checked_mul(mult)
        .ok_or_else(|| format!("'{s}' is out of range"))?;
    if b == 0 {
        return Err("a size must be larger than zero".into());
    }
    Ok(b)
}

pub fn format_size(b: u64) -> String {
    for (unit, n) in [("G", 1u64 << 30), ("M", 1 << 20), ("K", 1 << 10)] {
        if b.is_multiple_of(n) {
            return format!("{}{unit}", b / n);
        }
    }
    b.to_string()
}

// reads one file's keys, naming the file and the dotted key in every error
struct Reader<'a> {
    path: &'a Path,
    unknown: Vec<String>,
}

impl Reader<'_> {
    fn err(&self, key: &str, msg: impl Into<String>) -> PolicyError {
        PolicyError::Parse {
            path: self.path.to_path_buf(),
            key: Some(key.to_owned()),
            msg: msg.into(),
        }
    }

    fn note_unknown(&mut self, t: &Table, known: &[&str], prefix: &str) {
        for k in t.keys().filter(|k| !known.contains(&k.as_str())) {
            self.unknown.push(format!("{prefix}{k}"));
        }
    }

    fn string(&self, v: &Value, key: &str) -> Result<String, PolicyError> {
        v.as_str()
            .map(str::to_owned)
            .ok_or_else(|| self.err(key, "expected a string"))
    }

    fn boolean(&self, v: &Value, key: &str) -> Result<bool, PolicyError> {
        v.as_bool()
            .ok_or_else(|| self.err(key, "expected true or false"))
    }

    fn count(&self, v: &Value, key: &str) -> Result<u32, PolicyError> {
        v.as_integer()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| self.err(key, "expected a whole number above zero"))
    }

    fn strings(&self, v: &Value, key: &str) -> Result<Vec<String>, PolicyError> {
        let arr = v
            .as_array()
            .ok_or_else(|| self.err(key, "expected a list of strings"))?;
        arr.iter()
            .enumerate()
            .map(|(i, x)| self.string(x, &format!("{key}[{i}]")))
            .collect()
    }

    fn duration(&self, v: &Value, key: &str) -> Result<Duration, PolicyError> {
        parse_duration(&self.string(v, key)?).map_err(|m| self.err(key, m))
    }

    fn table<'v>(&self, v: &'v Value, key: &str) -> Result<&'v Table, PolicyError> {
        v.as_table()
            .ok_or_else(|| self.err(key, "expected a table"))
    }

    fn limits(&mut self, t: &Table) -> Result<Limits, PolicyError> {
        self.note_unknown(
            t,
            &[
                "jobs",
                "jobs_per_caller",
                "spawns_per_min",
                "wall",
                "ring",
                "cpu",
                "mem",
            ],
            "limits.",
        );
        let mut l = Limits::default();
        if let Some(v) = t.get("jobs") {
            l.jobs = self.count(v, "limits.jobs")?;
        }
        if let Some(v) = t.get("jobs_per_caller") {
            l.jobs_per_caller = self.count(v, "limits.jobs_per_caller")?;
        }
        if let Some(v) = t.get("spawns_per_min") {
            l.spawns_per_min = self.count(v, "limits.spawns_per_min")?;
        }
        if let Some(v) = t.get("wall") {
            l.wall = self.duration(v, "limits.wall")?;
            if l.wall > WALL_MAX {
                return Err(self.err(
                    "limits.wall",
                    format!("at most {}", format_duration(WALL_MAX)),
                ));
            }
        }
        if let Some(v) = t.get("ring") {
            let s = self.string(v, "limits.ring")?;
            l.ring = parse_size(&s).map_err(|m| self.err("limits.ring", m))?;
            if l.ring > RING_MAX {
                return Err(self.err("limits.ring", format!("at most {}", format_size(RING_MAX))));
            }
        }
        if let Some(v) = t.get("cpu") {
            let s = self.string(v, "limits.cpu")?;
            l.cpu = if s.is_empty() {
                None
            } else {
                Some(parse_duration(&s).map_err(|m| self.err("limits.cpu", m))?)
            };
        }
        if let Some(v) = t.get("mem") {
            let s = self.string(v, "limits.mem")?;
            l.mem = if s.is_empty() {
                None
            } else {
                Some(parse_size(&s).map_err(|m| self.err("limits.mem", m))?)
            };
        }
        Ok(l)
    }

    fn env(&mut self, t: &Table) -> Result<EnvPolicy, PolicyError> {
        self.note_unknown(t, &["pass", "caller"], "env.");
        let mut e = EnvPolicy::default();
        for (key, slot) in [("pass", &mut e.pass), ("caller", &mut e.caller)] {
            if let Some(v) = t.get(key) {
                let dotted = format!("env.{key}");
                let list = self.strings(v, &dotted)?;
                for (i, n) in list.iter().enumerate() {
                    check_env_name(n)
                        .and_then(|()| match key {
                            "caller" => check_caller_glob(n),
                            _ => Ok(()),
                        })
                        .map_err(|m| self.err(&format!("{dotted}[{i}]"), m))?;
                }
                *slot = list;
            }
        }
        Ok(e)
    }

    fn patterns(&self, v: &Value, key: &str) -> Result<Vec<Pattern>, PolicyError> {
        self.strings(v, key)?
            .iter()
            .enumerate()
            .map(|(i, s)| {
                Pattern::parse(s)
                    .map_err(|e| self.err(&format!("{key}[{i}]"), format!("'{s}': {e}")))
            })
            .collect()
    }

    fn caller(&mut self, t: &Table, at: &str) -> Result<CallerEntry, PolicyError> {
        self.note_unknown(
            t,
            &["key", "name", "mode", "allow", "deny", "shell"],
            &format!("{at}."),
        );
        let kk = format!("{at}.key");
        let raw = t
            .get("key")
            .ok_or_else(|| self.err(&kk, "missing"))
            .and_then(|v| self.string(v, &kk))?;
        let key = PeerKey::from_b64(&raw).ok_or_else(|| self.err(&kk, "not a key id"))?;
        let mut c = CallerEntry::new(key);
        if let Some(v) = t.get("name") {
            let k = format!("{at}.name");
            let s = self.string(v, &k)?;
            c.name = Some(Name::new(&s).map_err(|e| self.err(&k, e.to_string()))?);
        }
        if let Some(v) = t.get("mode") {
            let k = format!("{at}.mode");
            let s = self.string(v, &k)?;
            c.mode = Some(
                Mode::parse(&s)
                    .ok_or_else(|| self.err(&k, "expected off, ask, allow-list or allow-all"))?,
            );
        }
        if let Some(v) = t.get("allow") {
            c.allow = self.patterns(v, &format!("{at}.allow"))?;
        }
        if let Some(v) = t.get("deny") {
            c.deny = self.patterns(v, &format!("{at}.deny"))?;
        }
        if let Some(v) = t.get("shell") {
            let k = format!("{at}.shell");
            c.shell = self.strings(v, &k)?;
            for (i, s) in c.shell.iter().enumerate() {
                check_shell(s).map_err(|m| self.err(&format!("{k}[{i}]"), m))?;
            }
        }
        Ok(c)
    }
}

const TOP: &[&str] = &[
    "version",
    "mode",
    "prompt_timeout",
    "allow_root",
    "cwd_any",
    "limits",
    "env",
    "caller",
];

#[derive(Clone, Debug)]
pub struct Loaded {
    pub policy: Policy,
    pub warnings: Vec<String>,
}

fn brief(e: &toml::de::Error) -> String {
    let text = e.to_string();
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    match (lines.first(), lines.last()) {
        (Some(a), Some(b)) if a != b => format!("{a}: {b}"),
        (Some(a), _) => (*a).to_owned(),
        _ => "invalid toml".into(),
    }
}

fn toml_str(s: &str) -> String {
    Value::String(s.to_owned()).to_string()
}

fn toml_list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let v: Vec<String> = items.map(toml_str).collect();
    format!("[{}]", v.join(", "))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModeSource {
    Default,
    Caller,
}

// what a granted prompt asks to keep for the caller
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Remember {
    Allow(Pattern),
    Shell(String),
}

impl Policy {
    // a parse error names the file and the key; unknown keys come back as warnings
    pub fn parse(text: &str, origin: &Path) -> Result<Loaded, PolicyError> {
        let table: Table = toml::from_str(text).map_err(|e| PolicyError::Parse {
            path: origin.to_path_buf(),
            key: None,
            msg: brief(&e),
        })?;
        let mut r = Reader {
            path: origin,
            unknown: Vec::new(),
        };
        r.note_unknown(&table, TOP, "");
        let mut p = Policy::default();
        if let Some(v) = table.get("version") {
            match v.as_integer() {
                Some(VERSION) => {}
                Some(n) => {
                    return Err(r.err(
                        "version",
                        format!("version {n} is not supported (expected {VERSION})"),
                    ));
                }
                None => return Err(r.err("version", "expected a whole number")),
            }
        }
        if let Some(v) = table.get("mode") {
            let s = r.string(v, "mode")?;
            p.mode = Mode::parse(&s)
                .ok_or_else(|| r.err("mode", "expected off, ask, allow-list or allow-all"))?;
        }
        if let Some(v) = table.get("prompt_timeout") {
            p.prompt_timeout = r.duration(v, "prompt_timeout")?;
            if p.prompt_timeout > PROMPT_TIMEOUT_MAX {
                return Err(r.err("prompt_timeout", "at most 1d"));
            }
        }
        if let Some(v) = table.get("allow_root") {
            p.allow_root = r.boolean(v, "allow_root")?;
        }
        if let Some(v) = table.get("cwd_any") {
            p.cwd_any = r.boolean(v, "cwd_any")?;
        }
        if let Some(v) = table.get("limits") {
            let t = r.table(v, "limits")?;
            p.limits = r.limits(t)?;
        }
        if let Some(v) = table.get("env") {
            let t = r.table(v, "env")?;
            p.env = r.env(t)?;
        }
        if let Some(v) = table.get("caller") {
            let arr = v
                .as_array()
                .ok_or_else(|| r.err("caller", "expected [[caller]] entries"))?;
            for (i, e) in arr.iter().enumerate() {
                let at = format!("caller[{i}]");
                let t = r.table(e, &at)?;
                let c = r.caller(t, &at)?;
                if p.callers.iter().any(|x| x.key == c.key) {
                    return Err(r.err(&format!("{at}.key"), "this key already has an entry"));
                }
                p.callers.push(c);
            }
        }
        let warnings = r
            .unknown
            .iter()
            .map(|k| format!("{}: unknown key '{k}' ignored", origin.display()))
            .collect();
        Ok(Loaded {
            policy: p,
            warnings,
        })
    }

    pub fn render(&self) -> String {
        let mut o = String::new();
        let l = &self.limits;
        o.push_str(&format!("version = {VERSION}\n"));
        o.push_str(&format!("mode = {}\n", toml_str(self.mode.word())));
        o.push_str(&format!(
            "prompt_timeout = {}\n",
            toml_str(&format_duration(self.prompt_timeout))
        ));
        o.push_str(&format!("allow_root = {}\n", self.allow_root));
        o.push_str(&format!("cwd_any = {}\n", self.cwd_any));
        o.push_str("\n[limits]\n");
        o.push_str(&format!("jobs = {}\n", l.jobs));
        o.push_str(&format!("jobs_per_caller = {}\n", l.jobs_per_caller));
        o.push_str(&format!("spawns_per_min = {}\n", l.spawns_per_min));
        o.push_str(&format!("wall = {}\n", toml_str(&format_duration(l.wall))));
        o.push_str(&format!("ring = {}\n", toml_str(&format_size(l.ring))));
        o.push_str(&format!(
            "cpu = {}\n",
            toml_str(&l.cpu.map(format_duration).unwrap_or_default())
        ));
        o.push_str(&format!(
            "mem = {}\n",
            toml_str(&l.mem.map(format_size).unwrap_or_default())
        ));
        o.push_str("\n[env]\n");
        o.push_str(&format!(
            "pass = {}\n",
            toml_list(self.env.pass.iter().map(String::as_str))
        ));
        o.push_str(&format!(
            "caller = {}\n",
            toml_list(self.env.caller.iter().map(String::as_str))
        ));
        for c in &self.callers {
            o.push_str("\n[[caller]]\n");
            o.push_str(&format!("key = {}\n", toml_str(&c.key.to_b64())));
            if let Some(n) = &c.name {
                o.push_str(&format!("name = {}\n", toml_str(n.as_str())));
            }
            if let Some(m) = c.mode {
                o.push_str(&format!("mode = {}\n", toml_str(m.word())));
            }
            o.push_str(&format!(
                "allow = {}\n",
                toml_list(c.allow.iter().map(Pattern::as_str))
            ));
            o.push_str(&format!(
                "deny = {}\n",
                toml_list(c.deny.iter().map(Pattern::as_str))
            ));
            o.push_str(&format!(
                "shell = {}\n",
                toml_list(c.shell.iter().map(String::as_str))
            ));
        }
        o
    }

    pub fn caller(&self, key: &PeerKey) -> Option<&CallerEntry> {
        self.callers.iter().find(|c| c.key == *key)
    }

    fn entry(&mut self, key: PeerKey) -> &mut CallerEntry {
        if let Some(i) = self.callers.iter().position(|c| c.key == key) {
            return &mut self.callers[i];
        }
        self.callers.push(CallerEntry::new(key));
        self.callers.last_mut().expect("an entry was just pushed")
    }

    pub fn effective_mode(&self, key: &PeerKey) -> (Mode, ModeSource) {
        match self.caller(key).and_then(|c| c.mode) {
            Some(m) => (m, ModeSource::Caller),
            None => (self.mode, ModeSource::Default),
        }
    }

    // the default mode, or one caller's override
    pub fn set_mode(&mut self, caller: Option<PeerKey>, mode: Mode) {
        match caller {
            None => self.mode = mode,
            Some(k) => self.entry(k).mode = Some(mode),
        }
    }

    pub fn set_name(&mut self, caller: PeerKey, name: Name) {
        self.entry(caller).name = Some(name);
    }

    // true when the pattern was new
    pub fn allow(&mut self, caller: PeerKey, src: &str) -> Result<bool, PolicyError> {
        let p = pattern(src)?;
        let list = &mut self.entry(caller).allow;
        Ok(push_new(list, p))
    }

    pub fn deny(&mut self, caller: PeerKey, src: &str) -> Result<bool, PolicyError> {
        let p = pattern(src)?;
        let list = &mut self.entry(caller).deny;
        Ok(push_new(list, p))
    }

    pub fn shell(&mut self, caller: PeerKey, literal: &str) -> Result<bool, PolicyError> {
        check_shell(literal).map_err(PolicyError::Invalid)?;
        let list = &mut self.entry(caller).shell;
        Ok(push_new(list, literal.to_owned()))
    }

    // the lists of a caller that hold this text; a pattern may be on the allow and the deny list at once
    pub fn lists_with(&self, caller: &PeerKey, text: &str) -> Vec<List> {
        let Some(c) = self.caller(caller) else {
            return Vec::new();
        };
        let mut v = Vec::new();
        if c.allow.iter().any(|p| p.as_str() == text) {
            v.push(List::Allow);
        }
        if c.deny.iter().any(|p| p.as_str() == text) {
            v.push(List::Deny);
        }
        if c.shell.iter().any(|x| x == text) {
            v.push(List::Shell);
        }
        v
    }

    // drops the text from one list of a caller and leaves it in the others; true when it was there
    pub fn remove_from(&mut self, caller: &PeerKey, list: List, text: &str) -> bool {
        let Some(c) = self.callers.iter_mut().find(|c| c.key == *caller) else {
            return false;
        };
        let before = c.allow.len() + c.deny.len() + c.shell.len();
        match list {
            List::Allow => c.allow.retain(|p| p.as_str() != text),
            List::Deny => c.deny.retain(|p| p.as_str() != text),
            List::Shell => c.shell.retain(|x| x != text),
        }
        before != c.allow.len() + c.deny.len() + c.shell.len()
    }

    // drops one pattern or shell string from every list of a caller that holds it, or the whole entry without one
    pub fn remove(&mut self, caller: &PeerKey, what: Option<&str>) -> bool {
        let Some(i) = self.callers.iter().position(|c| c.key == *caller) else {
            return false;
        };
        let Some(s) = what else {
            self.callers.remove(i);
            return true;
        };
        let c = &mut self.callers[i];
        let before = c.allow.len() + c.deny.len() + c.shell.len();
        c.allow.retain(|p| p.as_str() != s);
        c.deny.retain(|p| p.as_str() != s);
        c.shell.retain(|x| x != s);
        before != c.allow.len() + c.deny.len() + c.shell.len()
    }

    // the sandbox default: approved editors run anything, with no prompt; the creator is named so a roster flag cannot shut it out
    pub fn init_sandbox(
        &mut self,
        creator: Option<(PeerKey, Option<Name>)>,
        box_user_is_root: bool,
    ) {
        self.mode = Mode::AllowAll;
        self.allow_root = box_user_is_root;
        if let Some((key, name)) = creator {
            let e = self.entry(key);
            e.mode = Some(Mode::AllowAll);
            if name.is_some() {
                e.name = name;
            }
        }
    }

    // keeps what a granted prompt asked for; in ask mode the caller moves to allow-list so the remembered command stops prompting
    pub fn remember(
        &mut self,
        caller: PeerKey,
        name: Option<Name>,
        what: &Remember,
    ) -> Result<bool, PolicyError> {
        if let Remember::Shell(s) = what {
            check_shell(s).map_err(PolicyError::Invalid)?;
        }
        let asks = self.effective_mode(&caller).0 == Mode::Ask;
        let e = self.entry(caller);
        if e.name.is_none() {
            e.name = name;
        }
        if asks {
            e.mode = Some(Mode::AllowList);
        }
        Ok(match what {
            Remember::Allow(p) => push_new(&mut e.allow, p.clone()),
            Remember::Shell(s) => push_new(&mut e.shell, s.clone()),
        })
    }

    // the limits a job runs with: what the caller asked for, capped by the policy
    pub fn job_limits(&self, asked: &ReqLimits) -> JobLimits {
        let l = &self.limits;
        let cap = |a: Option<u64>, max: Option<u64>| match (a, max) {
            (Some(a), Some(m)) => Some(a.min(m)),
            (a, m) => a.or(m),
        };
        JobLimits {
            wall: asked
                .wall_s
                .map(|s| Duration::from_secs(u64::from(s)).min(l.wall))
                .unwrap_or(l.wall)
                .min(WALL_MAX),
            cpu: cap(asked.cpu_s.map(u64::from), l.cpu.map(|d| d.as_secs()))
                .map(Duration::from_secs),
            mem: cap(asked.mem, l.mem),
            ring: asked.ring.map(u64::from).unwrap_or(l.ring).min(l.ring),
        }
    }

    // the policy layer alone (modes, deny and allow lists) for `proj exec policy test`
    pub fn test(
        &self,
        caller: &PeerKey,
        cmd: &Cmd,
        program: Option<&ResolvedProgram>,
        interactive: bool,
    ) -> Explanation {
        let (mode, source) = self.effective_mode(caller);
        if mode == Mode::Off {
            return Explanation::deny(DenyReason::Mode, Because::Mode { mode, source });
        }
        commands(self, caller, cmd, program, mode, source, interactive)
    }
}

fn push_new<T: PartialEq>(list: &mut Vec<T>, x: T) -> bool {
    if list.contains(&x) {
        return false;
    }
    list.push(x);
    true
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JobLimits {
    pub wall: Duration,
    pub cpu: Option<Duration>,
    pub mem: Option<u64>,
    pub ring: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct ReqLimits {
    pub wall_s: Option<u32>,
    pub cpu_s: Option<u32>,
    pub mem: Option<u64>,
    pub ring: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Cmd {
    Argv(Vec<String>),
    Shell(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Cwd {
    Project(RelPath),
    Abs(String),
    Home,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub caller_key: PeerKey,
    pub caller_name: Name,
    pub cmd: Cmd,
    // argv[0] as this node resolved it with its own PATH; None for a shell request or a program not found
    pub program: Option<ResolvedProgram>,
    pub cwd: Cwd,
    // names only; values never reach the policy
    pub env: Vec<String>,
    pub pty: bool,
    // the caller may send the job input while it runs
    pub stdin: bool,
    pub limits: ReqLimits,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admission {
    Denied,
    Approved(Ceiling),
    Unknown,
}

// the host-local approvals store as the decision sees it
pub trait ApprovalsView {
    fn admission(&self, key: &PeerKey) -> Admission;
}

impl ApprovalsView for Approvals {
    fn admission(&self, key: &PeerKey) -> Admission {
        match self.standing(key) {
            Standing::Denied(_) => Admission::Denied,
            Standing::Approved(a) => Admission::Approved(a.ceiling),
            Standing::Unknown => Admission::Unknown,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RosterMember {
    pub role: Ceiling,
    pub ephemeral: bool,
    pub scoped: bool,
}

// the server roster of a relay or cloud project; it can only remove keys, lower roles and flag callers
pub trait RosterView {
    fn member(&self, key: &PeerKey) -> Option<RosterMember>;
}

// a lan session has no roster
pub struct NoRoster;

impl RosterView for NoRoster {
    fn member(&self, _key: &PeerKey) -> Option<RosterMember> {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Lan,
    Relay,
    Cloud,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Load {
    pub jobs: u32,
    pub caller_jobs: u32,
    pub caller_spawns_last_min: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Context {
    pub transport: Transport,
    // a tui, app or line-protocol front end that can answer a prompt
    pub interactive: bool,
    pub node_is_root: bool,
    pub load: Load,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AskReason {
    Mode,
    NoMatch,
    Shell,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DenyReason {
    Viewer,
    Denied,
    NotApproved,
    Ephemeral,
    Mode,
    Pattern,
    Root,
    Cwd,
    Limit,
    // the prompt was rejected or not answered in time
    Rejected,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Decision {
    Run { remember: Option<Remember> },
    Ask { reason: AskReason },
    Deny { reason: DenyReason },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LimitHit {
    Jobs,
    CallerJobs,
    Spawns,
    Wall,
    Cpu,
    Mem,
    Ring,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Because {
    KeyDenied,
    NotApproved,
    NotOnRoster,
    Viewer,
    Ephemeral,
    Scoped,
    Root,
    Cwd,
    Limit(LimitHit),
    Mode { mode: Mode, source: ModeSource },
    EmptyArgv,
    BuiltinDeny(&'static str),
    DenyPattern(String),
    Allow(String),
    Shell(String),
    NoMatch,
    ShellUnlisted,
    Prompt,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Explanation {
    pub decision: Decision,
    pub because: Because,
}

impl Explanation {
    fn deny(reason: DenyReason, because: Because) -> Self {
        Self {
            decision: Decision::Deny { reason },
            because,
        }
    }

    fn run(because: Because) -> Self {
        Self {
            decision: Decision::Run { remember: None },
            because,
        }
    }

    fn ask(reason: AskReason, because: Because) -> Self {
        Self {
            decision: Decision::Ask { reason },
            because,
        }
    }
}

impl fmt::Display for Explanation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let verdict = match &self.decision {
            Decision::Run { .. } => "run",
            Decision::Ask { .. } => "ask",
            Decision::Deny { .. } => "deny",
        };
        let why = match &self.because {
            Because::KeyDenied => "the caller's key is denied".to_owned(),
            Because::NotApproved => "the caller's key is not approved on this machine".to_owned(),
            Because::NotOnRoster => "the caller is not on the project's roster".to_owned(),
            Because::Viewer => "the caller's effective role is viewer".to_owned(),
            Because::Ephemeral => {
                "the roster flags the caller as ephemeral and no [[caller]] entry names it"
                    .to_owned()
            }
            Because::Scoped => {
                "the roster flags the caller as scoped and no [[caller]] entry names it".to_owned()
            }
            Because::Root => "this node runs as root and allow_root is false".to_owned(),
            Because::Cwd => "a working directory outside the project needs cwd_any".to_owned(),
            Because::Limit(h) => format!("over the {} limit", limit_word(*h)),
            Because::Mode { mode, source } => format!(
                "mode {mode} ({})",
                match source {
                    ModeSource::Default => "default",
                    ModeSource::Caller => "this caller's entry",
                }
            ),
            Because::EmptyArgv => "the command is empty".to_owned(),
            Because::BuiltinDeny(r) => format!("built-in deny rule '{r}'"),
            Because::DenyPattern(p) => format!("deny pattern '{p}'"),
            Because::Allow(p) => format!("allow pattern '{p}'"),
            Because::Shell(s) => format!("exact shell entry '{s}'"),
            Because::NoMatch => "no allow pattern matches".to_owned(),
            Because::ShellUnlisted => "the shell string is not an exact shell entry".to_owned(),
            Because::Prompt => "answered at the prompt".to_owned(),
        };
        write!(f, "{verdict}: {why}")
    }
}

fn limit_word(h: LimitHit) -> &'static str {
    match h {
        LimitHit::Jobs => "jobs",
        LimitHit::CallerJobs => "jobs_per_caller",
        LimitHit::Spawns => "spawns_per_min",
        LimitHit::Wall => "wall",
        LimitHit::Cpu => "cpu",
        LimitHit::Mem => "mem",
        LimitHit::Ring => "ring",
    }
}

fn over_limit(p: &Policy, req: &ReqLimits, load: &Load) -> Option<LimitHit> {
    let l = &p.limits;
    if load.jobs >= l.jobs {
        return Some(LimitHit::Jobs);
    }
    if load.caller_jobs >= l.jobs_per_caller {
        return Some(LimitHit::CallerJobs);
    }
    if load.caller_spawns_last_min >= l.spawns_per_min {
        return Some(LimitHit::Spawns);
    }
    if req.wall_s.is_some_and(|s| u64::from(s) > l.wall.as_secs()) {
        return Some(LimitHit::Wall);
    }
    if let (Some(a), Some(m)) = (req.cpu_s, l.cpu)
        && u64::from(a) > m.as_secs()
    {
        return Some(LimitHit::Cpu);
    }
    if let (Some(a), Some(m)) = (req.mem, l.mem)
        && a > m
    {
        return Some(LimitHit::Mem);
    }
    if req.ring.is_some_and(|r| u64::from(r) > l.ring) {
        return Some(LimitHit::Ring);
    }
    None
}

// deny rules, then the mode; shared by `decide` and `test`
fn commands(
    p: &Policy,
    caller: &PeerKey,
    cmd: &Cmd,
    program: Option<&ResolvedProgram>,
    mode: Mode,
    source: ModeSource,
    interactive: bool,
) -> Explanation {
    let entry = p.caller(caller);
    let listed = |r: AskReason, b: Because| {
        if interactive {
            Explanation::ask(r, b)
        } else {
            Explanation::deny(DenyReason::Pattern, b)
        }
    };
    let denied = |argv: &[String], seen: &[&ResolvedProgram]| {
        let found: Vec<Analysis> = seen.iter().map(|r| Analysis::of(argv, r)).collect();
        if let Some(rule) = found.iter().find_map(Analysis::builtin_deny) {
            return Some(Explanation::deny(
                DenyReason::Pattern,
                Because::BuiltinDeny(rule),
            ));
        }
        let d = entry
            .into_iter()
            .flat_map(|e| e.deny.iter())
            .find(|d| found.iter().any(|a| a.denied_by(d)))?;
        Some(Explanation::deny(
            DenyReason::Pattern,
            Because::DenyPattern(d.as_str().to_owned()),
        ))
    };
    match cmd {
        Cmd::Shell(s) => {
            let windows = program.map_or(cfg!(windows), ResolvedProgram::windows);
            let Ok(found) = shell_commands(s) else {
                return Explanation::deny(DenyReason::Pattern, Because::BuiltinDeny(NESTED_RULE));
            };
            for argv in found {
                let written = ResolvedProgram::unresolved(&argv[0], windows);
                if let Some(no) = denied(&argv, &[&written]) {
                    return no;
                }
            }
            match mode {
                Mode::AllowAll => Explanation::run(Because::Mode { mode, source }),
                Mode::Ask => Explanation::ask(AskReason::Mode, Because::Mode { mode, source }),
                Mode::Off => Explanation::deny(DenyReason::Mode, Because::Mode { mode, source }),
                Mode::AllowList => match entry.and_then(|e| e.shell.iter().find(|x| *x == s)) {
                    Some(x) => Explanation::run(Because::Shell(x.clone())),
                    None => listed(AskReason::Shell, Because::ShellUnlisted),
                },
            }
        }
        Cmd::Argv(argv) => {
            let Some(first) = argv.first() else {
                return Explanation::deny(DenyReason::Pattern, Because::EmptyArgv);
            };
            let windows = program.map_or(cfg!(windows), ResolvedProgram::windows);
            let written = ResolvedProgram::unresolved(first, windows);
            // a deny rule hits on the resolved program and on argv[0] as written
            let seen: Vec<&ResolvedProgram> = program.into_iter().chain([&written]).collect();
            if let Some(no) = denied(argv, &seen) {
                return no;
            }
            match mode {
                Mode::AllowAll => Explanation::run(Because::Mode { mode, source }),
                Mode::Ask => Explanation::ask(AskReason::Mode, Because::Mode { mode, source }),
                Mode::Off => Explanation::deny(DenyReason::Mode, Because::Mode { mode, source }),
                Mode::AllowList => {
                    let hit =
                        program.and_then(|r| entry?.allow.iter().find(|a| a.matches(argv, r)));
                    match hit {
                        Some(a) => Explanation::run(Because::Allow(a.as_str().to_owned())),
                        None => listed(AskReason::NoMatch, Because::NoMatch),
                    }
                }
            }
        }
    }
}

// the decision order: approval, effective role, roster flags, node rules, deny rules, then the mode
pub fn explain(
    policy: &Policy,
    req: &Request,
    approvals: &dyn ApprovalsView,
    roster: &dyn RosterView,
    ctx: &Context,
) -> Explanation {
    let key = &req.caller_key;
    let ceiling = match approvals.admission(key) {
        Admission::Denied => return Explanation::deny(DenyReason::Denied, Because::KeyDenied),
        Admission::Unknown => {
            return Explanation::deny(DenyReason::NotApproved, Because::NotApproved);
        }
        Admission::Approved(c) => c,
    };
    let (role, flags) = match ctx.transport {
        Transport::Lan => (ceiling, None),
        Transport::Relay | Transport::Cloud => match roster.member(key) {
            Some(m) => (m.role.min(ceiling), Some(m)),
            None => return Explanation::deny(DenyReason::NotApproved, Because::NotOnRoster),
        },
    };
    if role < Ceiling::Editor {
        return Explanation::deny(DenyReason::Viewer, Because::Viewer);
    }
    if let Some(m) = flags
        && (m.ephemeral || m.scoped)
        && policy.caller(key).is_none()
    {
        let b = if m.ephemeral {
            Because::Ephemeral
        } else {
            Because::Scoped
        };
        return Explanation::deny(DenyReason::Ephemeral, b);
    }
    if ctx.node_is_root && !policy.allow_root {
        return Explanation::deny(DenyReason::Root, Because::Root);
    }
    let (mode, source) = policy.effective_mode(key);
    if mode == Mode::Off {
        return Explanation::deny(DenyReason::Mode, Because::Mode { mode, source });
    }
    if matches!(req.cwd, Cwd::Abs(_) | Cwd::Home) && !policy.cwd_any {
        return Explanation::deny(DenyReason::Cwd, Because::Cwd);
    }
    if let Some(hit) = over_limit(policy, &req.limits, &ctx.load) {
        return Explanation::deny(DenyReason::Limit, Because::Limit(hit));
    }
    commands(
        policy,
        key,
        &req.cmd,
        req.program.as_ref(),
        mode,
        source,
        ctx.interactive,
    )
}

pub fn decide(
    policy: &Policy,
    req: &Request,
    approvals: &dyn ApprovalsView,
    roster: &dyn RosterView,
    ctx: &Context,
) -> Decision {
    explain(policy, req, approvals, roster, ctx).decision
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reply {
    // `a`
    Allow,
    // `A`: allow and keep an exact literal pattern for this caller
    AllowRemember,
    // `r`
    Reject,
    // `d`: the node also adds the key to the deny set
    RejectForever,
    Timeout,
}

// the outcome of a prompt; a remembered pattern is the exact literal command, never a wildcard
pub fn answer(req: &Request, reply: Reply) -> Decision {
    match reply {
        Reply::Allow => Decision::Run { remember: None },
        Reply::AllowRemember => Decision::Run {
            remember: remembered(req),
        },
        Reply::Reject | Reply::Timeout => Decision::Deny {
            reason: DenyReason::Rejected,
        },
        Reply::RejectForever => Decision::Deny {
            reason: DenyReason::Denied,
        },
    }
}

fn remembered(req: &Request) -> Option<Remember> {
    match &req.cmd {
        Cmd::Shell(s) => check_shell(s).is_ok().then(|| Remember::Shell(s.clone())),
        Cmd::Argv(argv) => {
            let program = req.program.as_ref()?;
            Pattern::literal(argv, program).ok().map(Remember::Allow)
        }
    }
}

// whether this process runs with root rights, for `init_sandbox` and `Context::node_is_root`
pub fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        rustix::process::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

// what identifies one version of the policy file: any write, rename or permission change alters it
#[derive(Clone, PartialEq, Eq, Debug)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64, u32, u32),
}

impl Stamp {
    fn of(path: &Path) -> io::Result<Self> {
        let m = std::fs::symlink_metadata(path)?;
        Ok(Self {
            len: m.len(),
            modified: m.modified().ok(),
            #[cfg(unix)]
            unix: {
                use std::os::unix::fs::MetadataExt;
                (
                    m.dev(),
                    m.ino(),
                    m.ctime(),
                    m.ctime_nsec(),
                    m.mode(),
                    m.uid(),
                )
            },
        })
    }
}

// the policy file in a config dir; every edit reads it fresh, validates and replaces it atomically. a
// parse is kept while the file's stamp is unchanged, so a request or beacon does not parse it again
pub struct PolicyStore {
    dir: PathBuf,
    parsed: Mutex<Option<(Stamp, Loaded)>>,
}

impl PolicyStore {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            dir: config_dir.to_path_buf(),
            parsed: Mutex::new(None),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(POLICY_FILE)
    }

    fn io(&self, err: io::Error) -> PolicyError {
        PolicyError::Io {
            path: self.path(),
            err,
        }
    }

    // a missing file is the default policy; a file others can read is refused
    pub fn load(&self) -> Result<Loaded, PolicyError> {
        let path = self.path();
        let stamp = Stamp::of(&path).ok();
        if let Some(st) = &stamp
            && let Some((had, l)) = &*crate::sys::lock(&self.parsed)
            && had == st
        {
            return Ok(l.clone());
        }
        let loaded = match read_private_text(&path, POLICY_FILE).map_err(|e| self.io(e))? {
            Some(text) => Policy::parse(&text, &path)?,
            None => Loaded {
                policy: Policy::default(),
                warnings: Vec::new(),
            },
        };
        *crate::sys::lock(&self.parsed) = stamp.map(|st| (st, loaded.clone()));
        Ok(loaded)
    }

    pub fn show(&self) -> Result<String, PolicyError> {
        Ok(self.load()?.policy.render())
    }

    // a file the reader would refuse is never written
    pub fn save(&self, p: &Policy) -> Result<(), PolicyError> {
        let text = p.render();
        Policy::parse(&text, &self.path())?;
        ensure_private_dir(&self.dir).map_err(|e| self.io(e))?;
        write_atomic(&self.dir, POLICY_FILE, text.as_bytes()).map_err(|e| self.io(e))
    }

    pub fn edit<T>(
        &self,
        f: impl FnOnce(&mut Policy) -> Result<T, PolicyError>,
    ) -> Result<T, PolicyError> {
        let mut p = self.load()?.policy;
        let out = f(&mut p)?;
        self.save(&p)?;
        Ok(out)
    }

    pub fn set_mode(&self, caller: Option<PeerKey>, mode: Mode) -> Result<(), PolicyError> {
        self.edit(|p| {
            p.set_mode(caller, mode);
            Ok(())
        })
    }

    pub fn set_name(&self, caller: PeerKey, name: Name) -> Result<(), PolicyError> {
        self.edit(|p| {
            p.set_name(caller, name);
            Ok(())
        })
    }

    pub fn allow(&self, caller: PeerKey, pattern: &str) -> Result<bool, PolicyError> {
        self.edit(|p| p.allow(caller, pattern))
    }

    pub fn deny(&self, caller: PeerKey, pattern: &str) -> Result<bool, PolicyError> {
        self.edit(|p| p.deny(caller, pattern))
    }

    pub fn shell(&self, caller: PeerKey, literal: &str) -> Result<bool, PolicyError> {
        self.edit(|p| p.shell(caller, literal))
    }

    pub fn remove_from(
        &self,
        caller: &PeerKey,
        list: List,
        text: &str,
    ) -> Result<bool, PolicyError> {
        self.edit(|p| Ok(p.remove_from(caller, list, text)))
    }

    pub fn remove(&self, caller: &PeerKey, what: Option<&str>) -> Result<bool, PolicyError> {
        self.edit(|p| Ok(p.remove(caller, what)))
    }

    pub fn init_sandbox(
        &self,
        creator: Option<(PeerKey, Option<Name>)>,
        box_user_is_root: bool,
    ) -> Result<(), PolicyError> {
        self.edit(|p| {
            p.init_sandbox(creator, box_user_is_root);
            Ok(())
        })
    }

    pub fn remember(
        &self,
        caller: PeerKey,
        name: Option<Name>,
        what: &Remember,
    ) -> Result<bool, PolicyError> {
        self.edit(|p| p.remember(caller, name, what))
    }

    pub fn test(
        &self,
        caller: &PeerKey,
        cmd: &Cmd,
        program: Option<&ResolvedProgram>,
        interactive: bool,
    ) -> Result<Explanation, PolicyError> {
        Ok(self.load()?.policy.test(caller, cmd, program, interactive))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::trust::{hex, test_keys};
    use std::{collections::HashMap, fs};

    fn tmpdir(tag: &str) -> PathBuf {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!("proj-test-{tag}-{}", hex(&r)));
        crate::sys::private::create_new_dir(&d).unwrap();
        d
    }

    fn key(n: u8) -> PeerKey {
        PeerKey([n; 32])
    }

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| (*x).to_owned()).collect()
    }

    fn bin(name: &str) -> ResolvedProgram {
        let p = PathBuf::from(format!("/usr/bin/{name}"));
        ResolvedProgram::for_os(name, &p, &p, Some(Path::new("/work/proj")), false)
    }

    fn argv_req(caller: PeerKey, argv: &[&str]) -> Request {
        Request {
            caller_key: caller,
            caller_name: Name::new("laptop").unwrap(),
            cmd: Cmd::Argv(v(argv)),
            program: argv.first().map(|a| bin(a)),
            cwd: Cwd::Project(RelPath::root()),
            env: Vec::new(),
            pty: false,
            stdin: false,
            limits: ReqLimits::default(),
        }
    }

    fn shell_req(caller: PeerKey, s: &str) -> Request {
        Request {
            cmd: Cmd::Shell(s.to_owned()),
            program: None,
            ..argv_req(caller, &["x"])
        }
    }

    #[derive(Default)]
    struct Store(HashMap<PeerKey, Admission>);

    impl ApprovalsView for Store {
        fn admission(&self, key: &PeerKey) -> Admission {
            self.0.get(key).copied().unwrap_or(Admission::Unknown)
        }
    }

    #[derive(Default)]
    struct List(HashMap<PeerKey, RosterMember>);

    impl RosterView for List {
        fn member(&self, key: &PeerKey) -> Option<RosterMember> {
            self.0.get(key).copied()
        }
    }

    fn editor(n: u8) -> Store {
        Store(HashMap::from([(
            key(n),
            Admission::Approved(Ceiling::Editor),
        )]))
    }

    fn member(n: u8, role: Ceiling, ephemeral: bool, scoped: bool) -> List {
        List(HashMap::from([(
            key(n),
            RosterMember {
                role,
                ephemeral,
                scoped,
            },
        )]))
    }

    fn lan(interactive: bool) -> Context {
        Context {
            transport: Transport::Lan,
            interactive,
            node_is_root: false,
            load: Load::default(),
        }
    }

    fn relay() -> Context {
        Context {
            transport: Transport::Relay,
            ..lan(false)
        }
    }

    fn allow_all() -> Policy {
        Policy {
            mode: Mode::AllowAll,
            ..Policy::default()
        }
    }

    fn deny(reason: DenyReason) -> Decision {
        Decision::Deny { reason }
    }

    const RUN: Decision = Decision::Run { remember: None };

    fn lan_decide(p: &Policy, req: &Request, interactive: bool) -> Decision {
        decide(p, req, &editor(1), &NoRoster, &lan(interactive))
    }

    #[test]
    fn step_one_needs_an_approved_key_that_is_not_denied() {
        let p = allow_all();
        let req = argv_req(key(1), &["ls"]);
        let denied = Store(HashMap::from([(key(1), Admission::Denied)]));
        assert_eq!(
            decide(&p, &req, &denied, &NoRoster, &lan(true)),
            deny(DenyReason::Denied)
        );
        assert_eq!(
            decide(&p, &req, &Store::default(), &NoRoster, &lan(true)),
            deny(DenyReason::NotApproved)
        );
        assert_eq!(decide(&p, &req, &editor(1), &NoRoster, &lan(true)), RUN);
    }

    #[test]
    fn step_two_refuses_viewers_by_the_lower_of_ceiling_and_roster() {
        let p = allow_all();
        let req = argv_req(key(1), &["ls"]);
        let viewer = Store(HashMap::from([(
            key(1),
            Admission::Approved(Ceiling::Viewer),
        )]));
        assert_eq!(
            decide(&p, &req, &viewer, &NoRoster, &lan(true)),
            deny(DenyReason::Viewer)
        );
        let roster_editor = member(1, Ceiling::Editor, false, false);
        assert_eq!(
            decide(&p, &req, &viewer, &roster_editor, &relay()),
            deny(DenyReason::Viewer)
        );
        let roster_viewer = member(1, Ceiling::Viewer, false, false);
        assert_eq!(
            decide(&p, &req, &editor(1), &roster_viewer, &relay()),
            deny(DenyReason::Viewer)
        );
        assert_eq!(decide(&p, &req, &editor(1), &roster_editor, &relay()), RUN);
        let cloud = Context {
            transport: Transport::Cloud,
            ..relay()
        };
        assert_eq!(
            decide(&p, &req, &editor(1), &roster_viewer, &cloud),
            deny(DenyReason::Viewer)
        );
        // off the roster, an approved key still cannot run on a relay or cloud project
        assert_eq!(
            decide(&p, &req, &editor(1), &List::default(), &relay()),
            deny(DenyReason::NotApproved)
        );
        // on lan the roster plays no part
        assert_eq!(
            decide(&p, &req, &editor(1), &roster_viewer, &lan(false)),
            RUN
        );
    }

    #[test]
    fn step_three_refuses_flagged_callers_without_an_entry() {
        let mut p = allow_all();
        let req = argv_req(key(1), &["ls"]);
        for (eph, scoped) in [(true, false), (false, true), (true, true)] {
            let r = member(1, Ceiling::Editor, eph, scoped);
            assert_eq!(
                decide(&p, &req, &editor(1), &r, &relay()),
                deny(DenyReason::Ephemeral)
            );
        }
        let ex = explain(
            &p,
            &req,
            &editor(1),
            &member(1, Ceiling::Editor, false, true),
            &relay(),
        );
        assert_eq!(ex.because, Because::Scoped);
        p.set_name(key(1), Name::new("box").unwrap());
        for (eph, scoped) in [(true, false), (false, true)] {
            let r = member(1, Ceiling::Editor, eph, scoped);
            assert_eq!(decide(&p, &req, &editor(1), &r, &relay()), RUN);
        }
        // a flag cannot raise anything: a flagged viewer stays a viewer
        let r = member(1, Ceiling::Viewer, true, false);
        assert_eq!(
            decide(&p, &req, &editor(1), &r, &relay()),
            deny(DenyReason::Viewer)
        );
    }

    #[test]
    fn the_sandbox_default_runs_approved_editors_and_names_the_creator() {
        let mut p = Policy::default();
        p.init_sandbox(Some((key(1), Some(Name::new("creator").unwrap()))), true);
        assert_eq!(p.mode, Mode::AllowAll);
        assert!(p.allow_root);
        let root_relay = Context {
            node_is_root: true,
            ..relay()
        };
        let flagged = member(1, Ceiling::Editor, true, true);
        assert_eq!(
            decide(
                &p,
                &argv_req(key(1), &["cargo", "build"]),
                &editor(1),
                &flagged,
                &root_relay
            ),
            RUN
        );
        // another approved editor runs too, a flagged stranger does not
        let mut both = editor(1);
        both.0.insert(key(2), Admission::Approved(Ceiling::Editor));
        let r2 = member(2, Ceiling::Editor, false, false);
        assert_eq!(
            decide(&p, &argv_req(key(2), &["ls"]), &both, &r2, &root_relay),
            RUN
        );
        let r2f = member(2, Ceiling::Editor, true, false);
        assert_eq!(
            decide(&p, &argv_req(key(2), &["ls"]), &both, &r2f, &root_relay),
            deny(DenyReason::Ephemeral)
        );
        // the built-in deny list still wins in allow-all, for argv commands
        assert_eq!(
            decide(
                &p,
                &argv_req(key(1), &["git", "-c", "a=b", "log"]),
                &editor(1),
                &flagged,
                &root_relay
            ),
            deny(DenyReason::Pattern)
        );
        let mut q = Policy::default();
        q.init_sandbox(None, false);
        assert!(!q.allow_root && q.callers.is_empty() && q.mode == Mode::AllowAll);
    }

    #[test]
    fn root_and_cwd_rules() {
        let mut p = allow_all();
        let req = argv_req(key(1), &["ls"]);
        let root = Context {
            node_is_root: true,
            ..lan(true)
        };
        assert_eq!(
            decide(&p, &req, &editor(1), &NoRoster, &root),
            deny(DenyReason::Root)
        );
        p.allow_root = true;
        assert_eq!(decide(&p, &req, &editor(1), &NoRoster, &root), RUN);
        let abs = Request {
            cwd: Cwd::Abs("/etc".into()),
            ..req.clone()
        };
        assert_eq!(lan_decide(&p, &abs, true), deny(DenyReason::Cwd));
        p.cwd_any = true;
        assert_eq!(lan_decide(&p, &abs, true), RUN);
        let home = Request {
            cwd: Cwd::Home,
            ..req
        };
        assert_eq!(lan_decide(&p, &home, true), RUN);
        // the home folder is outside the project too
        p.cwd_any = false;
        let ex = explain(&p, &home, &editor(1), &NoRoster, &lan(true));
        assert_eq!(ex.decision, deny(DenyReason::Cwd));
        assert_eq!(
            ex.to_string(),
            "deny: a working directory outside the project needs cwd_any"
        );
    }

    #[test]
    fn limits_refuse_requests_and_loads_above_the_policy() {
        let mut p = allow_all();
        p.limits.cpu = Some(Duration::from_secs(60));
        p.limits.mem = Some(1 << 30);
        let base = argv_req(key(1), &["ls"]);
        let asks = [
            (
                ReqLimits {
                    wall_s: Some(13 * 3600),
                    ..Default::default()
                },
                LimitHit::Wall,
            ),
            (
                ReqLimits {
                    cpu_s: Some(61),
                    ..Default::default()
                },
                LimitHit::Cpu,
            ),
            (
                ReqLimits {
                    mem: Some((1 << 30) + 1),
                    ..Default::default()
                },
                LimitHit::Mem,
            ),
            (
                ReqLimits {
                    ring: Some((8 << 20) + 1),
                    ..Default::default()
                },
                LimitHit::Ring,
            ),
        ];
        for (limits, hit) in asks {
            let req = Request {
                limits,
                ..base.clone()
            };
            let ex = explain(&p, &req, &editor(1), &NoRoster, &lan(true));
            assert_eq!(ex.decision, deny(DenyReason::Limit), "{hit:?}");
            assert_eq!(ex.because, Because::Limit(hit));
        }
        let loads = [
            (
                Load {
                    jobs: 4,
                    ..Default::default()
                },
                LimitHit::Jobs,
            ),
            (
                Load {
                    caller_jobs: 2,
                    ..Default::default()
                },
                LimitHit::CallerJobs,
            ),
            (
                Load {
                    caller_spawns_last_min: 10,
                    ..Default::default()
                },
                LimitHit::Spawns,
            ),
        ];
        for (load, hit) in loads {
            let ctx = Context { load, ..lan(true) };
            let ex = explain(&p, &base, &editor(1), &NoRoster, &ctx);
            assert_eq!(ex.because, Because::Limit(hit));
        }
        let ok = Request {
            limits: ReqLimits {
                wall_s: Some(60),
                cpu_s: Some(60),
                mem: Some(1 << 30),
                ring: Some(8 << 20),
            },
            ..base
        };
        assert_eq!(lan_decide(&p, &ok, true), RUN);
        p.limits.cpu = None;
        assert_eq!(
            p.job_limits(&ReqLimits {
                cpu_s: Some(5),
                wall_s: Some(99_999_999),
                ..Default::default()
            }),
            JobLimits {
                wall: Duration::from_secs(12 * 3600),
                cpu: Some(Duration::from_secs(5)),
                mem: Some(1 << 30),
                ring: 8 << 20,
            }
        );
    }

    #[test]
    fn modes_and_the_interactive_front_end() {
        let mut p = Policy::default();
        let ls = argv_req(key(1), &["ls", "-la"]);
        assert_eq!(lan_decide(&p, &ls, true), deny(DenyReason::Mode));
        p.mode = Mode::Ask;
        assert_eq!(
            lan_decide(&p, &ls, false),
            Decision::Ask {
                reason: AskReason::Mode
            }
        );
        assert_eq!(
            lan_decide(&p, &ls, true),
            Decision::Ask {
                reason: AskReason::Mode
            }
        );
        p.mode = Mode::AllowList;
        assert_eq!(
            lan_decide(&p, &ls, true),
            Decision::Ask {
                reason: AskReason::NoMatch
            }
        );
        assert_eq!(lan_decide(&p, &ls, false), deny(DenyReason::Pattern));
        p.allow(key(1), "ls **").unwrap();
        assert_eq!(lan_decide(&p, &ls, false), RUN);
        let other = argv_req(key(1), &["rm", "-rf", "x"]);
        assert_eq!(
            lan_decide(&p, &other, true),
            Decision::Ask {
                reason: AskReason::NoMatch
            }
        );
        p.mode = Mode::AllowAll;
        assert_eq!(lan_decide(&p, &other, false), RUN);
    }

    #[test]
    fn a_caller_entry_overrides_the_default_mode() {
        let mut p = allow_all();
        let mut both = editor(1);
        both.0.insert(key(2), Admission::Approved(Ceiling::Editor));
        p.set_mode(Some(key(1)), Mode::Off);
        let ls1 = argv_req(key(1), &["ls"]);
        let ls2 = argv_req(key(2), &["ls"]);
        let ex = explain(&p, &ls1, &both, &NoRoster, &lan(true));
        assert_eq!(ex.decision, deny(DenyReason::Mode));
        assert_eq!(
            ex.because,
            Because::Mode {
                mode: Mode::Off,
                source: ModeSource::Caller
            }
        );
        assert_eq!(decide(&p, &ls2, &both, &NoRoster, &lan(true)), RUN);
        p.mode = Mode::Off;
        p.set_mode(Some(key(1)), Mode::AllowAll);
        assert_eq!(decide(&p, &ls1, &both, &NoRoster, &lan(true)), RUN);
        assert_eq!(
            decide(&p, &ls2, &both, &NoRoster, &lan(true)),
            deny(DenyReason::Mode)
        );
        assert_eq!(p.effective_mode(&key(2)), (Mode::Off, ModeSource::Default));
    }

    #[test]
    fn deny_patterns_beat_allow_patterns_and_every_mode() {
        let mut p = Policy::default();
        p.allow(key(1), "cargo **").unwrap();
        p.deny(key(1), "cargo ** --features *").unwrap();
        let bad = argv_req(key(1), &["cargo", "build", "--features", "x"]);
        let good = argv_req(key(1), &["cargo", "build"]);
        for mode in [Mode::AllowList, Mode::AllowAll, Mode::Ask] {
            p.mode = mode;
            let ex = explain(&p, &bad, &editor(1), &NoRoster, &lan(true));
            assert_eq!(ex.decision, deny(DenyReason::Pattern), "{mode}");
            assert_eq!(
                ex.because,
                Because::DenyPattern("cargo ** --features *".into())
            );
        }
        p.mode = Mode::AllowList;
        assert_eq!(lan_decide(&p, &good, false), RUN);
        // a deny pattern also catches argv[0] as written when the program resolved elsewhere
        let mut sneaky = argv_req(key(1), &["cargo", "build", "--features", "x"]);
        sneaky.program = Some(bin("renamed"));
        p.mode = Mode::AllowAll;
        assert_eq!(lan_decide(&p, &sneaky, false), deny(DenyReason::Pattern));
    }

    #[test]
    fn each_builtin_deny_entry_blocks_an_allowed_command_in_the_decision() {
        let cases: &[&[&str]] = &[
            &["git", "-c", "core.pager=sh", "log"],
            &["cargo", "build", "--config", "x"],
            &["find", ".", "-exec", "sh", ";"],
            &["tar", "--to-command=sh", "-xf", "a"],
            &["rsync", "-e", "sh", "a", "b"],
            &["make", "SHELL=/bin/sh"],
            &["npm", "run", "x", "--script-shell=sh"],
        ];
        for argv in cases {
            let mut p = Policy {
                mode: Mode::AllowList,
                ..Policy::default()
            };
            p.allow(key(1), &format!("{} **", argv[0])).unwrap();
            let ex = explain(
                &p,
                &argv_req(key(1), argv),
                &editor(1),
                &NoRoster,
                &lan(true),
            );
            assert_eq!(ex.decision, deny(DenyReason::Pattern), "{argv:?}");
            assert!(matches!(ex.because, Because::BuiltinDeny(_)), "{argv:?}");
            let mut q = p.clone();
            q.mode = Mode::AllowAll;
            assert_eq!(
                lan_decide(&q, &argv_req(key(1), argv), true),
                deny(DenyReason::Pattern)
            );
        }
    }

    #[test]
    fn shell_requests_match_only_exact_shell_entries() {
        let mut p = Policy {
            mode: Mode::AllowList,
            ..Policy::default()
        };
        p.allow(key(1), "make **").unwrap();
        p.allow(key(1), "**x").unwrap_err();
        let s = shell_req(key(1), "make clean && make");
        assert_eq!(
            lan_decide(&p, &s, true),
            Decision::Ask {
                reason: AskReason::Shell
            }
        );
        assert_eq!(lan_decide(&p, &s, false), deny(DenyReason::Pattern));
        p.shell(key(1), "make clean && make").unwrap();
        assert_eq!(lan_decide(&p, &s, false), RUN);
        assert_eq!(
            lan_decide(&p, &shell_req(key(1), "make clean && make "), false),
            deny(DenyReason::Pattern)
        );
        assert_eq!(
            lan_decide(&p, &shell_req(key(1), "make"), false),
            deny(DenyReason::Pattern)
        );
        p.mode = Mode::Ask;
        assert_eq!(
            lan_decide(&p, &s, false),
            Decision::Ask {
                reason: AskReason::Mode
            }
        );
        p.mode = Mode::AllowAll;
        assert_eq!(lan_decide(&p, &shell_req(key(1), "anything"), false), RUN);
    }

    #[test]
    fn deny_rules_look_inside_shell_strings_and_wrappers_in_every_mode() {
        let mut p = allow_all();
        p.deny(key(1), "cargo ** --features *").unwrap();
        let shells = [
            "git -c core.fsmonitor=sh status",
            "cd x && git -c a=b log",
            "echo $(find . -exec sh \\;)",
            "X=1 cargo build --features x",
        ];
        for s in shells {
            let ex = explain(
                &p,
                &shell_req(key(1), s),
                &editor(1),
                &NoRoster,
                &lan(false),
            );
            assert_eq!(ex.decision, deny(DenyReason::Pattern), "{s}");
        }
        let ex = explain(
            &p,
            &shell_req(key(1), "cargo build --features x"),
            &editor(1),
            &NoRoster,
            &lan(false),
        );
        assert_eq!(
            ex.because,
            Because::DenyPattern("cargo ** --features *".into())
        );
        assert_eq!(
            lan_decide(&p, &shell_req(key(1), "git status && cargo build"), false),
            RUN
        );
        // an exact shell entry does not outrank the deny rules either
        p.mode = Mode::AllowList;
        p.shell(key(1), "git -c a=b log").unwrap();
        assert_eq!(
            lan_decide(&p, &shell_req(key(1), "git -c a=b log"), false),
            deny(DenyReason::Pattern)
        );
        p.mode = Mode::AllowAll;
        for argv in [
            &["env", "-S", "git -c a=b log"][..],
            &["env", "cargo", "build", "--features", "x"],
            &["nice", "-n", "5", "cargo", "b", "--features", "x"],
            &["sh", "-c", "git --upload-pack=sh fetch"],
        ] {
            assert_eq!(
                lan_decide(&p, &argv_req(key(1), argv), false),
                deny(DenyReason::Pattern),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn a_hostile_nested_shell_string_is_refused_quickly_in_every_mode() {
        let hostile = "\"$(".repeat(32 * 1024 / 3);
        let mut p = allow_all();
        p.deny(key(1), "cargo ** --features *").unwrap();
        let t = std::time::Instant::now();
        let ex = explain(
            &p,
            &shell_req(key(1), &hostile),
            &editor(1),
            &NoRoster,
            &lan(false),
        );
        assert_eq!(ex.decision, deny(DenyReason::Pattern));
        assert_eq!(ex.because, Because::BuiltinDeny(NESTED_RULE));
        let ex = explain(
            &p,
            &argv_req(key(1), &["sh", "-c", &hostile]),
            &editor(1),
            &NoRoster,
            &lan(false),
        );
        assert_eq!(ex.decision, deny(DenyReason::Pattern));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn a_policy_wall_is_capped_at_thirty_days() {
        let err =
            Policy::parse("version = 1\n[limits]\nwall = \"31d\"\n", Path::new("p")).unwrap_err();
        assert!(err.to_string().contains("at most 30d"), "{err}");
        let ok = Policy::parse("version = 1\n[limits]\nwall = \"30d\"\n", Path::new("p")).unwrap();
        assert_eq!(ok.policy.limits.wall, WALL_MAX);
        let mut p = Policy::default();
        p.limits.wall = Duration::MAX;
        assert_eq!(p.job_limits(&ReqLimits::default()).wall, WALL_MAX);
    }

    #[test]
    fn an_unresolved_program_never_matches_an_allow_pattern() {
        let mut p = Policy {
            mode: Mode::AllowList,
            ..Policy::default()
        };
        p.allow(key(1), "ls **").unwrap();
        let mut req = argv_req(key(1), &["ls"]);
        req.program = None;
        assert_eq!(lan_decide(&p, &req, false), deny(DenyReason::Pattern));
        let empty = Request {
            cmd: Cmd::Argv(Vec::new()),
            ..argv_req(key(1), &["ls"])
        };
        let ex = explain(&p, &empty, &editor(1), &NoRoster, &lan(true));
        assert_eq!(ex.because, Because::EmptyArgv);
    }

    #[test]
    fn prompt_answers_and_remember_semantics() {
        let req = argv_req(key(1), &["cargo", "test", "-p", "a b"]);
        assert_eq!(answer(&req, Reply::Allow), RUN);
        assert_eq!(answer(&req, Reply::Reject), deny(DenyReason::Rejected));
        assert_eq!(answer(&req, Reply::Timeout), deny(DenyReason::Rejected));
        assert_eq!(answer(&req, Reply::RejectForever), deny(DenyReason::Denied));
        let Decision::Run {
            remember: Some(Remember::Allow(lit)),
        } = answer(&req, Reply::AllowRemember)
        else {
            panic!("remember gives a literal pattern");
        };
        assert_eq!(lit.as_str(), "cargo test -p 'a b'");
        assert!(lit.is_literal());
        // in ask mode the remembered command then runs without a prompt, others still ask
        let mut p = Policy {
            mode: Mode::Ask,
            ..Policy::default()
        };
        assert!(
            p.remember(
                key(1),
                Some(Name::new("laptop").unwrap()),
                &Remember::Allow(lit.clone())
            )
            .unwrap()
        );
        assert!(!p.remember(key(1), None, &Remember::Allow(lit)).unwrap());
        assert_eq!(
            p.caller(&key(1)).unwrap().name.as_ref().unwrap().as_str(),
            "laptop"
        );
        assert_eq!(lan_decide(&p, &req, false), RUN);
        let mut other = req.clone();
        other.cmd = Cmd::Argv(v(&["cargo", "test", "-p", "a", "b"]));
        assert_eq!(
            lan_decide(&p, &other, true),
            Decision::Ask {
                reason: AskReason::NoMatch
            }
        );
        let s = shell_req(key(1), "make && make install");
        assert_eq!(
            answer(&s, Reply::AllowRemember),
            Decision::Run {
                remember: Some(Remember::Shell("make && make install".into()))
            }
        );
        p.remember(
            key(1),
            None,
            &Remember::Shell("make && make install".into()),
        )
        .unwrap();
        assert_eq!(lan_decide(&p, &s, false), RUN);
        // an explicit allow-all entry keeps its mode
        let mut q = Policy::default();
        q.set_mode(Some(key(2)), Mode::AllowAll);
        q.remember(key(2), None, &Remember::Shell("x".into()))
            .unwrap();
        assert_eq!(q.caller(&key(2)).unwrap().mode, Some(Mode::AllowAll));
        // a program under the root is remembered by its spelled-out path
        let root = Path::new("/work/proj");
        let found = Path::new("/work/proj/bin/run");
        let mut local = argv_req(key(1), &["run"]);
        local.program = Some(ResolvedProgram::for_os(
            "run",
            found,
            found,
            Some(root),
            false,
        ));
        let Decision::Run {
            remember: Some(Remember::Allow(lp)),
        } = answer(&local, Reply::AllowRemember)
        else {
            panic!("remember gives a literal pattern");
        };
        assert_eq!(lp.as_str(), "./bin/run");
        let mut unresolved = argv_req(key(1), &["nope"]);
        unresolved.program = None;
        assert_eq!(answer(&unresolved, Reply::AllowRemember), RUN);
    }

    #[test]
    fn test_explains_each_outcome() {
        let mut p = Policy::default();
        let ls = Cmd::Argv(v(&["ls", "-la"]));
        let r = bin("ls");
        let t = |p: &Policy, cmd: &Cmd, i: bool| {
            p.test(
                &key(1),
                cmd,
                Some(&bin(&match cmd {
                    Cmd::Argv(a) => a[0].clone(),
                    Cmd::Shell(_) => "sh".into(),
                })),
                i,
            )
        };
        assert_eq!(t(&p, &ls, true).to_string(), "deny: mode off (default)");
        p.mode = Mode::AllowList;
        assert_eq!(
            t(&p, &ls, true).to_string(),
            "ask: no allow pattern matches"
        );
        assert_eq!(
            t(&p, &ls, false).to_string(),
            "deny: no allow pattern matches"
        );
        p.allow(key(1), "ls -l*").unwrap();
        let ex = p.test(&key(1), &ls, Some(&r), false);
        assert_eq!(ex.decision, RUN);
        assert_eq!(ex.to_string(), "run: allow pattern 'ls -l*'");
        p.deny(key(1), "ls -la").unwrap();
        assert_eq!(
            p.test(&key(1), &ls, Some(&r), false).to_string(),
            "deny: deny pattern 'ls -la'"
        );
        let git = Cmd::Argv(v(&["git", "-c", "x=y"]));
        assert_eq!(
            t(&p, &git, true).to_string(),
            "deny: built-in deny rule 'git -c|--config-env|--exec-path'"
        );
        let sh = Cmd::Shell("make".into());
        assert_eq!(
            t(&p, &sh, false).to_string(),
            "deny: the shell string is not an exact shell entry"
        );
        p.shell(key(1), "make").unwrap();
        assert_eq!(
            t(&p, &sh, false).to_string(),
            "run: exact shell entry 'make'"
        );
        p.set_mode(Some(key(1)), Mode::AllowAll);
        assert_eq!(
            t(&p, &Cmd::Argv(v(&["rm"])), false).to_string(),
            "run: mode allow-all (this caller's entry)"
        );
        let reasons = [
            Because::KeyDenied,
            Because::NotApproved,
            Because::NotOnRoster,
            Because::Viewer,
            Because::Ephemeral,
            Because::Scoped,
            Because::Root,
            Because::Cwd,
            Because::Limit(LimitHit::Ring),
            Because::EmptyArgv,
            Because::Prompt,
        ];
        for b in reasons {
            let s = Explanation::deny(DenyReason::Denied, b).to_string();
            assert!(s.starts_with("deny: ") && s.len() > 8, "{s}");
        }
    }

    #[test]
    fn editing_functions_round_trip_through_the_file() {
        let d = tmpdir("exec-policy-edit");
        let st = PolicyStore::new(&d);
        assert_eq!(st.load().unwrap().policy, Policy::default());
        st.set_mode(None, Mode::AllowList).unwrap();
        st.set_mode(Some(key(1)), Mode::Ask).unwrap();
        st.set_name(key(1), Name::new("laptop").unwrap()).unwrap();
        assert!(st.allow(key(1), "cargo build **").unwrap());
        assert!(!st.allow(key(1), "cargo build **").unwrap());
        assert!(st.allow(key(1), "echo 'it''s' \"a b\"").unwrap());
        assert!(st.deny(key(1), "cargo ** --config *").unwrap());
        assert!(st.shell(key(1), "make clean && make").unwrap());
        assert!(st.shell(key(2), "say \"hi\" \\ 'x'").unwrap());
        let e = st.allow(key(1), "a**").unwrap_err();
        assert!(matches!(e, PolicyError::Pattern { .. }), "{e}");
        assert!(matches!(
            st.shell(key(1), " "),
            Err(PolicyError::Invalid(_))
        ));
        let p = st.load().unwrap().policy;
        assert_eq!(p.mode, Mode::AllowList);
        let c = p.caller(&key(1)).unwrap();
        assert_eq!(c.mode, Some(Mode::Ask));
        assert_eq!(c.name.as_ref().unwrap().as_str(), "laptop");
        let srcs: Vec<&str> = c.allow.iter().map(Pattern::as_str).collect();
        assert_eq!(srcs, ["cargo build **", "echo 'it''s' \"a b\""]);
        assert_eq!(c.deny[0].as_str(), "cargo ** --config *");
        assert_eq!(c.shell, ["make clean && make"]);
        assert_eq!(p.caller(&key(2)).unwrap().shell, ["say \"hi\" \\ 'x'"]);
        assert!(st.remove(&key(1), Some("cargo build **")).unwrap());
        assert!(st.remove(&key(1), Some("make clean && make")).unwrap());
        assert!(st.remove(&key(1), Some("cargo ** --config *")).unwrap());
        assert!(!st.remove(&key(1), Some("nothing")).unwrap());
        let c = st.load().unwrap().policy.caller(&key(1)).cloned().unwrap();
        assert_eq!((c.allow.len(), c.deny.len(), c.shell.len()), (1, 0, 0));
        assert!(st.remove(&key(1), None).unwrap());
        assert!(!st.remove(&key(1), None).unwrap());
        assert!(st.load().unwrap().policy.caller(&key(1)).is_none());
        st.init_sandbox(Some((key(3), None)), true).unwrap();
        let p = st.load().unwrap().policy;
        assert!(p.allow_root && p.mode == Mode::AllowAll);
        assert_eq!(p.caller(&key(3)).unwrap().mode, Some(Mode::AllowAll));
        let lit = Pattern::parse("ls").unwrap();
        assert!(st.remember(key(4), None, &Remember::Allow(lit)).unwrap());
        assert_eq!(
            st.load()
                .unwrap()
                .policy
                .caller(&key(4))
                .unwrap()
                .allow
                .len(),
            1
        );
        let ex = st
            .test(&key(4), &Cmd::Argv(v(&["ls"])), Some(&bin("ls")), false)
            .unwrap();
        assert_eq!(ex.decision, RUN);
        let shown = st.show().unwrap();
        assert!(
            shown.starts_with("version = 1\nmode = \"allow-all\"\n"),
            "{shown}"
        );
        assert_eq!(
            Policy::parse(&shown, &st.path()).unwrap().policy,
            st.load().unwrap().policy
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_text_on_two_lists_is_removed_from_the_chosen_list_only() {
        let mut p = Policy::default();
        p.allow(key(1), "git status").unwrap();
        p.deny(key(1), "git status").unwrap();
        p.shell(key(1), "git status").unwrap();
        p.allow(key(2), "git status").unwrap();
        assert_eq!(
            p.lists_with(&key(1), "git status"),
            [super::List::Allow, super::List::Deny, super::List::Shell]
        );
        assert!(
            p.lists_with(&key(1), "nothing").is_empty()
                && p.lists_with(&key(9), "git status").is_empty()
        );
        assert!(p.remove_from(&key(1), super::List::Allow, "git status"));
        assert!(
            !p.remove_from(&key(1), super::List::Allow, "git status"),
            "already gone from that list"
        );
        assert_eq!(
            p.lists_with(&key(1), "git status"),
            [super::List::Deny, super::List::Shell],
            "the deny rule stays"
        );
        assert_eq!(
            p.lists_with(&key(2), "git status"),
            [super::List::Allow],
            "another machine's entry stays"
        );
        assert!(!p.remove_from(&key(9), super::List::Deny, "git status"));
        assert!(
            p.remove(&key(1), Some("git status")),
            "the CLI's rm still takes every list"
        );
        assert!(p.lists_with(&key(1), "git status").is_empty());
    }

    #[test]
    fn a_full_policy_renders_and_parses_back_identically() {
        let mut p = Policy {
            mode: Mode::Ask,
            prompt_timeout: Duration::from_secs(90),
            allow_root: true,
            cwd_any: true,
            limits: Limits {
                jobs: 8,
                jobs_per_caller: 3,
                spawns_per_min: 20,
                wall: Duration::from_secs(1800),
                ring: 64 << 20,
                cpu: Some(Duration::from_secs(600)),
                mem: Some(3 << 29),
            },
            env: EnvPolicy {
                pass: v(&["PATH", "LC_*"]),
                caller: v(&["RUST_LOG"]),
            },
            callers: Vec::new(),
        };
        p.set_name(test_keys(1).id(), Name::new("lap \"top\"").unwrap());
        p.allow(test_keys(1).id(), "git status").unwrap();
        p.shell(test_keys(1).id(), "a 'b' \"c\" \\d").unwrap();
        p.set_mode(Some(test_keys(2).id()), Mode::AllowAll);
        let text = p.render();
        let back = Policy::parse(&text, Path::new("/c/exec-policy.toml")).unwrap();
        assert!(back.warnings.is_empty(), "{:?}", back.warnings);
        assert_eq!(back.policy, p);
        assert!(text.contains("mem = \"1536M\""), "{text}");
        assert!(text.contains("prompt_timeout = \"90s\""), "{text}");
    }

    #[test]
    fn the_design_example_parses() {
        let k = test_keys(7).id().to_b64();
        let text = format!(
            r#"version = 1
mode = "off"
prompt_timeout = "120s"
allow_root = false
cwd_any = false
[limits]
jobs = 4
jobs_per_caller = 2
spawns_per_min = 10
wall = "12h"
ring = "8M"
cpu = ""
mem = ""
[env]
pass = ["PATH","HOME","USER","LOGNAME","SHELL","LANG","LC_*","TZ","TMPDIR","TERM"]
caller = []
[[caller]]
key = "{k}"
name = "laptop"
mode = "allow-list"
allow = ["cargo build **", "cargo test **", "git status"]
deny = ["cargo ** --config *"]
shell = ["make clean && make"]
"#
        );
        let l = Policy::parse(&text, Path::new("/c/exec-policy.toml")).unwrap();
        assert!(l.warnings.is_empty());
        let mut want = Policy::default();
        // the example spells out the unix default; windows adds its own system variables to the default
        want.env.pass = [
            "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_*", "TZ", "TMPDIR", "TERM",
        ]
        .map(String::from)
        .to_vec();
        want.set_name(test_keys(7).id(), Name::new("laptop").unwrap());
        want.set_mode(Some(test_keys(7).id()), Mode::AllowList);
        for a in ["cargo build **", "cargo test **", "git status"] {
            want.allow(test_keys(7).id(), a).unwrap();
        }
        want.deny(test_keys(7).id(), "cargo ** --config *").unwrap();
        want.shell(test_keys(7).id(), "make clean && make").unwrap();
        assert_eq!(l.policy, want);
        assert_eq!(
            Policy::parse("", Path::new("/c/x")).unwrap().policy,
            Policy::default()
        );
    }

    #[test]
    fn parse_errors_name_the_file_and_the_key() {
        let k = key(1).to_b64();
        let cases = [
            ("mode = \"maybe\"", "mode"),
            ("mode = 3", "mode"),
            ("version = 2", "version"),
            ("prompt_timeout = \"soon\"", "prompt_timeout"),
            ("prompt_timeout = \"0s\"", "prompt_timeout"),
            ("prompt_timeout = \"2d\"", "prompt_timeout"),
            ("allow_root = \"yes\"", "allow_root"),
            ("limits = 3", "limits"),
            ("[limits]\njobs = 0", "limits.jobs"),
            ("[limits]\njobs = -1", "limits.jobs"),
            ("[limits]\nring = \"65M\"", "limits.ring"),
            ("[limits]\nring = \"8Q\"", "limits.ring"),
            ("[limits]\nwall = 5", "limits.wall"),
            ("[limits]\ncpu = \"x\"", "limits.cpu"),
            ("[limits]\nmem = \"-1\"", "limits.mem"),
            ("[env]\npass = \"PATH\"", "env.pass"),
            ("[env]\ncaller = [\"A=B\"]", "env.caller[0]"),
            ("[env]\ncaller = [\"*\"]", "env.caller[0]"),
            ("[env]\ncaller = [\"CI\", \"H*\"]", "env.caller[1]"),
            ("[env]\ncaller = [\"CARGO_TARGET_*\"]", "env.caller[0]"),
            ("[env]\ncaller = [\"npm_config_*\"]", "env.caller[0]"),
            ("[[caller]]\nname = \"x\"", "caller[0].key"),
            ("[[caller]]\nkey = \"nope\"", "caller[0].key"),
            ("caller = 1", "caller"),
            (
                &format!("[[caller]]\nkey = \"{k}\"\nmode = \"all\""),
                "caller[0].mode",
            ),
            (
                &format!("[[caller]]\nkey = \"{k}\"\nname = \"a/b\""),
                "caller[0].name",
            ),
            (
                &format!("[[caller]]\nkey = \"{k}\"\nallow = [\"ok\", \"a 'b\"]"),
                "caller[0].allow[1]",
            ),
            (
                &format!("[[caller]]\nkey = \"{k}\"\ndeny = [\"** x\"]"),
                "caller[0].deny[0]",
            ),
            (
                &format!("[[caller]]\nkey = \"{k}\"\nshell = [\"\"]"),
                "caller[0].shell[0]",
            ),
            (
                &format!("[[caller]]\nkey = \"{k}\"\n[[caller]]\nkey = \"{k}\""),
                "caller[1].key",
            ),
        ];
        for (text, key) in cases {
            let e = Policy::parse(text, Path::new("/c/exec-policy.toml")).unwrap_err();
            let s = e.to_string();
            assert!(
                s.starts_with("/c/exec-policy.toml: ") && s.contains(&format!("key '{key}'")),
                "{text:?}: {s}"
            );
        }
        let e = Policy::parse("mode = ", Path::new("/c/exec-policy.toml")).unwrap_err();
        assert!(e.to_string().starts_with("/c/exec-policy.toml: "), "{e}");
    }

    #[test]
    fn unknown_keys_warn_and_are_ignored() {
        let k = key(1).to_b64();
        let text = format!(
            "colour = 1\nmode = \"ask\"\n[limits]\nspeed = 2\n[env]\nextra = []\n[[caller]]\nkey = \"{k}\"\nnote = \"x\"\n[other]\na = 1\n"
        );
        let l = Policy::parse(&text, Path::new("/c/exec-policy.toml")).unwrap();
        assert_eq!(l.policy.mode, Mode::Ask);
        let mut w = l.warnings.clone();
        w.sort();
        assert_eq!(
            w,
            [
                "/c/exec-policy.toml: unknown key 'caller[0].note' ignored",
                "/c/exec-policy.toml: unknown key 'colour' ignored",
                "/c/exec-policy.toml: unknown key 'env.extra' ignored",
                "/c/exec-policy.toml: unknown key 'limits.speed' ignored",
                "/c/exec-policy.toml: unknown key 'other' ignored",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_and_a_readable_one_is_refused() {
        let d = tmpdir("exec-policy-perm");
        let st = PolicyStore::new(&d);
        st.set_mode(None, Mode::Ask).unwrap();
        let p = st.path();
        assert!(crate::sys::private::is_private(&p));
        for mode in [0o640, 0o604, 0o644] {
            crate::sys::chmod(&p, mode).unwrap();
            let e = st.load().unwrap_err();
            assert!(
                matches!(&e, PolicyError::Io { err, .. } if err.kind() == io::ErrorKind::PermissionDenied),
                "{mode:o}: {e}"
            );
            assert!(e.to_string().contains(POLICY_FILE), "{e}");
            assert!(st.set_mode(None, Mode::Off).is_err());
        }
        crate::sys::chmod(&p, 0o600).unwrap();
        assert_eq!(st.load().unwrap().policy.mode, Mode::Ask);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_kept_parse_never_outlives_a_change_to_the_file() {
        let d = tmpdir("exec-policy-kept");
        let st = PolicyStore::new(&d);
        let other = PolicyStore::new(&d);
        st.set_mode(None, Mode::Ask).unwrap();
        assert_eq!(st.load().unwrap().policy.mode, Mode::Ask);
        assert_eq!(st.load().unwrap().policy.mode, Mode::Ask);
        // another process replaces the file
        other.set_mode(None, Mode::Off).unwrap();
        assert_eq!(st.load().unwrap().policy.mode, Mode::Off);
        // or rewrites it in place with text of the same length
        let p = st.path();
        let text = fs::read_to_string(&p).unwrap();
        let same_len = text.replace("mode = \"off\"", "mode = \"ask\"");
        assert_eq!(text.len(), same_len.len());
        fs::write(&p, same_len).unwrap();
        assert_eq!(st.load().unwrap().policy.mode, Mode::Ask);
        fs::remove_file(&p).unwrap();
        assert_eq!(st.load().unwrap().policy, Policy::default());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn writes_are_atomic_and_leave_no_temp_files() {
        let d = tmpdir("exec-policy-atomic");
        let st = PolicyStore::new(&d);
        for i in 0..5u8 {
            st.allow(key(1), &format!("echo {i}")).unwrap();
        }
        let names: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [POLICY_FILE]);
        assert_eq!(
            st.load()
                .unwrap()
                .policy
                .caller(&key(1))
                .unwrap()
                .allow
                .len(),
            5
        );
        // a failed edit leaves the file as it was
        let before = fs::read(st.path()).unwrap();
        assert!(st.allow(key(1), "'unbalanced").is_err());
        assert_eq!(fs::read(st.path()).unwrap(), before);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_missing_directory_is_the_default_policy() {
        let st =
            PolicyStore::new(&std::env::temp_dir().join("proj-test-exec-policy-missing-dir-x"));
        let l = st.load().unwrap();
        assert_eq!(l.policy, Policy::default());
        assert!(l.warnings.is_empty());
    }

    #[test]
    fn durations_and_sizes_round_trip() {
        for (s, secs) in [
            ("2m", 120),
            ("5m", 300),
            ("12h", 43_200),
            ("1d", 86_400),
            ("90s", 90),
        ] {
            let d = parse_duration(s).unwrap();
            assert_eq!(d.as_secs(), secs);
            assert_eq!(format_duration(d), s);
        }
        assert_eq!(parse_duration("120s").unwrap().as_secs(), 120);
        assert_eq!(parse_duration("36h").map(format_duration).unwrap(), "36h");
        for bad in ["", "s", "5", "5x", "0h", "-1s", "99999999999999999999d"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        for (s, b) in [
            ("8M", 8u64 << 20),
            ("2G", 2 << 30),
            ("3K", 3 << 10),
            ("100", 100),
        ] {
            assert_eq!(parse_size(s).unwrap(), b);
            assert_eq!(format_size(b), s);
        }
        for bad in ["", "0", "8m", "8MB", "x"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_real_approvals_store_feeds_the_decision() {
        use crate::crypto::approvals::{Approval, Via};
        let d = tmpdir("exec-policy-approvals");
        let a = Approvals::load(&d).unwrap();
        let pk = test_keys(9);
        a.approve(Approval {
            key: pk.id(),
            public: pk.clone(),
            ceiling: Ceiling::Editor,
            name: Name::new("box").unwrap(),
            added_unix: 1,
            via: Via::Local,
        })
        .unwrap();
        assert_eq!(a.admission(&pk.id()), Admission::Approved(Ceiling::Editor));
        assert_eq!(a.admission(&test_keys(8).id()), Admission::Unknown);
        a.deny(&pk.id(), Name::new("box").unwrap(), 2).unwrap();
        assert_eq!(a.admission(&pk.id()), Admission::Denied);
        let req = argv_req(pk.id(), &["ls"]);
        assert_eq!(
            decide(&allow_all(), &req, &a, &NoRoster, &lan(true)),
            deny(DenyReason::Denied)
        );
        fs::remove_dir_all(&d).unwrap();
    }
}
