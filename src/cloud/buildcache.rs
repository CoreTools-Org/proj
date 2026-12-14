// points each detected toolchain at the cloud cache through env vars only; also the `proj gocache` program

use crate::cloud::{Account, api::Me, require_account};
use crate::config::{self, Dirs};
use crate::crypto::trust::hex;
use crate::links;
use crossbeam_channel::unbounded;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

pub const PROJ_FILE: &str = ".proj";
pub const PLAN: &str = "cache";
pub const NAMESPACE_ENV: &str = "PROJ_CACHE_NAMESPACE";
// per-namespace tokens in cloud.json; the legacy account-wide one lives under "cache_token" and is left alone
const TOKENS_KEY: &str = "cache_tokens";
const TOKEN_NAME_MAX: usize = 100;
const ACCOUNT_MAX: u64 = 64 << 10;
const PROJ_FILE_MAX: u64 = 64 << 10;
const NAMESPACE_MAX: usize = 64;
const BOUND_NAMESPACE_MAX: usize = 128;
const NAMESPACE_LABEL_MAX: usize = 40;
const NAMESPACE_HASH_LEN: usize = 16;
const GO_LOCAL_MAX: u64 = 2 << 30;
const GO_OBJECT_MAX: u64 = 2 << 30;
// the largest object decompressed into memory; bigger ones travel raw and are written to disk from the body
const GO_LZ4_MAX: u64 = 64 << 20;
const PRUNE_EVERY: u32 = 256;
const PRUNE_TO_PCT: u64 = 90;
const SOURCE_EXT: [&str; 10] = ["c", "cc", "cpp", "cxx", "cu", "m", "mm", "h", "hpp", "hh"];
// remote lookups and uploads of one go command run in parallel; uploads stay under the server's 4 per token
const GO_GET_WORKERS: usize = 8;
const GO_PUT_WORKERS: usize = 3;
const GO_PUT_TRIES: u32 = 4;
// an output is only uploaded when rebuilding it took longer than downloading it would
const GO_FETCH_BYTES_PER_MS: u64 = 25 << 10;
const GO_MIN_SAVED_MS: u64 = 5;
// a unix socket path must fit in sockaddr_un on every platform
const SOCKET_PATH_MAX: usize = 100;
// rust crates that read these with env! are cached per checkout instead of sharing another checkout's path
const SCCACHE_VERBATIM_ENV: &str = "CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH";
const SCCACHE_DISK_SIZE: &str = "10G";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Sccache,
    Ccache,
    Go,
    Gradle,
    Maven,
    Bazel,
    Turbo,
    Nx,
}

impl Tool {
    pub const ALL: [Tool; 8] = [
        Tool::Sccache,
        Tool::Ccache,
        Tool::Go,
        Tool::Gradle,
        Tool::Maven,
        Tool::Bazel,
        Tool::Turbo,
        Tool::Nx,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tool::Sccache => "sccache",
            Tool::Ccache => "ccache",
            Tool::Go => "go",
            Tool::Gradle => "gradle",
            Tool::Maven => "maven",
            Tool::Bazel => "bazel",
            Tool::Turbo => "turbo",
            Tool::Nx => "nx",
        }
    }

    pub fn parse(s: &str) -> Option<Tool> {
        Tool::ALL.into_iter().find(|t| t.name() == s)
    }

    // the program that must be installed for the tool to use the cache
    pub fn binary(self) -> &'static str {
        match self {
            Tool::Maven => "mvn",
            t => t.name(),
        }
    }
}

pub fn which(bin: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| fs::metadata(d.join(bin)).is_ok_and(|m| m.is_file()))
}

fn has_sources(root: &Path) -> bool {
    [root.to_path_buf(), root.join("src")].iter().any(|d| {
        fs::read_dir(d).is_ok_and(|rd| {
            rd.flatten().any(|e| {
                e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| SOURCE_EXT.contains(&x))
            })
        })
    })
}

// only tools whose markers exist; `have` says whether a program is installed (it picks sccache or ccache for C-family code)
pub fn detect(root: &Path, have: &dyn Fn(&str) -> bool) -> Vec<Tool> {
    let any = |names: &[&str]| names.iter().any(|n| root.join(n).exists());
    let mut out: Vec<Tool> = Vec::new();
    let push = |t: Tool, out: &mut Vec<Tool>| {
        if !out.contains(&t) {
            out.push(t);
        }
    };
    if any(&["Cargo.toml"]) {
        push(Tool::Sccache, &mut out);
    }
    let c_family = any(&["CMakeLists.txt", "meson.build", "configure.ac"])
        || (any(&["Makefile", "makefile", "GNUmakefile"]) && has_sources(root));
    if c_family && !out.contains(&Tool::Sccache) {
        push(
            if have("sccache") {
                Tool::Sccache
            } else {
                Tool::Ccache
            },
            &mut out,
        );
    }
    if any(&["go.mod"]) {
        push(Tool::Go, &mut out);
    }
    if any(&[
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ]) {
        push(Tool::Gradle, &mut out);
    }
    if any(&["pom.xml"]) {
        push(Tool::Maven, &mut out);
    }
    if any(&[
        "WORKSPACE",
        "WORKSPACE.bazel",
        "MODULE.bazel",
        ".bazelversion",
    ]) {
        push(Tool::Bazel, &mut out);
    }
    if any(&["turbo.json"]) {
        push(Tool::Turbo, &mut out);
    }
    if any(&["nx.json"]) {
        push(Tool::Nx, &mut out);
    }
    out
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    cache: Option<RawCache>,
    build: Option<RawBuild>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBuild {
    prefer_frust: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCache {
    enabled: Option<bool>,
    tools: Option<Vec<String>>,
    namespace: Option<String>,
    ram: Option<bool>,
    ram_max: Option<String>,
    trimpath: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    // whether .proj said so, so the central config only fills what it left out
    pub enabled_explicit: bool,
    pub tools: Option<Vec<Tool>>,
    pub namespace: Option<String>,
    // the guest's RAM read cache: [cache] ram and ram_max
    pub ram: Option<bool>,
    pub ram_max: Option<u64>,
    // [cache] trimpath: go builds with -trimpath so cache keys do not depend on the checkout or home dir
    pub trimpath: bool,
    // [build] prefer_frust: use frust instead of plain cargo when it is installed
    pub prefer_frust: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_explicit: false,
            tools: None,
            namespace: None,
            ram: None,
            ram_max: None,
            trimpath: true,
            prefer_frust: None,
        }
    }
}

// the [build_cache] and [build] defaults of the central config
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Defaults {
    pub enabled: Option<bool>,
    pub tools: Option<Vec<Tool>>,
    pub prefer_frust: Option<bool>,
}

// .proj wins; the central defaults fill what it leaves out
pub fn effective_config(root: &Path, central: &Defaults) -> Result<Config, String> {
    let mut c = load_config(root)?;
    if !c.enabled_explicit {
        c.enabled = central.enabled.unwrap_or(false);
    }
    if c.tools.is_none() {
        c.tools = central.tools.clone();
    }
    c.prefer_frust = c.prefer_frust.or(central.prefer_frust);
    Ok(c)
}

pub fn valid_namespace(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= NAMESPACE_MAX
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn parse_config(text: &str) -> Result<Config, String> {
    let raw: RawFile = toml::from_str(text).map_err(|e| e.to_string())?;
    let prefer_frust = raw.build.and_then(|b| b.prefer_frust);
    let Some(c) = raw.cache else {
        return Ok(Config {
            prefer_frust,
            ..Config::default()
        });
    };
    let tools = match c.tools {
        None => None,
        Some(names) => {
            let mut out = Vec::new();
            for n in names {
                let t = Tool::parse(&n).ok_or_else(|| {
                    let all: Vec<&str> = Tool::ALL.iter().map(|t| t.name()).collect();
                    format!(
                        "[cache] tools: unknown tool '{n}' (known: {})",
                        all.join(", ")
                    )
                })?;
                if !out.contains(&t) {
                    out.push(t);
                }
            }
            Some(out)
        }
    };
    if let Some(ns) = &c.namespace
        && !valid_namespace(ns)
    {
        return Err(format!(
            "[cache] namespace '{ns}' must be 1-{NAMESPACE_MAX} characters of letters, digits, '.', '_' or '-'"
        ));
    }
    let ram_max = match &c.ram_max {
        Some(s) => Some(config::parse_size(s).map_err(|e| format!("[cache] ram_max: {e}"))?),
        None => None,
    };
    Ok(Config {
        enabled: c.enabled.unwrap_or(false),
        enabled_explicit: c.enabled.is_some(),
        tools,
        namespace: c.namespace,
        ram: c.ram,
        ram_max,
        trimpath: c.trimpath.unwrap_or(true),
        prefer_frust,
    })
}

// .proj is a tracked, world-readable file, so the private-file reader does not apply
fn read_plain(p: &Path, max: u64) -> io::Result<Vec<u8>> {
    use io::Read;
    let mut out = Vec::new();
    fs::File::open(p)?.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("larger than {max} bytes"),
        ));
    }
    Ok(out)
}

// a missing .proj is the default; an unreadable or invalid one is an error naming the file
pub fn load_config(root: &Path) -> Result<Config, String> {
    let p = root.join(PROJ_FILE);
    let raw = match read_plain(&p, PROJ_FILE_MAX) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let text = String::from_utf8(raw).map_err(|_| format!("{}: not valid UTF-8", p.display()))?;
    parse_config(&text).map_err(|e| format!("{}: {e}", p.display()))
}

pub struct Ctx<'a> {
    pub url: &'a str,
    pub token: &'a str,
    pub namespace: &'a str,
    pub exe: &'a Path,
    pub state: &'a Path,
    pub root: &'a Path,
    // the caller's environment: values it already has are extended, not replaced
    pub env: &'a dyn Fn(&str) -> Option<String>,
    // frust's compile cache is already the local tier in front of sccache
    pub frust: bool,
    pub trimpath: bool,
}

// how a list of paths is joined in one environment variable
const PATH_LIST_SEP: char = if cfg!(windows) { ';' } else { ':' };

