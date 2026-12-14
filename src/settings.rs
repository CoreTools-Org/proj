// precedence everywhere: command-line flag, then the project's .proj, then this file, then the built-in default

use crate::cloud::{
    CloudCfg, DEFAULT_URL,
    buildcache::{self, Tool},
};
use crate::config;
use crate::crypto::trust;
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Once,
};
use toml::{Table, Value};

pub const FILE: &str = "config.toml";
const FILE_MAX: u64 = 64 << 10;
const SECTIONS: [&str; 8] = [
    "cache",
    "mount",
    "network",
    "relay",
    "ui",
    "updates",
    "build_cache",
    "build",
];

const TEMPLATE: &str = "\
# proj central config; `proj config list` shows every key with its source
# precedence: command-line flag, then the project's .proj, then this file, then the default

# server = \"http://localhost:3000\"

# [cache]
# ram = true
# ram_max = \"4G\"
# size = \"8G\"

# [mount]
# macos_backend = \"auto\"    # auto, native or fskit
# allow_other = false

# [network]
# all_interfaces = false

# [relay]
# vouch = \"ask\"             # ask or auto: a sandbox an editor guest vouches for is prompted for, or approved at once

# [ui]
# motion = \"full\"           # full, reduced or off
# theme = \"auto\"            # auto, dark or light

# [updates]
# check = true              # a once-a-day hint on host and join; never installs anything

# [build_cache]
# enabled = true            # opt-in: the build cache is off unless this is true
# tools = [\"sccache\", \"go\"]

# [build]
# prefer_frust = true       # run cargo, rustc and friends through frust when it is installed
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Flag,
    Env,
    Proj,
    Config,
    Default,
}