impl Ctx<'_> {
    fn base(&self, tool: &str) -> String {
        format!(
            "{}/v1/cache/{tool}/{}",
            self.url.trim_end_matches('/'),
            self.namespace
        )
    }

    fn var(&self, k: &str) -> Option<String> {
        (self.env)(k).filter(|v| !v.is_empty())
    }

    // path prefixes stripped from sccache keys: the checkout and the cargo home, which differ per machine
    fn basedirs(&self) -> String {
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let cargo_home = self
            .var("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| self.var(home).map(|h| Path::new(&h).join(".cargo")));
        let mut dirs: Vec<String> = self
            .var("SCCACHE_BASEDIRS")
            .map(|v| v.split(PATH_LIST_SEP).map(str::to_owned).collect())
            .unwrap_or_default();
        for d in [Some(self.root.to_path_buf()), cargo_home]
            .into_iter()
            .flatten()
        {
            let s = d.display().to_string();
            if d.is_absolute() && !s.contains(PATH_LIST_SEP) && !dirs.contains(&s) {
                dirs.push(s);
            }
        }
        dirs.retain(|d| !d.is_empty());
        dirs.join(&PATH_LIST_SEP.to_string())
    }

    // one sccache server per project and cache, since the server keeps the endpoint and basedirs it started with
    fn sccache_socket(&self) -> Option<String> {
        let mut h = blake3::Hasher::new();
        for part in [
            self.url,
            self.namespace,
            self.token,
            &self.root.display().to_string(),
        ] {
            h.update(part.as_bytes());
            h.update(&[0]);
        }
        let name = format!("proj-sccache-{}.sock", &h.finalize().to_hex()[..16]);
        let candidates = [
            self.var("XDG_RUNTIME_DIR"),
            self.var("TMPDIR"),
            Some(self.state.display().to_string()),
        ];
        candidates
            .into_iter()
            .flatten()
            .map(|d| Path::new(&d).join(&name))
            .find(|p| p.as_os_str().len() < SOCKET_PATH_MAX && p.parent().is_some_and(private_dir))
            .map(|p| p.display().to_string())
    }

    // plain make and autotools builds take the compiler from CC and CXX; cmake and meson have their own launchers
    fn wraps_cc(&self) -> bool {
        let has = |n: &str| self.root.join(n).exists();
        !has("CMakeLists.txt")
            && !has("meson.build")
            && !has("Cargo.toml")
            && [
                "Makefile",
                "makefile",
                "GNUmakefile",
                "configure.ac",
                "configure",
            ]
            .iter()
            .any(|n| has(n))
    }

    fn launch(&self, launcher: &str, var: &str, default: &str) -> Option<(String, String)> {
        let cur = self.var(var).unwrap_or_else(|| default.to_owned());
        let first = cur.split_whitespace().next().unwrap_or("");
        let base = Path::new(first)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        (base != "ccache" && base != "sccache").then(|| kv(var, format!("{launcher} {cur}")))
    }

    pub fn bazelrc(&self) -> PathBuf {
        self.state.join("bazelrc")
    }

    pub fn gradle_init(&self) -> PathBuf {
        self.state.join("gradle-init.gradle")
    }

    pub fn maven_config(&self) -> PathBuf {
        self.state.join("maven-build-cache.xml")
    }
}

// extra leading arguments for a program, since bazel and gradle take their cache config on the command line
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inject {
    pub programs: Vec<&'static str>,
    pub args: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Wiring {
    pub env: Vec<(String, String)>,
    pub inject: Vec<Inject>,
    pub files: Vec<(PathBuf, String)>,
}

fn kv(k: &str, v: impl Into<String>) -> (String, String) {
    (k.to_owned(), v.into())
}

// only a directory of this user that nobody else can enter may hold a socket the build talks to
fn private_dir(d: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(d).is_ok_and(|m| {
            m.is_dir() && m.uid() == rustix::process::getuid().as_raw() && m.mode() & 0o077 == 0
        })
    }
    #[cfg(windows)]
    {
        crate::sys::paths::canonicalize(d).is_ok_and(|c| crate::sys::private::check_dir(&c).is_ok())
    }
}

pub fn wire(tools: &[Tool], c: &Ctx) -> Wiring {
    let mut w = Wiring::default();
    for t in tools {
        match t {
            // frust hands the environment to cargo unchanged: its local cache sits in front, sccache stays the remote tier
            Tool::Sccache => {
                w.env.extend([
                    kv("RUSTC_WRAPPER", "sccache"),
                    kv("SCCACHE_WEBDAV_ENDPOINT", c.base("sccache")),
                    kv("SCCACHE_WEBDAV_TOKEN", c.token),
                    // the server needs no directories, so the PROPFIND and MKCOL before each upload are wasted requests
                    kv("SCCACHE_WEBDAV_DISABLE_CREATE_DIR", "true"),
                    kv("SCCACHE_BASEDIRS", c.basedirs()),
                    kv("SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS", SCCACHE_VERBATIM_ENV),
                    kv("CMAKE_C_COMPILER_LAUNCHER", "sccache"),
                    kv("CMAKE_CXX_COMPILER_LAUNCHER", "sccache"),
                    kv("CMAKE_CUDA_COMPILER_LAUNCHER", "sccache"),
                ]);
                if let Some(sock) = c.sccache_socket() {
                    w.env.push(kv("SCCACHE_SERVER_UDS", sock));
                }
                if !c.frust {
                    w.env.push(kv("SCCACHE_MULTILEVEL_CHAIN", "disk,webdav"));
                    if c.var("SCCACHE_DIR").is_none() && c.var("SCCACHE_CACHE_SIZE").is_none() {
                        w.env.push(kv("SCCACHE_CACHE_SIZE", SCCACHE_DISK_SIZE));
                    }
                }
                if c.wraps_cc() {
                    w.env.extend(
                        [
                            c.launch("sccache", "CC", "cc"),
                            c.launch("sccache", "CXX", "c++"),
                        ]
                        .into_iter()
                        .flatten(),
                    );
                }
            }
            Tool::Ccache => {
                w.env.extend([
                    kv(
                        "CCACHE_REMOTE_STORAGE",
                        format!("{}|bearer-token={}", c.base("ccache"), c.token),
                    ),
                    kv("CCACHE_MAXSIZE", "2G"),
                    kv("CCACHE_BASEDIR", c.root.display().to_string()),
                    kv("CCACHE_NOHASHDIR", "true"),
                    kv("CMAKE_C_COMPILER_LAUNCHER", "ccache"),
                    kv("CMAKE_CXX_COMPILER_LAUNCHER", "ccache"),
                    kv("CMAKE_CUDA_COMPILER_LAUNCHER", "ccache"),
                ]);
                if c.wraps_cc() {
                    w.env.extend(
                        [
                            c.launch("ccache", "CC", "cc"),
                            c.launch("ccache", "CXX", "c++"),
                        ]
                        .into_iter()
                        .flatten(),
                    );
                }
            }
            Tool::Go => {
                w.env
                    .push(kv("GOCACHEPROG", format!("{} gocache", c.exe.display())));
                let flags = c.var("GOFLAGS").unwrap_or_default();
                if c.trimpath
                    && !flags
                        .split_whitespace()
                        .any(|f| f.trim_start_matches('-').starts_with("trimpath"))
                {
                    w.env.push(kv(
                        "GOFLAGS",
                        format!("{flags} -trimpath").trim_start().to_owned(),
                    ));
                }
            }
            Tool::Gradle => {
                let init = c.gradle_init();
                w.env.push(kv(
                    "PROJ_CACHE_URL_GRADLE",
                    format!("{}/", c.base("gradle")),
                ));
                w.env.push(kv("PROJ_CACHE_TOKEN", c.token));
                w.files.push((init.clone(), GRADLE_INIT.to_owned()));
                w.inject.push(Inject {
                    programs: vec!["gradle", "gradlew"],
                    args: vec!["-I".into(), init.display().to_string()],
                });
            }
            Tool::Maven => {
                let cfg = c.maven_config();
                let url = c
                    .base("maven")
                    .replacen("://", &format!("://proj:{}@", c.token), 1);
                w.files.push((cfg.clone(), maven_config_xml(&url)));
                w.env.push(kv(
                    "MAVEN_ARGS",
                    format!("-Dmaven.build.cache.configPath={}", cfg.display()),
                ));
            }
            Tool::Bazel => {
                let rc = c.bazelrc();
                w.files.push((
                    rc.clone(),
                    format!(
                        // a fixed action PATH keeps keys the same on machines with different shells
                        "build --remote_cache={}\nbuild --remote_header=Authorization=Bearer {}\nbuild --incompatible_strict_action_env\n",
                        c.base("bazel"),
                        c.token
                    ),
                ));
                w.inject.push(Inject {
                    programs: vec!["bazel", "bazelisk"],
                    args: vec![format!("--bazelrc={}", rc.display())],
                });
            }
            Tool::Turbo => {
                w.env.extend([
                    kv(
                        "TURBO_API",
                        format!("{}/v1/cache/turbo", c.url.trim_end_matches('/')),
                    ),
                    kv("TURBO_TOKEN", c.token),
                    kv("TURBO_TEAM", "proj"),
                ]);
            }
            Tool::Nx => {
                w.env.extend([
                    kv(
                        "NX_SELF_HOSTED_REMOTE_CACHE_SERVER",
                        format!("{}/v1/cache/nx", c.url.trim_end_matches('/')),
                    ),
                    kv("NX_SELF_HOSTED_REMOTE_CACHE_ACCESS_TOKEN", c.token),
                ]);
            }
        }
    }
    w.env.push(kv(NAMESPACE_ENV, c.namespace));
    // a variable two tools both set (the cmake launchers) keeps its first value
    let mut seen: Vec<String> = Vec::new();
    w.env.retain(|(k, _)| {
        let fresh = !seen.contains(k);
        seen.push(k.clone());
        fresh
    });
    w
}

const GRADLE_INIT: &str = "gradle.settingsEvaluated { settings ->
    settings.buildCache {
        remote(HttpBuildCache) {
            url = uri(System.getenv('PROJ_CACHE_URL_GRADLE'))
            allowInsecureProtocol = url.scheme == 'http' && (url.host == 'localhost' || url.host == '::1' || url.host == '[::1]' || url.host ==~ /127(\\.\\d{1,3}){3}/)
            useExpectContinue = true
            credentials {
                username = 'proj'
                password = System.getenv('PROJ_CACHE_TOKEN')
            }
            push = true
        }
    }
    gradle.startParameter.setBuildCacheEnabled(true)
}
";

fn maven_config_xml(url: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<cache xmlns=\"http://maven.apache.org/BUILD-CACHE-CONFIG/1.0.0\">\n  <configuration>\n    <enabled>true</enabled>\n    <remote enabled=\"true\" saveToRemote=\"true\" id=\"proj\">\n      <url>{url}</url>\n    </remote>\n  </configuration>\n</cache>\n"
    )
}

// writes the generated helper files into the state dir; they hold the token, so they are 0600
pub fn write_files(w: &Wiring) -> io::Result<()> {
    for (path, text) in &w.files {
        let (dir, name) = match (path.parent(), path.file_name().and_then(|n| n.to_str())) {
            (Some(d), Some(n)) => (d, n),
            _ => return Err(io::Error::other("bad helper file path")),
        };
        config::write_private(dir, name, text.as_bytes())?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    pub fn parse(s: &str) -> Option<Shell> {
        match s {
            "bash" | "sh" => Some(Shell::Bash),
            "zsh" => Some(Shell::Zsh),
            "fish" => Some(Shell::Fish),
            _ => None,
        }
    }

    pub fn detect() -> Shell {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| Shell::parse(s.rsplit('/').next().unwrap_or("")))
            .unwrap_or(Shell::Bash)
    }
}

pub(crate) fn quote(shell: Shell, v: &str) -> String {
    match shell {
        Shell::Fish => format!("'{}'", v.replace('\\', "\\\\").replace('\'', "\\'")),
        _ => format!("'{}'", v.replace('\'', "'\\''")),
    }
}

// exports for the enabled tools, plus aliases for the programs that take their config as arguments
pub fn render(shell: Shell, w: &Wiring) -> String {
    let mut out = String::new();
    for (k, v) in &w.env {
        match shell {
            Shell::Fish => out.push_str(&format!("set -gx {k} {}\n", quote(shell, v))),
            _ => out.push_str(&format!("export {k}={}\n", quote(shell, v))),
        }
    }
    for i in &w.inject {
        let Some(p) = i.programs.first() else {
            continue;
        };
        let line = format!(
            "{p} {}",
            i.args
                .iter()
                .map(|a| quote(shell, a))
                .collect::<Vec<_>>()
                .join(" ")
        );
        match shell {
            Shell::Fish => out.push_str(&format!("alias {p} {}\n", quote(shell, &line))),
            _ => out.push_str(&format!("alias {p}={}\n", quote(shell, &line))),
        }
    }
    out
}

// puts the injected arguments after the program name when it is one that needs them
pub fn inject_args(argv: &mut Vec<String>, w: &Wiring) {
    let Some(first) = argv.first() else { return };
    let base = Path::new(first)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    if let Some(i) = w
        .inject
        .iter()
        .find(|i| i.programs.contains(&base.as_str()))
    {
        for (n, a) in i.args.iter().enumerate() {
            argv.insert(1 + n, a.clone());
        }
    }
}

pub fn plan_ok(me: &Me) -> bool {
    me.plan.state == "active" && me.plan.name.as_deref() == Some(PLAN)
}

fn read_account_json(dirs: &Dirs) -> Option<Value> {
    let raw = config::read_private(&Account::path(dirs), ACCOUNT_MAX).ok()?;
    serde_json::from_slice(&raw).ok()
}

// the token bound to `namespace`; the legacy account-wide token in cloud.json is never returned
pub fn stored_token(dirs: &Dirs, namespace: &str) -> Option<String> {
    read_account_json(dirs)?
        .get(TOKENS_KEY)?
        .get(namespace)?
        .get("token")?
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

// kept inside cloud.json, which is already 0600 in the private config dir; other keys stay as they are
pub fn store_token(dirs: &Dirs, namespace: &str, id: &str, token: &str) -> io::Result<()> {
    let mut v = read_account_json(dirs)
        .ok_or_else(|| io::Error::other("cloud.json is missing or invalid"))?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| io::Error::other("cloud.json is not an object"))?;
    let tokens = obj
        .entry(TOKENS_KEY)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| io::Error::other("cache_tokens in cloud.json is not an object"))?;
    tokens.insert(namespace.into(), json!({ "id": id, "token": token }));
    let bytes = serde_json::to_vec_pretty(&v).map_err(io::Error::other)?;
    config::write_private(&dirs.config, crate::cloud::ACCOUNT_FILE, &bytes)
}

// the cloud project this directory is linked to on the account's server
fn linked_project_id(dirs: &Dirs, root: &Path, url: &str) -> Result<Option<String>, String> {
    let link =
        links::nearest(dirs, root).map_err(|e| format!("cannot read the directory links: {e}"))?;
    Ok(link.filter(|l| l.url == url).map(|l| l.project_id))
}

// the partition a build's token is bound to: the linked project's id, else a stable name for this machine
// only; a .proj namespace is a seed for the latter and never selects a partition by itself
pub fn cache_namespace(
    linked: Option<&str>,
    configured: Option<&str>,
    dir_name: &str,
    machine_id: &str,
) -> String {
    if let Some(id) = linked.filter(|id| bound_namespace_ok(id)) {
        return id.to_owned();
    }
    let seed = configured.unwrap_or(dir_name);
    let mut h = Sha256::new();
    for part in [seed, machine_id] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    let digest = hex(&h.finalize());
    let label: String = sanitize_namespace(seed)
        .chars()
        .take(NAMESPACE_LABEL_MAX)
        .collect();
    format!("{label}-{}", &digest[..NAMESPACE_HASH_LEN])
}

// what the server accepts as a token namespace
pub fn bound_namespace_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= BOUND_NAMESPACE_MAX
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub fn state_dir(dirs: &Dirs) -> PathBuf {
    dirs.state.join("cache-tools")
}

pub struct Prepared {
    pub wiring: Option<Wiring>,
    pub tools: Vec<Tool>,
    // one-line messages for the user; none of them is fatal
    pub notices: Vec<String>,
}