impl Source {
    pub fn word(self) -> &'static str {
        match self {
            Source::Flag => "flag",
            Source::Env => "env",
            Source::Proj => ".proj",
            Source::Config => "config",
            Source::Default => "default",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MacBackend {
    #[default]
    Auto,
    Native,
    FsKit,
}

impl MacBackend {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "native" => Some(Self::Native),
            "fskit" => Some(Self::FsKit),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "native",
            Self::FsKit => "fskit",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Motion {
    #[default]
    Full,
    Reduced,
    Off,
}

impl Motion {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "full" => Some(Self::Full),
            "reduced" => Some(Self::Reduced),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    Auto,
    Dark,
    Light,
}

impl Theme {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

// how a relay host takes a machine one of its editor guests vouches for, such as a sandbox it created;
// a sandbox this host's own machine creates is approved over the control socket and never asks
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Vouch {
    Auto,
    #[default]
    Ask,
}

impl Vouch {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiPrefs {
    pub motion: Motion,
    pub theme: Theme,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Url,
    Bool,
    Size,
    Choice(&'static [&'static str]),
    Tools,
}

pub struct Spec {
    pub key: &'static str,
    kind: Kind,
    pub default: &'static str,
    pub help: &'static str,
}

const BACKENDS: &[&str] = &["auto", "native", "fskit"];
const BACKEND_KEY: &str = "mount.macos_backend";

// a config written before kernel extension support was removed
fn is_retired_backend(v: &Value) -> bool {
    matches!(v, Value::String(s) if s.trim().eq_ignore_ascii_case("kext"))
}
const MOTIONS: &[&str] = &["full", "reduced", "off"];
const VOUCHES: &[&str] = &["auto", "ask"];
const THEMES: &[&str] = &["auto", "dark", "light"];

pub const SPECS: &[Spec] = &[
    Spec {
        key: "server",
        kind: Kind::Url,
        default: DEFAULT_URL,
        help: "proj cloud url for `proj login`",
    },
    Spec {
        key: "cache.ram",
        kind: Kind::Bool,
        default: "false",
        help: "keep a RAM read cache on `proj join`",
    },
    Spec {
        key: "cache.ram_max",
        kind: Kind::Size,
        default: "a quarter of available memory",
        help: "size of the RAM read cache",
    },
    Spec {
        key: "cache.size",
        kind: Kind::Size,
        default: "min(10G, 20% of free space)",
        help: "blob cache limit of `proj join`",
    },
    Spec {
        key: BACKEND_KEY,
        kind: Kind::Choice(BACKENDS),
        default: "auto",
        help: "macOS mount backend: auto uses proj's own module, or macFUSE's FSKit where it is not installed",
    },
    Spec {
        key: "mount.allow_other",
        kind: Kind::Bool,
        default: "false",
        help: "let other users access the mount",
    },
    Spec {
        key: "network.all_interfaces",
        kind: Kind::Bool,
        default: "false",
        help: "advertise and discover on VPN and point-to-point interfaces",
    },
    Spec {
        key: "relay.vouch",
        kind: Kind::Choice(VOUCHES),
        default: "ask",
        help: "relay host: a sandbox an editor guest creates is prompted for (ask) or approved at once (auto); one this machine creates never asks",
    },
    Spec {
        key: "ui.motion",
        kind: Kind::Choice(MOTIONS),
        default: "full",
        help: "terminal interface animation",
    },
    Spec {
        key: "ui.theme",
        kind: Kind::Choice(THEMES),
        default: "auto",
        help: "terminal interface colours",
    },
    Spec {
        key: "updates.check",
        kind: Kind::Bool,
        default: "true",
        help: "once-a-day hint that a newer release exists",
    },
    Spec {
        key: "build_cache.enabled",
        kind: Kind::Bool,
        default: "false",
        help: "wire the build cache in `proj run`, `shell`, `env` and the Builds view; off unless enabled",
    },
    Spec {
        key: "build_cache.tools",
        kind: Kind::Tools,
        default: "detected from the project",
        help: "build tools to cache",
    },
    Spec {
        key: "build.prefer_frust",
        kind: Kind::Bool,
        default: "true",
        help: "run cargo and the rust tools through frust when it is installed",
    },
];

pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

fn unknown_key(key: &str) -> String {
    let all: Vec<&str> = SPECS.iter().map(|s| s.key).collect();
    format!("unknown key '{key}' (known: {})", all.join(", "))
}

fn tool_names() -> String {
    Tool::ALL
        .iter()
        .map(|t| t.name())
        .collect::<Vec<_>>()
        .join(", ")
}

impl Kind {
    // validates a toml value and returns it in stored form
    fn check(self, v: &Value) -> Result<Value, String> {
        match (self, v) {
            (Kind::Bool, Value::Boolean(_)) => Ok(v.clone()),
            (Kind::Bool, _) => Err("expected true or false".into()),
            (Kind::Url, Value::String(s)) => CloudCfg::new(s).map(|c| Value::String(c.url)),
            (Kind::Url, _) => Err("expected an http(s) url in quotes".into()),
            (Kind::Size, Value::String(s)) => {
                config::parse_size(s).map(|_| Value::String(s.trim().to_owned()))
            }
            (Kind::Size, Value::Integer(n)) => {
                config::parse_size(&n.to_string()).map(|_| Value::String(n.to_string()))
            }
            (Kind::Size, _) => Err("expected a size such as \"4G\"".into()),
            (Kind::Choice(opts), Value::String(s)) => {
                let l = s.trim().to_ascii_lowercase();
                if opts.contains(&l.as_str()) {
                    Ok(Value::String(l))
                } else {
                    Err(format!("expected one of {}, got '{s}'", opts.join(", ")))
                }
            }
            (Kind::Choice(opts), _) => {
                Err(format!("expected one of {} in quotes", opts.join(", ")))
            }
            (Kind::Tools, Value::Array(items)) => {
                let mut out: Vec<Value> = Vec::new();
                for it in items {
                    let Value::String(n) = it else {
                        return Err("expected a list of tool names in quotes".into());
                    };
                    let t = Tool::parse(n)
                        .ok_or_else(|| format!("unknown tool '{n}' (known: {})", tool_names()))?;
                    let v = Value::String(t.name().to_owned());
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
                Ok(Value::Array(out))
            }
            (Kind::Tools, _) => Err("expected a list of tool names".into()),
        }
    }

    // a value typed on the command line
    fn parse_text(self, s: &str) -> Result<Value, String> {
        let t = s.trim();
        match self {
            Kind::Bool => match t.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Ok(Value::Boolean(true)),
                "false" | "no" | "off" | "0" => Ok(Value::Boolean(false)),
                _ => Err(format!("expected true or false, got '{s}'")),
            },
            Kind::Tools => {
                let items = t
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|x| !x.is_empty())
                    .map(|x| Value::String(x.to_owned()))
                    .collect();
                self.check(&Value::Array(items))
            }
            _ => self.check(&Value::String(t.to_owned())),
        }
    }
}

pub fn show(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Boolean(b) => b.to_string(),
        Value::Array(a) => a.iter().map(show).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

// the first and last line of a toml error: where, and what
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    table: Table,
    unknown: Vec<String>,
    retired_backend: bool,
}

pub struct Row {
    pub key: &'static str,
    pub value: String,
    pub source: Source,
}

impl Settings {
    // an error names the file and the key
    pub fn parse(text: &str, origin: &Path) -> Result<Self, String> {
        let mut table: Table =
            toml::from_str(text).map_err(|e| format!("{}: {}", origin.display(), brief(&e)))?;
        let bad = |key: &str, m: &str| format!("{}: key '{key}': {m}", origin.display());
        let mut unknown = Vec::new();
        let mut retired_backend = false;
        let tops: Vec<String> = table.keys().cloned().collect();
        for k in tops {
            if let Some(sp) = spec(&k) {
                if let Some(v) = table.get(&k).cloned() {
                    let n = sp.kind.check(&v).map_err(|m| bad(&k, &m))?;
                    table.insert(k, n);
                }
            } else if SECTIONS.contains(&k.as_str()) {
                let Some(Value::Table(sec)) = table.get_mut(&k) else {
                    return Err(bad(&k, "expected a table"));
                };
                let names: Vec<String> = sec.keys().cloned().collect();
                for n in names {
                    let dotted = format!("{k}.{n}");
                    let Some(sp) = spec(&dotted) else {
                        unknown.push(dotted);
                        continue;
                    };
                    if let Some(mut v) = sec.get(&n).cloned() {
                        if dotted == BACKEND_KEY && is_retired_backend(&v) {
                            v = Value::String(MacBackend::Auto.word().to_owned());
                            retired_backend = true;
                        }
                        let nv = sp.kind.check(&v).map_err(|m| bad(&dotted, &m))?;
                        sec.insert(n, nv);
                    }
                }
            } else {
                unknown.push(k);
            }
        }
        Ok(Self {
            table,
            unknown,
            retired_backend,
        })
    }

    // a missing file is empty settings
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut raw = Vec::new();
        match fs::File::open(path) {
            Ok(f) => {
                f.take(FILE_MAX + 1)
                    .read_to_end(&mut raw)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
        if raw.len() as u64 > FILE_MAX {
            return Err(format!("{}: larger than {FILE_MAX} bytes", path.display()));
        }
        let text =
            String::from_utf8(raw).map_err(|_| format!("{}: not valid UTF-8", path.display()))?;
        Self::parse(&text, path)
    }

    pub fn warnings(&self, origin: &Path) -> Vec<String> {
        let mut out: Vec<String> = self
            .unknown
            .iter()
            .map(|k| format!("{}: unknown key '{k}' ignored", origin.display()))
            .collect();
        if self.retired_backend {
            out.push(format!(
                "{}: {BACKEND_KEY} = \"kext\": kernel extension support was removed, using \"auto\"",
                origin.display()
            ));
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    fn lookup(&self, key: &str) -> Option<&Value> {
        match key.split_once('.') {
            Some((s, k)) => self.table.get(s)?.as_table()?.get(k),
            None => self.table.get(key),
        }
    }

    // the value in the file, if any
    pub fn get(&self, key: &str) -> Option<String> {
        self.lookup(key).map(show)
    }

    // the value in the file, or the built-in default; an unknown key is an error
    pub fn get_or_default(&self, key: &str) -> Result<String, String> {
        let sp = spec(key).ok_or_else(|| unknown_key(key))?;
        Ok(self.get(key).unwrap_or_else(|| sp.default.to_owned()))
    }

    pub fn set(&mut self, key: &str, text: &str) -> Result<(), String> {
        let sp = spec(key).ok_or_else(|| unknown_key(key))?;
        let v = sp
            .kind
            .parse_text(text)
            .map_err(|m| format!("key '{key}': {m}"))?;
        match key.split_once('.') {
            Some((s, k)) => {
                let e = self
                    .table
                    .entry(s.to_owned())
                    .or_insert_with(|| Value::Table(Table::new()));
                if let Value::Table(t) = e {
                    t.insert(k.to_owned(), v);
                }
            }
            None => {
                self.table.insert(key.to_owned(), v);
            }
        }
        Ok(())
    }

    // false when the key was not set
    pub fn unset(&mut self, key: &str) -> Result<bool, String> {
        spec(key).ok_or_else(|| unknown_key(key))?;
        Ok(match key.split_once('.') {
            Some((s, k)) => {
                let Some(Value::Table(t)) = self.table.get_mut(s) else {
                    return Ok(false);
                };
                let had = t.remove(k).is_some();
                if t.is_empty() {
                    self.table.remove(s);
                }
                had
            }
            None => self.table.remove(key).is_some(),
        })
    }

    pub fn to_text(&self) -> Result<String, String> {
        toml::to_string(&self.table).map_err(|e| e.to_string())
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = self.to_text().map_err(io::Error::other)?;
        write_file(path, text.as_bytes())
    }

    fn bool_of(&self, key: &str) -> Option<bool> {
        self.lookup(key)?.as_bool()
    }

    fn text_of(&self, key: &str) -> Option<&str> {
        self.lookup(key)?.as_str()
    }

    pub fn server(&self) -> Option<&str> {
        self.text_of("server")
    }

    pub fn cache_ram(&self) -> Option<bool> {
        self.bool_of("cache.ram")
    }

    pub fn cache_ram_max(&self) -> Option<u64> {
        config::parse_size(self.text_of("cache.ram_max")?).ok()
    }

    pub fn cache_size(&self) -> Option<u64> {
        config::parse_size(self.text_of("cache.size")?).ok()
    }

    pub fn macos_backend(&self) -> MacBackend {
        self.text_of(BACKEND_KEY)
            .and_then(MacBackend::parse)
            .unwrap_or_default()
    }

    pub fn allow_other(&self) -> bool {
        self.bool_of("mount.allow_other").unwrap_or(false)
    }

    pub fn all_interfaces(&self) -> bool {
        self.bool_of("network.all_interfaces").unwrap_or(false)
    }

    pub fn relay_vouch(&self) -> Vouch {
        self.text_of("relay.vouch")
            .and_then(Vouch::parse)
            .unwrap_or_default()
    }

    pub fn motion(&self) -> Motion {
        self.text_of("ui.motion")
            .and_then(Motion::parse)
            .unwrap_or_default()
    }

    pub fn theme(&self) -> Theme {
        self.text_of("ui.theme")
            .and_then(Theme::parse)
            .unwrap_or_default()
    }

    pub fn updates_check(&self) -> bool {
        self.bool_of("updates.check").unwrap_or(true)
    }

    pub fn build_defaults(&self) -> buildcache::Defaults {
        buildcache::Defaults {
            prefer_frust: self.bool_of("build.prefer_frust"),
            enabled: self.bool_of("build_cache.enabled"),
            tools: self
                .lookup("build_cache.tools")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().and_then(Tool::parse))
                        .collect()
                }),
        }
    }

    // every key with the layer its effective value comes from; flags are not visible here
    pub fn rows(&self, proj: Option<&buildcache::Config>, env_url: Option<&str>) -> Vec<Row> {
        SPECS
            .iter()
            .map(|sp| {
                let (value, source) = match sp.key {
                    "server" => match env_url.map(str::trim).filter(|u| !u.is_empty()) {
                        Some(u) => (u.to_owned(), Source::Env),
                        None => self.layered(sp, None),
                    },
                    "cache.ram" | "cache.ram_max" => {
                        let from_proj = proj
                            .filter(|c| c.ram.is_some() || c.ram_max.is_some())
                            .and_then(|c| {
                                if sp.key == "cache.ram" {
                                    Some(c.ram.unwrap_or(c.ram_max.is_some()).to_string())
                                } else {
                                    c.ram_max.map(|n| n.to_string())
                                }
                            });
                        self.layered(sp, from_proj)
                    }
                    "build_cache.enabled" => {
                        let p = proj
                            .filter(|c| c.enabled_explicit)
                            .map(|c| c.enabled.to_string());
                        self.layered(sp, p)
                    }
                    "build.prefer_frust" => {
                        let p = proj.and_then(|c| c.prefer_frust).map(|b| b.to_string());
                        self.layered(sp, p)
                    }
                    "build_cache.tools" => {
                        let p = proj
                            .and_then(|c| c.tools.as_ref())
                            .map(|t| t.iter().map(|x| x.name()).collect::<Vec<_>>().join(","));
                        self.layered(sp, p)
                    }
                    _ => self.layered(sp, None),
                };
                Row {
                    key: sp.key,
                    value,
                    source,
                }
            })
            .collect()
    }

    fn layered(&self, sp: &Spec, from_proj: Option<String>) -> (String, Source) {
        if let Some(v) = from_proj {
            return (v, Source::Proj);
        }
        match self.get(sp.key) {
            Some(v) => (v, Source::Config),
            None => (sp.default.to_owned(), Source::Default),
        }
    }
}

// where the file lives: PROJ_HOME (or a build-time home) keeps separate identities apart, otherwise XDG_CONFIG_HOME, otherwise ~/.config
pub fn path_from(
    proj_home: Option<&Path>,
    xdg: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = proj_home {
        return Some(p.join("config").join(FILE));
    }
    if let Some(x) = xdg {
        return Some(x.join("proj").join(FILE));
    }
    home.map(|h| h.join(".config").join("proj").join(FILE))
}

// on windows the config file sits with the other proj settings in roaming app data
#[cfg(windows)]
pub fn config_path() -> io::Result<PathBuf> {
    Ok(config::Dirs::discover()?.config.join(FILE))
}

#[cfg(unix)]
pub fn config_path() -> io::Result<PathBuf> {
    let home = config::abs_env("HOME");
    path_from(
        config::proj_home().as_deref(),
        config::abs_env("XDG_CONFIG_HOME").as_deref(),
        home.as_deref(),
    )
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "HOME is not set to an absolute path",
        )
    })
}