// resolves the setup for `root`: Err only for an invalid .proj; everything else becomes a notice
pub fn prepare(dirs: &Dirs, root: &Path, central: &Defaults) -> Result<Prepared, String> {
    let cfg = effective_config(root, central)?;
    let off = |notice: Option<String>| Prepared {
        wiring: None,
        tools: Vec::new(),
        notices: notice.into_iter().collect(),
    };
    if !cfg.enabled {
        return Ok(off(None));
    }
    let tools = cfg.tools.clone().unwrap_or_else(|| detect(root, &which));
    if tools.is_empty() {
        return Ok(off(None));
    }
    let mut notices = Vec::new();
    let account = match require_account(dirs) {
        Ok(a) => a,
        Err(e) => {
            return Ok(Prepared {
                wiring: None,
                tools,
                notices: vec![format!("build cache off: {e}")],
            });
        }
    };
    let api = account.api();
    match api.me() {
        Ok(me) if plan_ok(&me) => {}
        Ok(_) => {
            let msg = format!(
                "build cache off: it needs the cache plan; see {}",
                account.cfg().pricing_url()
            );
            return Ok(Prepared {
                wiring: None,
                tools,
                notices: vec![msg],
            });
        }
        Err(e) => {
            return Ok(Prepared {
                wiring: None,
                tools,
                notices: vec![format!("build cache off: {e}")],
            });
        }
    }
    let linked = match linked_project_id(dirs, root, &account.url) {
        Ok(id) => id,
        Err(e) => {
            notices.push(format!("{e}; using a namespace local to this machine"));
            None
        }
    };
    let dir = links::normalize(root).unwrap_or_else(|_| root.to_path_buf());
    let namespace = cache_namespace(
        linked.as_deref(),
        cfg.namespace.as_deref(),
        config::project_name(&dir).as_str(),
        &account.machine_id,
    );
    let token = match stored_token(dirs, &namespace) {
        Some(t) => t,
        None => {
            let machine = config::machine_name(None)
                .map(|n| n.as_str().to_owned())
                .unwrap_or_else(|_| "proj".into());
            let name: String = format!("{machine} {namespace}")
                .chars()
                .take(TOKEN_NAME_MAX)
                .collect();
            match api.create_cache_token(&name, Some(&namespace)) {
                Ok(t) => {
                    if let Err(e) = store_token(dirs, &namespace, &t.id, &t.token) {
                        notices.push(format!("could not store the cache token: {e}"));
                    }
                    t.token
                }
                Err(e) => {
                    return Ok(Prepared {
                        wiring: None,
                        tools,
                        notices: vec![format!("build cache off: {e}")],
                    });
                }
            }
        }
    };
    let missing: Vec<&str> = tools
        .iter()
        .map(|t| t.binary())
        .filter(|b| !which(b))
        .collect();
    if !missing.is_empty() {
        notices.push(format!(
            "not installed, so not cached: {}",
            missing.join(", ")
        ));
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate this program: {e}"))?;
    let state = state_dir(dirs);
    let env = |k: &str| std::env::var(k).ok();
    let ctx = Ctx {
        url: &account.url,
        token: &token,
        namespace: &namespace,
        exe: &exe,
        state: &state,
        root,
        env: &env,
        frust: crate::run::frust::wanted(root),
        trimpath: cfg.trimpath,
    };
    let active: Vec<Tool> = tools
        .iter()
        .copied()
        .filter(|t| which(t.binary()) || *t == Tool::Go)
        .collect();
    let w = wire(&active, &ctx);
    write_files(&w).map_err(|e| format!("cannot write the cache helper files: {e}"))?;
    Ok(Prepared {
        wiring: Some(w),
        tools,
        notices,
    })
}

fn sanitize_namespace(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(NAMESPACE_MAX)
        .collect();
    if t.is_empty() { "project".into() } else { t }
}

// ---- go cache program (cmd/go GOCACHEPROG protocol: json lines on stdin and stdout) ----

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(src: &[u8]) -> String {
    let mut s = String::with_capacity(src.len().div_ceil(3) * 4);
    for c in src.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let t = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(t.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in t {
        let v = B64.iter().position(|x| *x == b)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct GoRequest {
    #[serde(rename = "ID")]
    pub id: i64,
    #[serde(rename = "Command")]
    pub command: String,
    #[serde(rename = "ActionID", default)]
    pub action_id: Option<String>,
    #[serde(rename = "OutputID", default)]
    pub output_id: Option<String>,
    #[serde(rename = "BodySize", default)]
    pub body_size: u64,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct GoResponse {
    #[serde(rename = "ID")]
    pub id: i64,
    #[serde(rename = "Err", skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    #[serde(rename = "KnownCommands", skip_serializing_if = "Option::is_none")]
    pub known: Option<Vec<String>>,
    #[serde(rename = "Miss", skip_serializing_if = "is_false")]
    pub miss: bool,
    #[serde(rename = "OutputID", skip_serializing_if = "Option::is_none")]
    pub output_id: Option<String>,
    #[serde(rename = "Size", skip_serializing_if = "is_zero")]
    pub size: u64,
    #[serde(rename = "DiskPath", skip_serializing_if = "Option::is_none")]
    pub disk_path: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

pub trait Remote: Sync {
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    // true once the server has it
    fn put(&self, key: &str, data: &[u8]) -> bool;
}

// best effort: any failure is a miss or a skipped upload, never an error for the go command
pub struct HttpRemote {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl HttpRemote {
    pub fn new(base: String, token: String) -> Self {
        // every worker keeps its connection between requests
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_idle_connections_per_host(GO_GET_WORKERS + GO_PUT_WORKERS)
                .timeout_connect(Some(Duration::from_secs(10)))
                .timeout_recv_response(Some(Duration::from_secs(60)))
                .build(),
        );
        Self { base, token, agent }
    }
}

impl Remote for HttpRemote {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        let mut r = self
            .agent
            .get(format!("{}/{key}", self.base))
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .ok()?;
        if r.status().as_u16() != 200 {
            let _ = r.body_mut().with_config().limit(64 << 10).read_to_vec();
            return None;
        }
        r.body_mut()
            .with_config()
            .limit(GO_OBJECT_MAX + 4096)
            .read_to_vec()
            .ok()
    }

    fn put(&self, key: &str, data: &[u8]) -> bool {
        if data.len() as u64 > GO_OBJECT_MAX {
            return false;
        }
        for n in 0..GO_PUT_TRIES {
            let res = self
                .agent
                .put(format!("{}/{key}", self.base))
                .header("Authorization", format!("Bearer {}", self.token))
                .send(data);
            if let Ok(mut r) = res {
                let _ = r.body_mut().with_config().limit(64 << 10).read_to_vec();
                if r.status().is_success() {
                    return true;
                }
                // only a busy server is worth asking again
                if !matches!(r.status().as_u16(), 429 | 502 | 503) {
                    return false;
                }
            }
            if n + 1 < GO_PUT_TRIES {
                thread::sleep(Duration::from_millis(100 << n));
            }
        }
        false
    }
}

// remote a-<action> value: "<output hex> <size> <lz4|raw>\n" plus the body; older clients kept the body under o-<output hex>
pub fn pack(out: &str, body: &[u8]) -> Vec<u8> {
    let z = if body.len() as u64 <= GO_LZ4_MAX {
        lz4_flex::block::compress(body)
    } else {
        Vec::new()
    };
    let (enc, payload) = if !z.is_empty() && z.len() < body.len() - body.len() / 8 {
        ("lz4", z.as_slice())
    } else {
        ("raw", body)
    };
    let mut v = format!("{out} {} {enc}\n", body.len()).into_bytes();
    v.extend_from_slice(payload);
    v
}

#[derive(Debug, PartialEq, Eq)]
pub enum Packed {
    Legacy(String),
    Full(String, Vec<u8>),
}

// a parsed a-<action> value whose body is still in the buffer from `at`
enum Head {
    Legacy(String),
    Raw { out: String, at: usize },
    Lz4 { out: String, size: usize, at: usize },
}

// lz4 cannot expand a payload past 255 to 1, so a larger declared size is a lie that would only size a buffer
fn head(v: &[u8]) -> Option<Head> {
    let Some(nl) = v.iter().position(|&b| b == b'\n') else {
        let (out, _) = std::str::from_utf8(v).ok()?.split_once(' ')?;
        unhex(out)?;
        return Some(Head::Legacy(out.to_owned()));
    };
    let head = std::str::from_utf8(&v[..nl]).ok()?;
    let mut it = head.split(' ');
    let (out, size, enc) = (it.next()?, it.next()?.parse::<u64>().ok()?, it.next()?);
    if it.next().is_some() || unhex(out).is_none() || size > GO_OBJECT_MAX {
        return None;
    }
    let at = nl + 1;
    let payload = (v.len() - at) as u64;
    match enc {
        "raw" if size == payload => Some(Head::Raw {
            out: out.to_owned(),
            at,
        }),
        "lz4" if size <= GO_LZ4_MAX && size <= payload.saturating_mul(255).saturating_add(64) => {
            Some(Head::Lz4 {
                out: out.to_owned(),
                size: size as usize,
                at,
            })
        }
        _ => None,
    }
}

pub fn unpack(v: &[u8]) -> Option<Packed> {
    match head(v)? {
        Head::Legacy(out) => Some(Packed::Legacy(out)),
        Head::Raw { out, at } => Some(Packed::Full(out, v[at..].to_vec())),
        Head::Lz4 { out, size, at } => {
            let body = lz4_flex::block::decompress(&v[at..], size).ok()?;
            (body.len() == size).then_some(Packed::Full(out, body))
        }
    }
}

// cmd/go names every output by the sha256 of its content, so a damaged remote copy is a miss
fn output_ok(out: &str, body: &[u8]) -> bool {
    hex(&Sha256::digest(body)) == out
}

// an upload pays off when rebuilding took longer than fetching the bytes would; the lookup is paid either way
pub fn worth_uploading(took: Option<Duration>, size: u64) -> bool {
    took.is_none_or(|t| t.as_millis() >= u128::from(GO_MIN_SAVED_MS + size / GO_FETCH_BYTES_PER_MS))
}

// the bounded local side: a/<action hex> holds "<output hex> <size>", o/<output hex> the content
pub struct Local {
    dir: PathBuf,
    max: u64,
    puts: AtomicU32,
    tmp: AtomicU64,
}

impl Local {
    pub fn open(dir: PathBuf, max: u64) -> io::Result<Self> {
        let l = Self::create(dir, max)?;
        l.prune();
        Ok(l)
    }

    fn create(dir: PathBuf, max: u64) -> io::Result<Self> {
        config::ensure_private_dir(&dir)?;
        fs::create_dir_all(dir.join("a"))?;
        fs::create_dir_all(dir.join("o"))?;
        Ok(Self {
            dir,
            max,
            puts: AtomicU32::new(0),
            tmp: AtomicU64::new(0),
        })
    }

    fn a(&self, h: &str) -> PathBuf {
        self.dir.join("a").join(h)
    }

    fn o(&self, h: &str) -> PathBuf {
        self.dir.join("o").join(h)
    }

    fn touch(p: &Path) {
        if let Ok(f) = fs::OpenOptions::new().write(true).open(p) {
            let _ = f.set_modified(SystemTime::now());
        }
    }

    fn write_new(&self, p: &Path, body: &[u8]) -> io::Result<()> {
        let tmp = self.dir.join(format!(
            "tmp-{}-{}",
            std::process::id(),
            self.tmp.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&tmp, body)?;
        fs::rename(&tmp, p).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    pub fn get(&self, action: &str) -> Option<(String, u64, PathBuf)> {
        let text = fs::read_to_string(self.a(action)).ok()?;
        let (out, size) = text.split_once(' ')?;
        let size: u64 = size.trim().parse().ok()?;
        let p = self.o(out);
        (fs::metadata(&p).ok()?.len() == size).then(|| {
            Self::touch(&self.a(action));
            Self::touch(&p);
            (out.to_owned(), size, p)
        })
    }

    // outputs are named by their content, so one that is already here is not written again
    pub fn put(&self, action: &str, out: &str, body: &[u8]) -> io::Result<PathBuf> {
        let p = self.o(out);
        if fs::metadata(&p).is_ok_and(|m| m.len() == body.len() as u64) {
            Self::touch(&p);
        } else {
            self.write_new(&p, body)?;
        }
        self.write_new(&self.a(action), format!("{out} {}", body.len()).as_bytes())?;
        if (self.puts.fetch_add(1, Ordering::Relaxed) + 1).is_multiple_of(PRUNE_EVERY) {
            self.prune();
        }
        Ok(p)
    }

    // oldest files go first until the dir is under 90% of its bound; returns the bytes removed
    pub fn prune(&self) -> u64 {
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for sub in ["a", "o"] {
            if let Ok(rd) = fs::read_dir(self.dir.join(sub)) {
                for e in rd.flatten() {
                    if let Ok(m) = e.metadata()
                        && m.is_file()
                    {
                        files.push((
                            m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                            m.len(),
                            e.path(),
                        ));
                    }
                }
            }
        }
        let before: u64 = files.iter().map(|f| f.1).sum();
        if before <= self.max {
            return 0;
        }
        files.sort();
        let target = self.max / 100 * PRUNE_TO_PCT;
        let mut total = before;
        for (_, len, p) in files {
            if total <= target {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total -= len;
            }
        }
        before - total
    }
}

// the go build cache of this machine brought back under its bound; 0 when it was never created or is within it
pub fn prune_gocache(dirs: &Dirs) -> u64 {
    prune_dir(&state_dir(dirs).join("gocache"), GO_LOCAL_MAX)
}

fn prune_dir(dir: &Path, max: u64) -> u64 {
    if !dir.is_dir() {
        return 0;
    }
    Local::create(dir.to_path_buf(), max).map_or(0, |l| l.prune())
}

fn reply(out: &mut impl Write, r: &GoResponse) -> io::Result<()> {
    let line = serde_json::to_string(r).map_err(io::Error::other)?;
    out.write_all(line.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

fn fail(id: i64, why: &str) -> GoResponse {
    GoResponse {
        id,
        err: Some(why.to_owned()),
        ..GoResponse::default()
    }
}

fn found(id: i64, (out, size, path): (String, u64, PathBuf)) -> GoResponse {
    GoResponse {
        id,
        output_id: unhex(&out).map(|b| b64_encode(&b)),
        size,
        disk_path: Some(path.display().to_string()),
        ..GoResponse::default()
    }
}

fn missed(id: i64) -> GoResponse {
    GoResponse {
        id,
        miss: true,
        ..GoResponse::default()
    }
}

// one remote lookup; a hit is written to the local side, whose file is what cmd/go reads
fn fetch(action: &str, local: &Local, r: &dyn Remote) -> Option<(String, u64, PathBuf)> {
    let v = r.get(&format!("a-{action}"))?;
    match head(&v)? {
        // a raw body goes to the local file straight from the response, with no second copy
        Head::Raw { out, at } => {
            let body = &v[at..];
            if !output_ok(&out, body) {
                return None;
            }
            local.put(action, &out, body).ok()?;
        }
        Head::Lz4 { out, size, at } => {
            let body = lz4_flex::block::decompress(&v[at..], size).ok()?;
            if body.len() != size || !output_ok(&out, &body) {
                return None;
            }
            local.put(action, &out, &body).ok()?;
        }
        Head::Legacy(out) => {
            let body = r.get(&format!("o-{out}"))?;
            if !output_ok(&out, &body) {
                return None;
            }
            local.put(action, &out, &body).ok()?;
        }
    }
    local.get(action)
}

struct Upload {
    action: String,
    out: String,
    body: Vec<u8>,
}

type Reply<'a> = &'a (dyn Fn(&GoResponse) -> io::Result<()> + Sync);
type Clock<'a> = &'a (dyn Fn() -> Instant + Sync);

// what the reader and the workers of one session share
#[derive(Clone, Copy)]
struct Session<'a> {
    local: &'a Local,
    send: Reply<'a>,
    // when each miss was answered, so a later put knows how long the build of that action took
    misses: &'a Mutex<HashMap<String, Instant>>,
    clock: Clock<'a>,
}

impl Session<'_> {
    fn missed_at(&self, action: &str) {
        self.misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(action.to_owned(), (self.clock)());
    }

    fn miss(&self, id: i64, action: &str) -> io::Result<()> {
        self.missed_at(action);
        (self.send)(&missed(id))
    }

    fn took(&self, action: &str) -> Option<Duration> {
        let t = self
            .misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(action)?;
        Some((self.clock)().saturating_duration_since(t))
    }

    fn lookup(&self, id: i64, action: &str, r: &dyn Remote) -> io::Result<()> {
        match fetch(action, self.local, r) {
            Some(hit) => {
                self.took(action);
                (self.send)(&found(id, hit))
            }
            None => self.miss(id, action),
        }
    }
}

// replies go out of order (remote work runs on workers); the reply to `close` waits for queued uploads
pub fn serve(
    input: impl BufRead,
    out: impl Write + Send,
    local: &Local,
    remote: Option<&dyn Remote>,
) -> io::Result<()> {
    serve_with(input, out, local, remote, &Instant::now)
}

fn serve_with(
    input: impl BufRead,
    out: impl Write + Send,
    local: &Local,
    remote: Option<&dyn Remote>,
    clock: Clock,
) -> io::Result<()> {
    let out = Mutex::new(out);
    let send = |r: &GoResponse| reply(&mut *out.lock().unwrap_or_else(PoisonError::into_inner), r);
    send(&GoResponse {
        known: Some(vec!["get".into(), "put".into(), "close".into()]),
        ..GoResponse::default()
    })?;
    let misses = Mutex::new(HashMap::new());
    let sess = Session {
        local,
        send: &send,
        misses: &misses,
        clock,
    };
    let (get_tx, get_rx) = unbounded::<(i64, String)>();
    let (put_tx, put_rx) = unbounded::<Upload>();
    let mut closing = None;
    let res = thread::scope(|s| {
        if let Some(r) = remote {
            for _ in 0..GO_GET_WORKERS {
                let rx = get_rx.clone();
                s.spawn(move || {
                    for (id, a) in rx {
                        let _ = sess.lookup(id, &a, r);
                    }
                });
            }
            for _ in 0..GO_PUT_WORKERS {
                let rx = put_rx.clone();
                s.spawn(move || {
                    for u in rx {
                        r.put(&format!("a-{}", u.action), &pack(&u.out, &u.body));
                    }
                });
            }
        }
        drop((get_rx, put_rx));
        let res = read_requests(
            input,
            sess,
            remote.map(|_| (&get_tx, &put_tx)),
            &mut closing,
        );
        drop((get_tx, put_tx));
        res
    });
    if let Some(id) = closing {
        send(&GoResponse {
            id,
            ..GoResponse::default()
        })?;
    }
    res
}

type Queues<'a> = (
    &'a crossbeam_channel::Sender<(i64, String)>,
    &'a crossbeam_channel::Sender<Upload>,
);

fn read_requests(
    input: impl BufRead,
    sess: Session,
    remote: Option<Queues>,
    closing: &mut Option<i64>,
) -> io::Result<()> {
    let send = sess.send;
    let mut lines = input.lines();
    while let Some(line) = lines.next() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: GoRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad request: {e}"),
                ));
            }
        };
        let id = req.id;
        let ids = |s: &Option<String>| s.as_deref().and_then(b64_decode).map(|b| hex(&b));
        match req.command.as_str() {
            "get" => match ids(&req.action_id) {
                None => send(&fail(id, "bad ActionID"))?,
                Some(a) => match (sess.local.get(&a), remote) {
                    (Some(hit), _) => send(&found(id, hit))?,
                    (None, Some((gets, _))) => {
                        sess.missed_at(&a);
                        let _ = gets.send((id, a));
                    }
                    (None, None) => sess.miss(id, &a)?,
                },
            },
            "put" => {
                let mut body = Vec::new();
                if req.body_size > 0 {
                    // cmd/go writes a blank line after every request, so the body is the next non-empty line
                    let l = loop {
                        match lines.next() {
                            Some(Ok(l)) if l.trim().is_empty() => continue,
                            Some(l) => break l?,
                            None => {
                                return Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "put without a body",
                                ));
                            }
                        }
                    };
                    let s: String = serde_json::from_str(&l).map_err(io::Error::other)?;
                    body = b64_decode(&s).unwrap_or_default();
                }
                let (Some(a), Some(o)) = (ids(&req.action_id), ids(&req.output_id)) else {
                    send(&fail(id, "bad ActionID or OutputID"))?;
                    continue;
                };
                if body.len() as u64 != req.body_size {
                    send(&fail(id, "body size mismatch"))?;
                    continue;
                }
                match sess.local.put(&a, &o, &body) {
                    Ok(p) => {
                        send(&GoResponse {
                            id,
                            disk_path: Some(p.display().to_string()),
                            ..GoResponse::default()
                        })?;
                        let took = sess.took(&a);
                        if let Some((_, puts)) = remote
                            && worth_uploading(took, body.len() as u64)
                        {
                            let _ = puts.send(Upload {
                                action: a,
                                out: o,
                                body,
                            });
                        }
                    }
                    Err(e) => send(&fail(id, &e.to_string()))?,
                }
            }
            "close" => {
                *closing = Some(id);
                return Ok(());
            }
            other => send(&fail(id, &format!("unknown command {other}")))?,
        }
    }
    Ok(())
}