pub fn load_default() -> Result<(Settings, PathBuf), String> {
    let path = config_path().map_err(|e| format!("cannot locate the config file: {e}"))?;
    Settings::load(&path).map(|s| (s, path))
}

// unknown keys are reported once per process
pub fn warn_once(s: &Settings, path: &Path) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for w in s.warnings(path) {
            eprintln!("proj: {w}");
        }
    });
}

fn lenient() -> Settings {
    load_default().map(|(s, _)| s).unwrap_or_default()
}

// a broken file is reported by the commands that load it strictly; mounting falls back to auto
pub fn macos_backend() -> MacBackend {
    lenient().macos_backend()
}

pub fn ui_prefs() -> UiPrefs {
    prefs_of(&lenient())
}

pub fn prefs_of(s: &Settings) -> UiPrefs {
    UiPrefs {
        motion: s.motion(),
        theme: s.theme(),
    }
}

// 0700 directory, 0600 file, replaced atomically; a symlinked file is written through
pub fn write_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let path = crate::sys::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "config path has no directory")
    })?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "config path has no file name")
    })?;
    crate::sys::private::create_dir(dir)?;
    trust::write_atomic(dir, name, data)
}

// creates the commented template when the file is missing
pub fn ensure_file(path: &Path) -> io::Result<()> {
    if fs::metadata(path).is_ok() {
        return Ok(());
    }
    write_file(path, TEMPLATE.as_bytes())
}