// `proj gocache`: local dir in the state dir, remote under go/<namespace>/ with the token bound to that namespace
pub fn run_gocache(dirs: &Dirs) -> io::Result<()> {
    let ns = std::env::var(NAMESPACE_ENV)
        .ok()
        .filter(|n| bound_namespace_ok(n));
    let local = Local::open(state_dir(dirs).join("gocache"), GO_LOCAL_MAX)?;
    let remote = ns.and_then(|ns| {
        let account = require_account(dirs).ok()?;
        let token = stored_token(dirs, &ns)?;
        Some(HttpRemote::new(
            format!("{}/v1/cache/go/{ns}", account.url.trim_end_matches('/')),
            token,
        ))
    });
    let stdin = io::stdin();
    serve(
        stdin.lock(),
        io::stdout(),
        &local,
        remote.as_ref().map(|r| r as &dyn Remote),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!("proj-bc-{tag}-{}", hex(&r)));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn root_with(files: &[&str]) -> PathBuf {
        let p = scratch("root");
        for f in files {
            fs::write(p.join(f), "").unwrap();
        }
        p
    }

    fn names(t: &[Tool]) -> Vec<&'static str> {
        t.iter().map(|t| t.name()).collect()
    }

    #[test]
    fn markers_pick_only_the_matching_tools() {
        let none = |_: &str| false;
        let r = root_with(&["Cargo.toml"]);
        assert_eq!(names(&detect(&r, &none)), ["sccache"]);
        let r = root_with(&["go.mod"]);
        assert_eq!(names(&detect(&r, &none)), ["go"]);
        let r = root_with(&["settings.gradle.kts", "pom.xml"]);
        assert_eq!(names(&detect(&r, &none)), ["gradle", "maven"]);
        let r = root_with(&["MODULE.bazel", "turbo.json", "nx.json"]);
        assert_eq!(names(&detect(&r, &none)), ["bazel", "turbo", "nx"]);
        let r = root_with(&["README.md"]);
        assert!(detect(&r, &none).is_empty());
    }

    #[test]
    fn c_family_projects_prefer_sccache_when_installed_else_ccache() {
        let r = root_with(&["CMakeLists.txt"]);
        assert_eq!(names(&detect(&r, &|b| b == "sccache")), ["sccache"]);
        assert_eq!(names(&detect(&r, &|_| false)), ["ccache"]);
        let m = root_with(&["Makefile"]);
        assert!(detect(&m, &|_| false).is_empty());
        fs::write(m.join("main.c"), "").unwrap();
        assert_eq!(names(&detect(&m, &|_| false)), ["ccache"]);
        let both = root_with(&["Cargo.toml", "CMakeLists.txt"]);
        assert_eq!(names(&detect(&both, &|_| false)), ["sccache"]);
    }

    #[test]
    fn proj_file_overrides_parse_and_defaults_hold() {
        assert_eq!(parse_config("").unwrap(), Config::default());
        let c = parse_config(
            "[cache]\nenabled = false\ntools = [\"go\", \"nx\", \"go\"]\nnamespace = \"team-a\"\n",
        )
        .unwrap();
        assert!(!c.enabled);
        assert_eq!(c.tools, Some(vec![Tool::Go, Tool::Nx]));
        assert_eq!(c.namespace.as_deref(), Some("team-a"));
        assert!(c.trimpath);
        assert!(
            !parse_config("[cache]\ntrimpath = false\n")
                .unwrap()
                .trimpath
        );
        assert!(parse_config("[cache]\ntrimpath = \"no\"").is_err());
    }

    #[test]
    fn ram_settings_parse_and_reject_bad_sizes() {
        let c = parse_config("[cache]\nram = true\nram_max = \"8G\"\n").unwrap();
        assert_eq!((c.ram, c.ram_max), (Some(true), Some(8 << 30)));
        assert_eq!(
            parse_config("[cache]\nram = false").unwrap().ram,
            Some(false)
        );
        assert!(
            parse_config("[cache]\nram_max = \"lots\"")
                .unwrap_err()
                .contains("ram_max")
        );
        assert!(parse_config("[cache]\nram = 1").is_err());
    }

    #[test]
    fn invalid_proj_files_give_clear_errors() {
        assert!(parse_config("[cache").is_err());
        assert!(
            parse_config("[cache]\ntools = [\"make\"]")
                .unwrap_err()
                .contains("unknown tool 'make'")
        );
        assert!(
            parse_config("[cache]\nnamespace = \"a/b\"")
                .unwrap_err()
                .contains("namespace")
        );
        assert!(parse_config("[cache]\nenabled = \"yes\"").is_err());
        assert!(parse_config("[cache]\nbogus = 1").is_err());
        let r = scratch("bad");
        fs::write(r.join(PROJ_FILE), "[cache]\ntools = 5").unwrap();
        assert!(load_config(&r).unwrap_err().contains(".proj"));
        assert_eq!(load_config(&scratch("none")).unwrap(), Config::default());
    }

    #[test]
    fn central_defaults_fill_only_what_proj_leaves_out() {
        let central = Defaults {
            enabled: Some(false),
            tools: Some(vec![Tool::Go]),
            prefer_frust: None,
        };
        let none = scratch("central-none");
        let c = effective_config(&none, &central).unwrap();
        assert!(!c.enabled);
        assert_eq!(c.tools, Some(vec![Tool::Go]));
        assert_eq!(
            effective_config(&none, &Defaults::default()).unwrap(),
            Config::default()
        );
        let r = scratch("central-proj");
        fs::write(
            r.join(PROJ_FILE),
            "[cache]\nenabled = true\ntools = [\"nx\"]\n",
        )
        .unwrap();
        let c = effective_config(&r, &central).unwrap();
        assert!(c.enabled && c.enabled_explicit);
        assert_eq!(c.tools, Some(vec![Tool::Nx]));
        fs::write(r.join(PROJ_FILE), "[cache]\nnamespace = \"a\"\n").unwrap();
        let c = effective_config(&r, &central).unwrap();
        assert!(!c.enabled);
        assert_eq!(c.tools, Some(vec![Tool::Go]));
        assert!(
            effective_config(
                &r,
                &Defaults {
                    enabled: Some(true),
                    ..Defaults::default()
                }
            )
            .unwrap()
            .enabled
        );
    }

    #[test]
    fn the_cache_is_off_unless_someone_turns_it_on() {
        assert!(!Config::default().enabled);
        assert!(!parse_config("").unwrap().enabled);
        let none = scratch("off-none");
        let c = effective_config(&none, &Defaults::default()).unwrap();
        assert!(!c.enabled && !c.enabled_explicit);

        let r = scratch("off-proj");
        fs::write(
            r.join(PROJ_FILE),
            "[cache]\ntools = [\"go\"]\nnamespace = \"a\"\n",
        )
        .unwrap();
        let c = effective_config(&r, &Defaults::default()).unwrap();
        assert!(!c.enabled && !c.enabled_explicit);
        assert_eq!(c.tools, Some(vec![Tool::Go]));

        fs::write(r.join(PROJ_FILE), "[cache]\nenabled = true\n").unwrap();
        assert!(effective_config(&r, &Defaults::default()).unwrap().enabled);
    }

    #[test]
    fn central_enabled_turns_the_cache_on_and_proj_can_still_turn_it_off() {
        let on = Defaults {
            enabled: Some(true),
            ..Defaults::default()
        };
        let none = scratch("on-none");
        assert!(effective_config(&none, &on).unwrap().enabled);

        let r = scratch("on-proj");
        fs::write(r.join(PROJ_FILE), "[cache]\ntools = [\"go\"]\n").unwrap();
        assert!(effective_config(&r, &on).unwrap().enabled);
        fs::write(r.join(PROJ_FILE), "[cache]\nenabled = false\n").unwrap();
        assert!(!effective_config(&r, &on).unwrap().enabled);
    }

    #[test]
    fn prepare_while_off_wires_nothing_says_nothing_and_leaves_the_account_alone() {
        let (base, d) = dirs_with_account("prepare-off");
        let before = fs::read(Account::path(&d)).unwrap();
        let root = root_with(&["Cargo.toml", "go.mod"]);
        let p = prepare(&d, &root, &Defaults::default()).unwrap();
        assert!(p.wiring.is_none() && p.tools.is_empty() && p.notices.is_empty());

        fs::write(
            root.join(PROJ_FILE),
            "[cache]\nenabled = false\ntools = [\"go\"]\n",
        )
        .unwrap();
        let central = Defaults {
            enabled: Some(true),
            ..Defaults::default()
        };
        let p = prepare(&d, &root, &central).unwrap();
        assert!(p.wiring.is_none() && p.tools.is_empty() && p.notices.is_empty());

        assert_eq!(fs::read(Account::path(&d)).unwrap(), before);
        assert_eq!(stored_token(&d, "prj_1"), None);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn prefer_frust_comes_from_proj_then_the_central_config() {
        assert_eq!(parse_config("").unwrap().prefer_frust, None);
        assert_eq!(
            parse_config("[build]\nprefer_frust = false\n")
                .unwrap()
                .prefer_frust,
            Some(false)
        );
        let both =
            parse_config("[build]\nprefer_frust = true\n[cache]\nenabled = false\n").unwrap();
        assert_eq!((both.prefer_frust, both.enabled), (Some(true), false));
        assert!(parse_config("[build]\nprefer_frust = \"yes\"").is_err());
        assert!(parse_config("[build]\nbogus = 1").is_err());
        let central = Defaults {
            prefer_frust: Some(false),
            ..Defaults::default()
        };
        let none = scratch("frust-none");
        assert_eq!(
            effective_config(&none, &central).unwrap().prefer_frust,
            Some(false)
        );
        assert_eq!(
            effective_config(&none, &Defaults::default())
                .unwrap()
                .prefer_frust,
            None
        );
        let r = scratch("frust-proj");
        fs::write(r.join(PROJ_FILE), "[build]\nprefer_frust = true\n").unwrap();
        assert_eq!(
            effective_config(&r, &central).unwrap().prefer_frust,
            Some(true)
        );
    }

    #[test]
    fn the_sccache_wiring_is_the_same_under_frust_and_frust_commands_are_not_injected() {
        let (exe, st) = (PathBuf::from("/bin/proj"), PathBuf::from("/s"));
        let w = wire(&[Tool::Sccache], &ctx(&exe, &st));
        assert_eq!(get(&w, "RUSTC_WRAPPER"), Some("sccache"));
        let mut argv = vec!["fcargo".to_string(), "build".into()];
        inject_args(&mut argv, &w);
        assert_eq!(argv, ["fcargo", "build"]);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn ctx<'a>(exe: &'a Path, state: &'a Path) -> Ctx<'a> {
        Ctx {
            url: "https://proj.sh/",
            token: "pjc_x",
            namespace: "web",
            exe,
            state,
            root: Path::new("/w/app"),
            env: &no_env,
            frust: true,
            trimpath: true,
        }
    }

    fn get<'a>(w: &'a Wiring, k: &str) -> Option<&'a str> {
        w.env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn each_tool_sets_only_its_own_variables() {
        let (exe, st) = (PathBuf::from("/bin/proj"), PathBuf::from("/s"));
        let c = ctx(&exe, &st);
        let w = wire(&[Tool::Sccache], &c);
        assert_eq!(get(&w, "RUSTC_WRAPPER"), Some("sccache"));
        assert_eq!(
            get(&w, "SCCACHE_WEBDAV_ENDPOINT"),
            Some("https://proj.sh/v1/cache/sccache/web")
        );
        assert_eq!(get(&w, "SCCACHE_WEBDAV_TOKEN"), Some("pjc_x"));
        assert!(get(&w, "TURBO_API").is_none() && get(&w, "GOCACHEPROG").is_none());
        let w = wire(&[Tool::Ccache], &c);
        assert_eq!(
            get(&w, "CCACHE_REMOTE_STORAGE"),
            Some("https://proj.sh/v1/cache/ccache/web|bearer-token=pjc_x")
        );
        assert!(get(&w, "CCACHE_REMOTE_ONLY").is_none() && get(&w, "RUSTC_WRAPPER").is_none());
        let w = wire(&[Tool::Go], &c);
        assert_eq!(get(&w, "GOCACHEPROG"), Some("/bin/proj gocache"));
        assert_eq!(get(&w, NAMESPACE_ENV), Some("web"));
        let w = wire(&[Tool::Turbo, Tool::Nx], &c);
        assert_eq!(get(&w, "TURBO_API"), Some("https://proj.sh/v1/cache/turbo"));
        assert_eq!(get(&w, "TURBO_TEAM"), Some("proj"));
        assert_eq!(
            get(&w, "NX_SELF_HOSTED_REMOTE_CACHE_SERVER"),
            Some("https://proj.sh/v1/cache/nx")
        );
        assert_eq!(
            get(&w, "NX_SELF_HOSTED_REMOTE_CACHE_ACCESS_TOKEN"),
            Some("pjc_x")
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_keys_leave_out_the_checkout_and_home_paths() {
        let (exe, st) = (PathBuf::from("/bin/proj"), PathBuf::from("/s"));
        let env = |k: &str| match k {
            "HOME" => Some("/home/u".to_owned()),
            "GOFLAGS" => Some("-mod=mod".to_owned()),
            _ => None,
        };
        let c = Ctx {
            env: &env,
            frust: false,
            ..ctx(&exe, &st)
        };
        let w = wire(&[Tool::Sccache, Tool::Go], &c);
        assert_eq!(get(&w, "SCCACHE_BASEDIRS"), Some("/w/app:/home/u/.cargo"));
        assert_eq!(
            get(&w, "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS"),
            Some("CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH")
        );
        assert_eq!(get(&w, "SCCACHE_WEBDAV_DISABLE_CREATE_DIR"), Some("true"));
        assert_eq!(get(&w, "SCCACHE_MULTILEVEL_CHAIN"), Some("disk,webdav"));
        assert_eq!(get(&w, "SCCACHE_CACHE_SIZE"), Some("10G"));
        assert_eq!(get(&w, "GOFLAGS"), Some("-mod=mod -trimpath"));

        let env = |k: &str| match k {
            "CARGO_HOME" => Some("/opt/cargo".to_owned()),
            "SCCACHE_BASEDIRS" => Some("/mine".to_owned()),
            "SCCACHE_DIR" => Some("/big".to_owned()),
            "GOFLAGS" => Some("-trimpath=true".to_owned()),
            _ => None,
        };
        let c = Ctx {
            env: &env,
            frust: false,
            ..ctx(&exe, &st)
        };
        let w = wire(&[Tool::Sccache, Tool::Go], &c);
        assert_eq!(get(&w, "SCCACHE_BASEDIRS"), Some("/mine:/w/app:/opt/cargo"));
        assert!(get(&w, "SCCACHE_CACHE_SIZE").is_none());
        assert!(get(&w, "GOFLAGS").is_none());

        // frust's cache is already the local tier, and trimpath can be turned off
        let w = wire(
            &[Tool::Sccache, Tool::Go],
            &Ctx {
                trimpath: false,
                ..ctx(&exe, &st)
            },
        );
        assert!(
            get(&w, "SCCACHE_MULTILEVEL_CHAIN").is_none()
                && get(&w, "SCCACHE_CACHE_SIZE").is_none()
        );
        assert!(get(&w, "GOFLAGS").is_none());

        let w = wire(&[Tool::Ccache], &ctx(&exe, &st));
        assert_eq!(get(&w, "CCACHE_BASEDIR"), Some("/w/app"));
        assert_eq!(get(&w, "CCACHE_NOHASHDIR"), Some("true"));
    }

    #[cfg(unix)]
    #[test]
    fn each_project_gets_its_own_sccache_server_in_a_private_dir() {
        use std::os::unix::fs::PermissionsExt;
        let exe = PathBuf::from("/bin/proj");
        // the usual temp dir on macOS is too deep for a socket path, so this test uses a short one
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let st = PathBuf::from(format!("/tmp/proj-bc-{}", hex(&r)));
        fs::create_dir_all(&st).unwrap();
        fs::set_permissions(&st, fs::Permissions::from_mode(0o700)).unwrap();
        let w = wire(&[Tool::Sccache], &ctx(&exe, &st));
        let sock = get(&w, "SCCACHE_SERVER_UDS").unwrap().to_owned();
        assert!(sock.starts_with(&st.display().to_string()) && sock.ends_with(".sock"));
        let other = wire(
            &[Tool::Sccache],
            &Ctx {
                namespace: "api",
                ..ctx(&exe, &st)
            },
        );
        assert_ne!(get(&other, "SCCACHE_SERVER_UDS"), Some(sock.as_str()));
        assert_eq!(wire(&[Tool::Sccache], &ctx(&exe, &st)), w);
        fs::set_permissions(&st, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            get(
                &wire(&[Tool::Sccache], &ctx(&exe, &st)),
                "SCCACHE_SERVER_UDS"
            )
            .is_none()
        );
        let deep = st.join("x".repeat(120));
        fs::create_dir_all(&deep).unwrap();
        fs::set_permissions(&deep, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            get(
                &wire(&[Tool::Sccache], &ctx(&exe, &deep)),
                "SCCACHE_SERVER_UDS"
            )
            .is_none()
        );
        let _ = fs::remove_dir_all(&st);
    }

    #[test]
    fn plain_make_projects_get_the_launcher_in_cc_and_cxx() {
        let exe = PathBuf::from("/bin/proj");
        let st = PathBuf::from("/s");
        let make = root_with(&["Makefile", "main.c"]);
        let w = wire(
            &[Tool::Ccache],
            &Ctx {
                root: &make,
                ..ctx(&exe, &st)
            },
        );
        assert_eq!(
            (get(&w, "CC"), get(&w, "CXX")),
            (Some("ccache cc"), Some("ccache c++"))
        );
        let env = |k: &str| match k {
            "CC" => Some("clang".to_owned()),
            "CXX" => Some("/usr/bin/sccache g++".to_owned()),
            _ => None,
        };
        let w = wire(
            &[Tool::Sccache],
            &Ctx {
                root: &make,
                env: &env,
                ..ctx(&exe, &st)
            },
        );
        assert_eq!(
            (get(&w, "CC"), get(&w, "CXX")),
            (Some("sccache clang"), None)
        );
        let cmake = root_with(&["Makefile", "CMakeLists.txt"]);
        assert!(
            get(
                &wire(
                    &[Tool::Ccache],
                    &Ctx {
                        root: &cmake,
                        ..ctx(&exe, &st)
                    }
                ),
                "CC"
            )
            .is_none()
        );
        let rust = root_with(&["Makefile", "Cargo.toml"]);
        assert!(
            get(
                &wire(
                    &[Tool::Sccache],
                    &Ctx {
                        root: &rust,
                        ..ctx(&exe, &st)
                    }
                ),
                "CC"
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn gradle_maven_and_bazel_generate_helpers_in_the_state_dir() {
        let (exe, st) = (PathBuf::from("/bin/proj"), PathBuf::from("/s"));
        let c = ctx(&exe, &st);
        let w = wire(&[Tool::Gradle, Tool::Maven, Tool::Bazel], &c);
        assert_eq!(w.files.len(), 3);
        assert!(w.files.iter().all(|(p, _)| p.starts_with("/s")));
        let gradle = &w.files[0].1;
        assert!(gradle.contains("HttpBuildCache") && !gradle.contains("pjc_x"));
        assert!(
            w.files[1]
                .1
                .contains("proj:pjc_x@proj.sh/v1/cache/maven/web")
        );
        assert!(
            w.files[2]
                .1
                .contains("--remote_cache=https://proj.sh/v1/cache/bazel/web")
        );
        assert!(w.files[2].1.contains("--incompatible_strict_action_env"));
        assert!(gradle.contains("useExpectContinue = true") && gradle.contains("allowInsecureProtocol = url.scheme == 'http' && (url.host == 'localhost' || url.host == '::1' || url.host == '[::1]' || url.host ==~ /127(\\.\\d{1,3}){3}/)"));
        assert!(
            get(&w, "MAVEN_ARGS")
                .unwrap()
                .contains("maven.build.cache.configPath=/s/maven-build-cache.xml")
        );
        let mut argv = vec!["./gradlew".to_string(), "build".into()];
        inject_args(&mut argv, &w);
        assert_eq!(argv, ["./gradlew", "-I", "/s/gradle-init.gradle", "build"]);
        let mut argv = vec!["bazel".to_string(), "build".into(), "//x".into()];
        inject_args(&mut argv, &w);
        assert_eq!(argv[1], "--bazelrc=/s/bazelrc");
        let mut argv = vec!["cargo".to_string(), "build".into()];
        inject_args(&mut argv, &w);
        assert_eq!(argv, ["cargo", "build"]);
    }

    #[test]
    fn exports_are_quoted_per_shell() {
        let w = Wiring {
            env: vec![kv("A", "it's here")],
            ..Wiring::default()
        };
        assert_eq!(render(Shell::Bash, &w), "export A='it'\\''s here'\n");
        assert_eq!(render(Shell::Zsh, &w), "export A='it'\\''s here'\n");
        assert_eq!(render(Shell::Fish, &w), "set -gx A 'it\\'s here'\n");
        let w = Wiring {
            inject: vec![Inject {
                programs: vec!["gradle"],
                args: vec!["-I".into(), "/s/i.gradle".into()],
            }],
            ..Wiring::default()
        };
        assert_eq!(
            render(Shell::Bash, &w),
            "alias gradle='gradle '\\''-I'\\'' '\\''/s/i.gradle'\\'''\n"
        );
        assert_eq!(Shell::parse("fish"), Some(Shell::Fish));
        assert_eq!(Shell::parse("tcsh"), None);
    }

    #[test]
    fn base64_round_trips_and_rejects_garbage() {
        for n in 0..9usize {
            let v: Vec<u8> = (0..n as u8).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(b64_decode(&b64_encode(&v)).unwrap(), v);
        }
        assert_eq!(b64_encode(b"hello"), "aGVsbG8=");
        assert!(b64_decode("a*b").is_none());
    }

    #[test]
    fn go_protocol_lines_encode_and_decode() {
        let r: GoRequest = serde_json::from_str(
            r#"{"ID":3,"Command":"put","ActionID":"AQI=","OutputID":"Aw==","BodySize":5}"#,
        )
        .unwrap();
        assert_eq!((r.id, r.command.as_str(), r.body_size), (3, "put", 5));
        let hit = GoResponse {
            id: 4,
            output_id: Some("Aw==".into()),
            size: 5,
            disk_path: Some("/x".into()),
            ..GoResponse::default()
        };
        assert_eq!(
            serde_json::to_string(&hit).unwrap(),
            r#"{"ID":4,"OutputID":"Aw==","Size":5,"DiskPath":"/x"}"#
        );
        let miss = GoResponse {
            id: 5,
            miss: true,
            ..GoResponse::default()
        };
        assert_eq!(
            serde_json::to_string(&miss).unwrap(),
            r#"{"ID":5,"Miss":true}"#
        );
        let hello = GoResponse {
            known: Some(vec!["get".into()]),
            ..GoResponse::default()
        };
        assert_eq!(
            serde_json::to_string(&hello).unwrap(),
            r#"{"ID":0,"KnownCommands":["get"]}"#
        );
    }

    #[derive(Default)]
    struct Fake {
        data: Mutex<HashMap<String, Vec<u8>>>,
        gets: AtomicU32,
    }

    impl Remote for Fake {
        fn get(&self, key: &str) -> Option<Vec<u8>> {
            self.gets.fetch_add(1, Ordering::Relaxed);
            self.data.lock().unwrap().get(key).cloned()
        }
        fn put(&self, key: &str, data: &[u8]) -> bool {
            self.data
                .lock()
                .unwrap()
                .insert(key.to_owned(), data.to_vec());
            true
        }
    }

    impl Fake {
        fn raw(&self, key: &str) -> Option<Vec<u8>> {
            self.data.lock().unwrap().get(key).cloned()
        }
    }

    fn session(local: &Local, remote: Option<&dyn Remote>, script: &str) -> Vec<Value> {
        session_at(local, remote, script, &Instant::now)
    }

    fn session_at(
        local: &Local,
        remote: Option<&dyn Remote>,
        script: &str,
        clock: Clock,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        serve_with(script.as_bytes(), &mut out, local, remote, clock).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn by_id(r: &[Value], id: i64) -> &Value {
        r.iter()
            .find(|v| v["ID"] == id && v.get("KnownCommands").is_none())
            .unwrap()
    }

    // the framing cmd/go uses: every request is followed by a blank line, a put body by its own line
    fn get_req(id: i64, a: &str) -> String {
        format!("{{\"ID\":{id},\"Command\":\"get\",\"ActionID\":\"{a}\"}}\n\n")
    }

    fn put_req(id: i64, a: &str, body: &[u8]) -> String {
        let o = b64_encode(&Sha256::digest(body));
        format!(
            "{{\"ID\":{id},\"Command\":\"put\",\"ActionID\":\"{a}\",\"OutputID\":\"{o}\",\"BodySize\":{}}}\n\n\"{}\"\n",
            body.len(),
            b64_encode(body)
        )
    }

    fn out_hex(body: &[u8]) -> String {
        hex(&Sha256::digest(body))
    }

    #[test]
    fn put_then_get_round_trips_locally_and_through_the_remote() {
        let dir = scratch("go1");
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        let remote = Fake::default();
        let a = b64_encode(&[1, 2]);
        let body = b"hello hello hello hello hello hello hello hello".repeat(20);
        let script = format!(
            "{}{}{{\"ID\":4,\"Command\":\"close\"}}\n",
            put_req(2, &a, &body),
            get_req(3, &a)
        );
        let r = session(&local, Some(&remote), &script);
        assert_eq!(r[0]["KnownCommands"].as_array().unwrap().len(), 3);
        assert_eq!(
            fs::read(by_id(&r, 2)["DiskPath"].as_str().unwrap()).unwrap(),
            body
        );
        assert_eq!(by_id(&r, 3)["OutputID"], b64_encode(&Sha256::digest(&body)));
        assert_eq!(by_id(&r, 3)["Size"], body.len());
        assert_eq!(r.last().unwrap()["ID"], 4);
        assert_eq!(r.len(), 4);
        // one compressed object per action, no separate output object
        let stored = remote.raw("a-0102").unwrap();
        assert!(stored.len() < body.len() / 2, "{}", stored.len());
        assert!(stored.starts_with(format!("{} {} lz4\n", out_hex(&body), body.len()).as_bytes()));
        assert_eq!(remote.data.lock().unwrap().len(), 1);

        // a fresh machine with an empty local dir fills from the remote
        let other = Local::open(dir.join("d"), 1 << 20).unwrap();
        let r = session(&other, Some(&remote), &get_req(1, &a));
        assert_eq!(
            fs::read(by_id(&r, 1)["DiskPath"].as_str().unwrap()).unwrap(),
            body
        );
        let cold = Local::open(dir.join("e"), 1 << 20).unwrap();
        let r = session(&cold, None, &get_req(1, &a));
        assert_eq!(by_id(&r, 1)["Miss"], true);
    }

    #[test]
    fn entries_written_by_older_clients_are_still_read() {
        let dir = scratch("go-legacy");
        let remote = Fake::default();
        let body = b"old body".to_vec();
        let o = out_hex(&body);
        remote.put("a-0a0b", format!("{o} {}", body.len()).as_bytes());
        remote.put(&format!("o-{o}"), &body);
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        let r = session(&local, Some(&remote), &get_req(1, &b64_encode(&[10, 11])));
        assert_eq!(
            fs::read(by_id(&r, 1)["DiskPath"].as_str().unwrap()).unwrap(),
            body
        );
    }

    #[test]
    fn a_remote_body_that_does_not_match_its_output_id_is_a_miss() {
        let dir = scratch("go-bad");
        let remote = Fake::default();
        let mut v = pack(&out_hex(b"right"), b"wrong");
        remote.put("a-0c", &v);
        v.truncate(v.len() - 1);
        remote.put("a-0d", &v);
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        let r = session(
            &local,
            Some(&remote),
            &format!(
                "{}{}",
                get_req(1, &b64_encode(&[12])),
                get_req(2, &b64_encode(&[13]))
            ),
        );
        assert_eq!(by_id(&r, 1)["Miss"], true);
        assert_eq!(by_id(&r, 2)["Miss"], true);
        assert!(local.get("0c").is_none());
    }

    #[test]
    fn packing_compresses_only_when_it_pays() {
        let text = b"abcabcabcabcabcabcabcabcabcabcabcabcabcabc".repeat(50);
        assert_eq!(
            unpack(&pack("ab", &text)),
            Some(Packed::Full("ab".into(), text.clone()))
        );
        let mut noise = vec![0u8; 4096];
        getrandom::fill(&mut noise).unwrap();
        let p = pack("ab", &noise);
        assert!(p.starts_with(b"ab 4096 raw\n"));
        assert_eq!(unpack(&p), Some(Packed::Full("ab".into(), noise)));
        assert_eq!(
            unpack(&pack("ab", b"")),
            Some(Packed::Full("ab".into(), Vec::new()))
        );
        assert_eq!(unpack(b"ab 5"), Some(Packed::Legacy("ab".into())));
        assert_eq!(unpack(b"zz 5"), None);
        assert_eq!(unpack(b"ab 5 gzip\nhello"), None);
        assert_eq!(unpack(b"ab 6 raw\nhello"), None);
        let huge = format!("{} {} lz4\nabcd", "ab", GO_LZ4_MAX).into_bytes();
        assert_eq!(
            unpack(&huge),
            None,
            "a tiny payload cannot claim a huge body"
        );
        let ratio = |size: usize, payload: usize| {
            let mut v = format!("ab {size} lz4\n").into_bytes();
            v.extend(std::iter::repeat_n(0u8, payload));
            unpack(&v)
        };
        assert_eq!(ratio(255 * 8 + 65, 8), None);
        assert_eq!(ratio(GO_LZ4_MAX as usize + 1, 1 << 20), None);
    }

    #[test]
    fn outputs_cheaper_to_rebuild_than_to_fetch_are_not_uploaded() {
        let ms = Duration::from_millis;
        assert!(worth_uploading(None, 1 << 30));
        assert!(!worth_uploading(Some(ms(1)), 100));
        assert!(worth_uploading(Some(ms(50)), 100));
        // 10 MiB takes about 400 ms to fetch at the assumed rate
        assert!(!worth_uploading(Some(ms(300)), 10 << 20));
        assert!(worth_uploading(Some(ms(800)), 10 << 20));

        // the clock stands still, so the put took no time to build after its miss: only the local side keeps it
        let dir = scratch("go-skip");
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        let remote = Fake::default();
        let a = b64_encode(&[5]);
        let script = format!("{}{}", get_req(1, &a), put_req(2, &a, b"tiny"));
        let start = Instant::now();
        let still = move || start;
        let r = session_at(&local, Some(&remote), &script, &still);
        assert_eq!(by_id(&r, 1)["Miss"], true);
        assert!(by_id(&r, 2)["DiskPath"].is_string());
        assert!(remote.raw("a-05").is_none());
        assert!(local.get("05").is_some());

        // a clock that moves a second each reading: the same output now took longer to build than to fetch
        let local = Local::open(dir.join("d"), 1 << 20).unwrap();
        let ticks = AtomicU64::new(0);
        let moving = || start + Duration::from_secs(ticks.fetch_add(1, Ordering::Relaxed));
        let r = session_at(&local, Some(&remote), &script, &moving);
        assert!(by_id(&r, 2)["DiskPath"].is_string());
        assert!(remote.raw("a-05").is_some());
    }

    #[test]
    fn many_lookups_are_answered_while_the_remote_is_slow() {
        // each lookup holds until every worker has one in flight, so a serial server could never get past the first
        #[derive(Default)]
        struct Slow {
            fake: Fake,
            in_flight: AtomicU32,
            peak: AtomicU32,
        }
        impl Remote for Slow {
            fn get(&self, key: &str) -> Option<Vec<u8>> {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(30);
                while (self.peak.load(Ordering::SeqCst) as usize) < GO_GET_WORKERS
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(1));
                }
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                self.fake.get(key)
            }
            fn put(&self, key: &str, data: &[u8]) -> bool {
                self.fake.put(key, data)
            }
        }
        let dir = scratch("go-par");
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        let remote = Slow::default();
        let script: String = (0..16u8)
            .map(|i| get_req(i64::from(i) + 1, &b64_encode(&[i])))
            .collect();
        let r = session(&local, Some(&remote), &script);
        assert_eq!(r.len(), 17);
        assert!(r.iter().skip(1).all(|v| v["Miss"] == true));
        assert_eq!(remote.peak.load(Ordering::SeqCst) as usize, GO_GET_WORKERS);
        assert_eq!(remote.fake.gets.load(Ordering::Relaxed), 16);
    }

    #[test]
    fn a_wrong_body_size_is_an_error_response_not_a_crash() {
        let dir = scratch("go2");
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        let (a, o) = (b64_encode(&[1]), b64_encode(&[2]));
        let script = format!(
            "{{\"ID\":1,\"Command\":\"put\",\"ActionID\":\"{a}\",\"OutputID\":\"{o}\",\"BodySize\":9}}\n\"{}\"\n",
            b64_encode(b"abc")
        );
        let r = session(&local, None, &script);
        assert!(r[1]["Err"].as_str().unwrap().contains("size"));
    }

    #[test]
    fn the_local_dir_is_pruned_oldest_first_to_its_bound() {
        let dir = scratch("go3");
        let local = Local::open(dir.join("c"), 1000).unwrap();
        for i in 0..8u8 {
            local
                .put(&format!("a{i:02x}"), &format!("{i:02x}"), &[i; 300])
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        local.prune();
        let total: u64 = ["a", "o"]
            .iter()
            .flat_map(|s| fs::read_dir(dir.join("c").join(s)).unwrap().flatten())
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(total <= 1000, "{total}");
        assert!(local.get("a07").is_some());
        assert!(local.get("a00").is_none());
    }

    #[test]
    fn pruning_a_dir_reports_the_bytes_it_removed_and_leaves_a_missing_one_alone() {
        let dir = scratch("go4");
        assert_eq!(prune_dir(&dir.join("never"), 1000), 0);
        assert!(
            !dir.join("never").exists(),
            "pruning never creates the cache"
        );
        let local = Local::open(dir.join("c"), 1 << 20).unwrap();
        for i in 0..8u8 {
            local
                .put(&format!("a{i:02x}"), &format!("{i:02x}"), &[i; 300])
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let size = |d: &Path| -> u64 {
            ["a", "o"]
                .iter()
                .flat_map(|s| fs::read_dir(d.join(s)).unwrap().flatten())
                .map(|e| e.metadata().unwrap().len())
                .sum()
        };
        let before = size(&dir.join("c"));
        assert_eq!(prune_dir(&dir.join("c"), 1 << 20), 0, "within its bound");
        let freed = prune_dir(&dir.join("c"), 1000);
        assert!(freed > 0);
        assert_eq!(size(&dir.join("c")), before - freed);
        assert!(size(&dir.join("c")) <= 1000);
    }

    #[test]
    fn namespaces_are_validated_and_sanitised() {
        assert!(valid_namespace("my-proj_1.0"));
        assert!(
            !valid_namespace("") && !valid_namespace("a b") && !valid_namespace(&"a".repeat(65))
        );
        assert_eq!(sanitize_namespace("my proj/x"), "my-proj-x");
    }

    #[test]
    fn bound_namespaces_follow_the_servers_rules() {
        assert!(bound_namespace_ok("prj_1:a.b-C"));
        assert!(bound_namespace_ok(&"a".repeat(128)));
        assert!(
            !bound_namespace_ok("") && !bound_namespace_ok("a/b") && !bound_namespace_ok("a b")
        );
        assert!(!bound_namespace_ok(&"a".repeat(129)));
    }

    #[test]
    fn a_linked_directory_is_cached_under_its_project_id() {
        assert_eq!(
            cache_namespace(Some("prj_1"), Some("shared"), "web", "m1"),
            "prj_1"
        );
        assert_eq!(cache_namespace(Some("prj_1"), None, "other", "m2"), "prj_1");
        let fallback = cache_namespace(None, None, "web", "m1");
        assert_eq!(cache_namespace(Some("a/b"), None, "web", "m1"), fallback);
    }

    #[test]
    fn an_unlinked_namespace_is_stable_distinct_and_never_a_project_id() {
        let a = cache_namespace(None, None, "web", "m1");
        assert_eq!(a, cache_namespace(None, None, "web", "m1"));
        assert_ne!(a, cache_namespace(None, None, "api", "m1"));
        assert_ne!(a, cache_namespace(None, None, "web", "m2"));
        assert!(a.starts_with("web-") && valid_namespace(&a) && bound_namespace_ok(&a));

        let team = cache_namespace(None, Some("team"), "web", "m1");
        assert_eq!(team, cache_namespace(None, Some("team"), "api", "m1"));
        assert_ne!(team, a);

        // a .proj cannot name another project's partition
        assert_ne!(cache_namespace(None, Some("prj_1"), "web", "m1"), "prj_1");
        let long = cache_namespace(None, None, &"x".repeat(300), "m1");
        assert!(valid_namespace(&long));
    }

    fn dirs_with_account(tag: &str) -> (PathBuf, Dirs) {
        let base = scratch(tag);
        let d = Dirs::under(&base.join("home"));
        let v = json!({
            "url": "https://proj.sh",
            "machine_id": "m1",
            "token": "pjm_secret",
            "cache_token": "pjc_legacy",
            "cache_token_id": "old"
        });
        let bytes = serde_json::to_vec(&v).unwrap();
        config::write_private(&d.config, crate::cloud::ACCOUNT_FILE, &bytes).unwrap();
        (base, d)
    }

    #[test]
    fn tokens_are_stored_per_namespace_beside_the_legacy_one() {
        let (base, d) = dirs_with_account("tokens");
        assert_eq!(stored_token(&d, "prj_1"), None);
        store_token(&d, "prj_1", "t1", "pjc_one").unwrap();
        store_token(&d, "prj_2", "t2", "pjc_two").unwrap();
        assert_eq!(stored_token(&d, "prj_1").as_deref(), Some("pjc_one"));
        assert_eq!(stored_token(&d, "prj_2").as_deref(), Some("pjc_two"));
        assert_eq!(stored_token(&d, "prj_3"), None);
        let v = read_account_json(&d).unwrap();
        assert_eq!(v["cache_token"], "pjc_legacy");
        assert_eq!(v["token"], "pjm_secret");
        assert!(Account::load(&d).unwrap().is_some());
        #[cfg(unix)]
        assert_eq!(crate::sys::mode_of(Account::path(&d)) & 0o777, 0o600);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_account_wide_token_is_never_exported_into_a_build() {
        let (base, d) = dirs_with_account("legacy");
        for ns in ["prj_1", "default", "web"] {
            assert_eq!(stored_token(&d, ns), None);
        }
        store_token(&d, "prj_1", "t1", "pjc_scoped").unwrap();
        let token = stored_token(&d, "prj_1").unwrap();
        let (exe, st) = (PathBuf::from("/bin/proj"), PathBuf::from("/s"));
        let c = Ctx {
            token: &token,
            namespace: "prj_1",
            ..ctx(&exe, &st)
        };
        let w = wire(&Tool::ALL, &c);
        assert_eq!(
            get(&w, "SCCACHE_WEBDAV_ENDPOINT"),
            Some("https://proj.sh/v1/cache/sccache/prj_1")
        );
        let mut all: Vec<&str> = w.env.iter().map(|(_, v)| v.as_str()).collect();
        all.extend(w.files.iter().map(|(_, text)| text.as_str()));
        let text = all.join("\n");
        assert!(text.contains("pjc_scoped"));
        assert!(!text.contains("pjc_legacy"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn only_a_link_on_the_accounts_server_names_the_namespace() {
        let base = scratch("link");
        let d = Dirs::under(&base.join("home"));
        let proj = base.join("web");
        let sub = proj.join("crates");
        fs::create_dir_all(&sub).unwrap();
        let other = base.join("other");
        fs::create_dir_all(&other).unwrap();
        links::record(&d, &proj, "prj_7", "web", "https://proj.sh").unwrap();
        let id = |p: &Path, url: &str| linked_project_id(&d, p, url).unwrap();
        assert_eq!(id(&proj, "https://proj.sh").as_deref(), Some("prj_7"));
        assert_eq!(id(&sub, "https://proj.sh").as_deref(), Some("prj_7"));
        assert_eq!(id(&proj, "https://other.example"), None);
        assert_eq!(id(&other, "https://proj.sh"), None);
        fs::remove_dir_all(&base).unwrap();
    }
}