pub fn env_url() -> Option<String> {
    env::var(crate::cloud::URL_ENV).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        env::temp_dir().join(format!("proj-settings-{tag}-{}", trust::hex(&r)))
    }

    fn parse(text: &str) -> Result<Settings, String> {
        Settings::parse(text, Path::new("/c/config.toml"))
    }

    #[test]
    fn a_full_file_parses_into_typed_values() {
        let s = parse(
            "server = \"http://localhost:3000/\"\n[cache]\nram = true\nram_max = \"4G\"\nsize = \"8G\"\n\
             [mount]\nmacos_backend = \"FSKit\"\nallow_other = true\n[network]\nall_interfaces = true\n\
             [ui]\nmotion = \"reduced\"\ntheme = \"dark\"\n[updates]\ncheck = true\n\
             [build_cache]\nenabled = false\ntools = [\"go\", \"nx\", \"go\"]\n",
        )
        .unwrap();
        assert_eq!(s.server(), Some("http://localhost:3000"));
        assert_eq!(s.cache_ram(), Some(true));
        assert_eq!(s.cache_ram_max(), Some(4 << 30));
        assert_eq!(s.cache_size(), Some(8 << 30));
        assert_eq!(s.macos_backend(), MacBackend::FsKit);
        assert!(s.allow_other() && s.all_interfaces() && s.updates_check());
        assert_eq!((s.motion(), s.theme()), (Motion::Reduced, Theme::Dark));
        let d = s.build_defaults();
        assert_eq!(d.enabled, Some(false));
        assert_eq!(d.tools, Some(vec![Tool::Go, Tool::Nx]));
        assert!(s.warnings(Path::new("/c")).is_empty());
    }

    #[test]
    fn a_guest_vouch_is_asked_about_unless_auto_is_set() {
        assert_eq!(Vouch::default(), Vouch::Ask);
        assert_eq!(parse("").unwrap().relay_vouch(), Vouch::Ask);
        assert_eq!(
            parse("[relay]\nvouch = \"ask\"\n").unwrap().relay_vouch(),
            Vouch::Ask
        );
        assert_eq!(
            parse("[relay]\nvouch = \"auto\"\n").unwrap().relay_vouch(),
            Vouch::Auto
        );
        let spec = SPECS.iter().find(|s| s.key == "relay.vouch").unwrap();
        assert_eq!(spec.default, "ask");
        assert!(TEMPLATE.contains("# vouch = \"ask\""));
    }

    #[test]
    fn every_macos_backend_word_parses_and_round_trips() {
        for (word, b) in [
            ("auto", MacBackend::Auto),
            ("native", MacBackend::Native),
            ("fskit", MacBackend::FsKit),
        ] {
            assert_eq!(MacBackend::parse(word), Some(b));
            assert_eq!(b.word(), word);
            let s = parse(&format!("[mount]\nmacos_backend = \"{word}\"")).unwrap();
            assert_eq!(s.macos_backend(), b);
        }
        assert_eq!(MacBackend::parse("macfuse"), None);
        assert_eq!(MacBackend::parse("kext"), None);
    }

    #[test]
    fn a_legacy_kext_backend_means_auto_and_warns_once_per_file() {
        for word in ["kext", "KEXT", " Kext "] {
            let s = parse(&format!("[mount]\nmacos_backend = \"{word}\"")).unwrap();
            assert_eq!(s.macos_backend(), MacBackend::Auto);
            assert_eq!(s.get(BACKEND_KEY).as_deref(), Some("auto"));
            let w = s.warnings(Path::new("/c/config.toml"));
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].contains("/c/config.toml") && w[0].contains("kernel extension"));
            assert!(w[0].contains("removed") && w[0].contains("auto"));
        }
        assert!(
            parse("[mount]\nmacos_backend = \"fskit\"")
                .unwrap()
                .warnings(Path::new("/c"))
                .is_empty()
        );
    }

    #[test]
    fn kext_is_not_accepted_when_setting_the_backend() {
        let mut s = Settings::default();
        let e = s.set(BACKEND_KEY, "kext").unwrap_err();
        assert!(e.contains("auto, native, fskit"), "{e}");
    }

    #[test]
    fn an_empty_file_gives_the_defaults() {
        let s = parse("").unwrap();
        assert!(s.is_empty());
        assert_eq!(s.macos_backend(), MacBackend::Auto);
        assert_eq!((s.motion(), s.theme()), (Motion::Full, Theme::Auto));
        assert!(s.updates_check() && !s.allow_other());
        assert_eq!(s.build_defaults(), buildcache::Defaults::default());
        assert_eq!(
            Settings::load(&scratch("missing")).unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn the_build_cache_is_off_by_default_and_on_only_when_set() {
        let s = Settings::default();
        assert_eq!(spec("build_cache.enabled").unwrap().default, "false");
        assert_eq!(s.get_or_default("build_cache.enabled").unwrap(), "false");
        assert_eq!(s.build_defaults().enabled, None);
        let mut s = Settings::default();
        s.set("build_cache.enabled", "true").unwrap();
        assert_eq!(s.build_defaults().enabled, Some(true));
    }

    #[test]
    fn unknown_keys_warn_and_are_kept() {
        let s = parse("colour = 1\n[ui]\nmotion = \"off\"\nglow = true\n[extra]\nx = 1\n").unwrap();
        let w = s.warnings(Path::new("/c/config.toml"));
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(
            w.iter()
                .any(|m| m.contains("'colour'") && m.contains("/c/config.toml"))
        );
        assert!(w.iter().any(|m| m.contains("'ui.glow'")));
        assert!(w.iter().any(|m| m.contains("'extra'")));
        assert_eq!(s.motion(), Motion::Off);
        let text = s.to_text().unwrap();
        assert!(text.contains("colour") && text.contains("glow"), "{text}");
    }

    #[test]
    fn invalid_values_name_the_file_and_the_key() {
        let bad = |text: &str, key: &str| {
            let e = parse(text).unwrap_err();
            assert!(
                e.contains("/c/config.toml") && e.contains(&format!("key '{key}'")),
                "{e}"
            );
        };
        bad("server = \"proj.sh\"", "server");
        bad("server = 3", "server");
        bad("[cache]\nram = \"yes\"", "cache.ram");
        bad("[cache]\nram_max = \"lots\"", "cache.ram_max");
        bad("[cache]\nsize = \"1K\"", "cache.size");
        bad("[mount]\nmacos_backend = \"fuse\"", "mount.macos_backend");
        bad("[ui]\nmotion = \"fast\"", "ui.motion");
        bad("[ui]\ntheme = 1", "ui.theme");
        bad("[updates]\ncheck = \"daily\"", "updates.check");
        bad("[build_cache]\ntools = [\"make\"]", "build_cache.tools");
        bad("[build_cache]\ntools = \"go\"", "build_cache.tools");
        bad("[build]\nprefer_frust = \"yes\"", "build.prefer_frust");
        bad("cache = 3", "cache");
        let e = parse("[cache").unwrap_err();
        assert!(e.starts_with("/c/config.toml:"), "{e}");
    }

    #[test]
    fn set_validates_stores_and_unset_removes() {
        let mut s = Settings::default();
        s.set("server", "http://localhost:3000/").unwrap();
        s.set("cache.ram", "on").unwrap();
        s.set("cache.ram_max", " 2g ").unwrap();
        s.set("build_cache.tools", "go, nx").unwrap();
        s.set("ui.theme", "Light").unwrap();
        s.set("build.prefer_frust", "off").unwrap();
        assert_eq!(s.get("build.prefer_frust").as_deref(), Some("false"));
        assert_eq!(s.build_defaults().prefer_frust, Some(false));
        assert_eq!(
            s.get_or_default("build.prefer_frust").as_deref(),
            Ok("false")
        );
        assert!(
            s.set("build.prefer_frust", "maybe")
                .unwrap_err()
                .contains("build.prefer_frust")
        );
        assert_eq!(s.get("server").as_deref(), Some("http://localhost:3000"));
        assert_eq!(s.get("cache.ram").as_deref(), Some("true"));
        assert_eq!(s.get("cache.ram_max").as_deref(), Some("2g"));
        assert_eq!(s.get("build_cache.tools").as_deref(), Some("go,nx"));
        assert_eq!(s.theme(), Theme::Light);
        let again = parse(&s.to_text().unwrap()).unwrap();
        assert_eq!(again, s);
        assert!(
            s.set("cache.ram", "maybe")
                .unwrap_err()
                .contains("cache.ram")
        );
        assert!(
            s.set("nope", "1")
                .unwrap_err()
                .contains("unknown key 'nope'")
        );
        assert!(s.set("cache.ram_max", "1M").is_err());
        assert_eq!(s.get("cache.ram").as_deref(), Some("true"));
        assert_eq!(s.unset("cache.ram"), Ok(true));
        assert_eq!(s.unset("cache.ram"), Ok(false));
        assert_eq!(s.unset("cache.ram_max"), Ok(true));
        assert!(!s.to_text().unwrap().contains("[cache]"));
        assert!(s.unset("nope").is_err());
    }

    #[test]
    fn the_path_follows_proj_home_then_xdg_then_home() {
        let p = |a: Option<&str>, b: Option<&str>, c: Option<&str>| {
            path_from(a.map(Path::new), b.map(Path::new), c.map(Path::new))
        };
        assert_eq!(
            p(Some("/ph"), Some("/x"), Some("/h")),
            Some("/ph/config/config.toml".into())
        );
        assert_eq!(
            p(None, Some("/x"), Some("/h")),
            Some("/x/proj/config.toml".into())
        );
        assert_eq!(
            p(None, None, Some("/h")),
            Some("/h/.config/proj/config.toml".into())
        );
        assert_eq!(p(None, None, None), None);
    }

    #[test]
    fn rows_show_the_layer_each_value_comes_from() {
        let mut s = Settings::default();
        s.set("cache.ram", "false").unwrap();
        s.set("build_cache.tools", "go").unwrap();
        let find = |rows: &[Row], k: &str| {
            let r = rows.iter().find(|r| r.key == k).unwrap();
            (r.value.clone(), r.source)
        };
        let rows = s.rows(None, None);
        assert_eq!(rows.len(), SPECS.len());
        assert_eq!(
            find(&rows, "server"),
            (DEFAULT_URL.to_owned(), Source::Default)
        );
        assert_eq!(find(&rows, "cache.ram"), ("false".into(), Source::Config));
        assert_eq!(find(&rows, "ui.motion"), ("full".into(), Source::Default));
        let rows = s.rows(None, Some("http://localhost:1"));
        assert_eq!(
            find(&rows, "server"),
            ("http://localhost:1".into(), Source::Env)
        );
        let proj = buildcache::Config {
            ram_max: Some(8 << 30),
            tools: Some(vec![Tool::Nx]),
            enabled: false,
            enabled_explicit: true,
            ..buildcache::Config::default()
        };
        let rows = s.rows(Some(&proj), None);
        assert_eq!(find(&rows, "cache.ram"), ("true".into(), Source::Proj));
        assert_eq!(
            find(&rows, "cache.ram_max"),
            ((8u64 << 30).to_string(), Source::Proj)
        );
        assert_eq!(
            find(&rows, "build_cache.tools"),
            ("nx".into(), Source::Proj)
        );
        assert_eq!(
            find(&rows, "build_cache.enabled"),
            ("false".into(), Source::Proj)
        );
        assert_eq!(
            find(&s.rows(None, None), "build.prefer_frust"),
            ("true".into(), Source::Default)
        );
        let off = buildcache::Config {
            prefer_frust: Some(false),
            ..buildcache::Config::default()
        };
        assert_eq!(
            find(&s.rows(Some(&off), None), "build.prefer_frust"),
            ("false".into(), Source::Proj)
        );
        let quiet = buildcache::Config::default();
        let rows = s.rows(Some(&quiet), None);
        assert_eq!(
            find(&rows, "build_cache.tools"),
            ("go".into(), Source::Config)
        );
        assert_eq!(
            find(&rows, "build_cache.enabled"),
            ("false".into(), Source::Default)
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_written_private_and_atomically() {
        let base = scratch("write");
        let path = base.join("nested").join(FILE);
        let mut s = Settings::default();
        s.set("ui.motion", "off").unwrap();
        s.save(&path).unwrap();
        assert_eq!(crate::sys::mode_of(&path) & 0o777, 0o600);
        assert_eq!(crate::sys::mode_of(path.parent().unwrap()) & 0o777, 0o700);
        assert_eq!(Settings::load(&path).unwrap().motion(), Motion::Off);
        s.set("ui.motion", "reduced").unwrap();
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap().motion(), Motion::Reduced);
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(leftovers.len(), 1);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_symlinked_file_is_written_through() {
        let base = scratch("link");
        fs::create_dir_all(&base).unwrap();
        let real = base.join("real.toml");
        let link = base.join(FILE);
        fs::write(&real, "").unwrap();
        crate::sys::symlink(&real, &link).unwrap();
        let mut s = Settings::default();
        s.set("updates.check", "true").unwrap();
        s.save(&link).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(Settings::load(&real).unwrap().updates_check());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_template_is_valid_and_empty_of_settings() {
        let base = scratch("tpl");
        let path = base.join(FILE);
        ensure_file(&path).unwrap();
        let s = Settings::load(&path).unwrap();
        assert!(s.is_empty());
        let before = fs::read(&path).unwrap();
        ensure_file(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn every_spec_has_a_default_that_is_itself_valid_where_it_is_a_value() {
        for sp in SPECS {
            match sp.kind {
                Kind::Bool | Kind::Choice(_) | Kind::Url => {
                    assert!(sp.kind.parse_text(sp.default).is_ok(), "{}", sp.key);
                }
                Kind::Size | Kind::Tools => {}
            }
        }
    }
}
