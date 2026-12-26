use crate::config::{self, Dirs};
use crate::crypto::approvals::{APPROVED_FILE, DENIED_FILE, EPOCHS_FILE, LOCK_FILE};
use crate::crypto::trust::{IDENTITY_FILE, PEERS_FILE};
use crate::ctl::{self, CtlReq};
use crate::guest::{hub, padded};
use crate::tui::{json_str, unescape};
use std::{
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(target_os = "macos")]
const MACFUSE_BUNDLE: &str = "/Library/Filesystems/macfuse.fs";
#[cfg(target_os = "macos")]
const MACFUSE_MIN: (u32, u32) = (5, 5);
// darwin 24.4 is macos 15.4
#[cfg(target_os = "macos")]
const FSKIT_DARWIN_MIN: (u32, u32) = (24, 4);
// proj's own module, and the first kernel seen to forget the names it is told to
#[cfg(target_os = "macos")]
const NATIVE_DARWIN_MIN: (u32, u32) = (27, 0);
#[cfg(target_os = "macos")]
const NATIVE_DARWIN_GOOD: (u32, u32) = (27, 2);
#[cfg(target_os = "macos")]
const FSKIT_MODULE_ID: &str = "io.macfuse.app.fsmodule.macfuse";
#[cfg(target_os = "macos")]
const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const FINDER_LITTER: &str = ".DS_Store";
#[cfg(target_os = "linux")]
const KERNEL_MIN: (u32, u32) = (5, 15);
#[cfg(target_os = "linux")]
const PASSTHROUGH_MIN: (u32, u32) = (6, 9);
#[cfg(target_os = "linux")]
const WATCHES_MIN: u64 = 524_288;
const CACHE_FREE_WARN: u64 = 2 << 30;
const SKEW_WARN_MS: u64 = 1_000;
#[cfg(target_os = "linux")]
const CAP_SYS_ADMIN: u32 = 21;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const PROC_MAX: u64 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Pass,
    Info,
    Warn,
    Fail,
}

impl Level {
    pub fn word(self) -> &'static str {
        match self {
            Level::Pass => "pass",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Fail => "fail",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
    pub fix: Option<String>,
    // the fix as an exact command a front end can run: "proj" for this cli, otherwise an absolute tool path
    pub run: Option<Vec<String>>,
}

fn check(
    name: &'static str,
    level: Level,
    detail: impl Into<String>,
    fix: Option<String>,
) -> Check {
    Check {
        name,
        level,
        detail: detail.into(),
        fix,
        run: None,
    }
}

impl Check {
    fn runnable(mut self, argv: &[&str]) -> Self {
        self.run = Some(argv.iter().map(|a| (*a).to_owned()).collect());
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct Opts {
    pub mount: Option<PathBuf>,
    pub allow_other: bool,
}

pub fn run(dirs: &Dirs, o: &Opts) -> Vec<Check> {
    let mut out = Vec::with_capacity(20);
    #[cfg(target_os = "linux")]
    {
        out.push(dev_fuse());
        out.push(fusermount());
        let kernel = kernel_version();
        out.push(kernel_check(kernel));
        out.push(cap_sys_admin(kernel));
        out.push(fuse_conf(o.allow_other));
    }
    #[cfg(target_os = "macos")]
    out.extend(macos_guest(o));
    let bases = hub::running(dirs);
    if cfg!(windows) || !bases.is_empty() {
        out.push(base_mounts(&bases));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        out.push(mount_point(o.mount.as_deref(), &bases));
        out.push(stale_mounts());
    }
    #[cfg(windows)]
    {
        out.push(mount_point(o.mount.as_deref(), &bases));
        out.push(winfsp());
        out.push(windows_symlinks());
        out.push(windows_long_paths());
    }
    #[cfg(any(target_os = "macos", windows))]
    if let Ok(cwd) = std::env::current_dir() {
        out.push(project_volume(&cwd));
    }
    out.push(cache_space(&dirs.cache));
    #[cfg(target_os = "linux")]
    out.push(reflink(&dirs.cache));
    #[cfg(target_os = "macos")]
    out.push(clonefile(&dirs.cache));
    #[cfg(target_os = "linux")]
    out.push(inotify_watches());
    out.push(clock_skew(dirs));
    out.push(git());
    out.extend(std::env::current_dir().ok().and_then(|d| git_remotes(&d)));
    out.push(github());
    out.push(build_cache());
    out.push(trust_files(&dirs.config));
    out.extend(account_key(dirs));
    out.push(config_file());
    out.push(server_url());
    #[cfg(target_os = "macos")]
    out.push(macos_backend());
    out.push(skills_installed());
    out.push(frust_check(
        crate::run::frust::available(),
        std::env::current_dir().is_ok_and(|d| crate::run::frust::preferred(&d)),
    ));
    out
}

fn frust_check(available: bool, preferred: bool) -> Check {
    const N: &str = "frust";
    if available {
        let state = if preferred { "on" } else { "off" };
        check(
            N,
            Level::Pass,
            format!("fcargo and fclippy on PATH (prefer_frust {state})"),
            None,
        )
    } else {
        check(N, Level::Info, "not installed: proj uses cargo", None)
    }
}

// the heading a check sits under in the styled report
pub const GROUPS: [&str; 5] = ["Mounting", "Storage", "Tools", "proj", "Other"];

pub fn group(name: &str) -> &'static str {
    match name {
        "/dev/fuse" | "fusermount3" | "kernel" | "CAP_SYS_ADMIN" | "fuse.conf" | "macFUSE"
        | "libfuse3" | "FSKit module" | "proj FSKit module" | "macOS" | "macOS backend"
        | "mount point" | "stale mounts" | "base mounts" => "Mounting",
        "cache space" | "reflink" | "clonefile" | "max_user_watches" | "project volume" => {
            "Storage"
        }
        "git" | "git remotes" | "github" | "build cache" | "agent skill" | "frust" => "Tools",
        "clock skew" | "trust files" | "config file" | "server" => "proj",
        _ => "Other",
    }
}

fn config_file() -> Check {
    use crate::settings;
    const N: &str = "config file";
    let path = match settings::config_path() {
        Ok(p) => p,
        Err(e) => {
            return check(
                N,
                Level::Warn,
                format!("cannot locate: {e}"),
                Some("set HOME to an absolute path".into()),
            );
        }
    };
    if fs::metadata(&path).is_err() {
        return check(
            N,
            Level::Info,
            format!("{} does not exist; built-in defaults apply", path.display()),
            None,
        );
    }
    match settings::Settings::load(&path) {
        Err(e) => check(
            N,
            Level::Fail,
            e,
            Some("fix it with `proj config edit`".into()),
        ),
        Ok(s) => {
            let warnings = s.warnings(&path);
            if warnings.is_empty() {
                check(N, Level::Pass, path.display().to_string(), None)
            } else {
                check(
                    N,
                    Level::Warn,
                    warnings.join("; "),
                    Some("fix them with `proj config edit`".into()),
                )
            }
        }
    }
}

fn server_url() -> Check {
    use crate::cloud::CloudCfg;
    const N: &str = "server";
    let (settings, _) = crate::settings::load_default().unwrap_or_default();
    let env_url = crate::settings::env_url();
    match CloudCfg::resolve(None, env_url.as_deref(), settings.server()) {
        Ok((c, src)) => check(
            N,
            Level::Info,
            format!("{} (from {})", c.url, src.word()),
            None,
        ),
        Err(e) => check(
            N,
            Level::Fail,
            e,
            Some("fix it with `proj config set server URL` or unset PROJ_CLOUD_URL".into()),
        ),
    }
}

#[cfg(target_os = "macos")]
fn macos_backend() -> Check {
    const N: &str = "macOS backend";
    let b = crate::settings::macos_backend();
    let detail = match b {
        crate::settings::MacBackend::Auto => {
            "auto: proj's own module, or macFUSE's FSKit where the module is not installed"
                .to_owned()
        }
        other => format!(
            "{} only (mount.macos_backend in the config file)",
            other.word()
        ),
    };
    check(N, Level::Info, detail, None)
}

fn skills_installed() -> Check {
    use crate::skills;
    const N: &str = "agent skill";
    let Ok(home) = config::home() else {
        return check(N, Level::Info, "HOME is not set", None);
    };
    skills_report(&skills::status(&home))
}

fn skills_report(all: &[crate::skills::Status]) -> Check {
    use crate::skills::State;
    const N: &str = "agent skill";
    let detail: Vec<String> = all
        .iter()
        .map(|s| format!("{}: {}", s.label, s.state.word()))
        .collect();
    let detail = detail.join(", ");
    let install = |detail: String| {
        check(
            N,
            Level::Info,
            detail,
            Some("proj skills install".to_owned()),
        )
        .runnable(&["proj", "skills", "install"])
    };
    if all.iter().any(|s| s.state == State::Outdated) {
        return install(detail);
    }
    if all.iter().any(|s| s.state == State::Current) {
        return check(N, Level::Pass, detail, None);
    }
    install(detail)
}

// the toolchains the build cache would wire in the current directory, and which of them are not installed
fn build_cache() -> Check {
    let Ok(root) = std::env::current_dir() else {
        return check(
            "build cache",
            Level::Info,
            "current directory unknown",
            None,
        );
    };
    let central = crate::settings::load_default()
        .map(|(s, _)| s.build_defaults())
        .unwrap_or_default();
    build_cache_at(&root, &central)
}

fn build_cache_at(root: &std::path::Path, central: &crate::cloud::buildcache::Defaults) -> Check {
    use crate::cloud::buildcache;
    const N: &str = "build cache";
    let cfg = match buildcache::effective_config(root, central) {
        Ok(c) => c,
        Err(e) => {
            return check(
                N,
                Level::Warn,
                e,
                Some("fix the .proj file; see docs/configuration.md".into()),
            );
        }
    };
    if !cfg.enabled {
        let detail = if cfg.enabled_explicit || central.enabled.is_some() {
            "disabled by .proj or the config file"
        } else {
            "off (opt-in): only the user turns it on, in their own terminal"
        };
        return check(N, Level::Info, detail, None);
    }
    let tools = cfg
        .tools
        .unwrap_or_else(|| buildcache::detect(root, &buildcache::which));
    if tools.is_empty() {
        return check(
            N,
            Level::Info,
            "no cacheable build tools detected here",
            None,
        );
    }
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    let missing: Vec<&str> = tools
        .iter()
        .map(|t| t.binary())
        .filter(|b| !buildcache::which(b))
        .collect();
    if missing.is_empty() {
        return check(
            N,
            Level::Pass,
            format!("{} (use `proj run`)", names.join(", ")),
            None,
        );
    }
    check(
        N,
        Level::Warn,
        format!(
            "detected {}; not installed: {}",
            names.join(", "),
            missing.join(", ")
        ),
        Some("install the missing tools, or limit them with `tools = [...]` in .proj".into()),
    )
}

pub fn failed(checks: &[Check]) -> bool {
    checks.iter().any(|c| c.level == Level::Fail)
}

pub fn render(checks: &[Check]) -> String {
    let mut s = String::with_capacity(checks.len() * 96);
    let w = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in checks {
        let _ = writeln!(
            s,
            "{:<4}  {:<w$}  {}",
            c.level.word().to_ascii_uppercase(),
            c.name,
            c.detail
        );
        if let Some(f) = &c.fix {
            let _ = writeln!(s, "{:<4}  {:<w$}  fix: {f}", "", "");
        }
    }
    let n = |l: Level| checks.iter().filter(|c| c.level == l).count();
    let _ = writeln!(
        s,
        "\n{} passed, {} warnings, {} failed",
        n(Level::Pass),
        n(Level::Warn),
        n(Level::Fail)
    );
    s
}

pub fn render_json(checks: &[Check]) -> String {
    let mut s = String::from("[");
    for (i, c) in checks.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str("{\"check\":");
        json_str(&mut s, c.name);
        s.push_str(",\"level\":");
        json_str(&mut s, c.level.word());
        s.push_str(",\"detail\":");
        json_str(&mut s, &c.detail);
        s.push_str(",\"fix\":");
        match &c.fix {
            Some(f) => json_str(&mut s, f),
            None => s.push_str("null"),
        }
        s.push_str(",\"run\":");
        match &c.run {
            Some(argv) => {
                s.push('[');
                for (j, a) in argv.iter().enumerate() {
                    if j > 0 {
                        s.push(',');
                    }
                    json_str(&mut s, a);
                }
                s.push(']');
            }
            None => s.push_str("null"),
        }
        s.push('}');
    }
    s.push(']');
    s
}

#[cfg(target_os = "linux")]
fn euid_root() -> bool {
    rustix::process::geteuid().is_root()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_small(p: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut s = String::new();
    fs::File::open(p)?.take(PROC_MAX).read_to_string(&mut s)?;
    Ok(s)
}

#[cfg(target_os = "linux")]
fn dev_fuse() -> Check {
    const N: &str = "/dev/fuse";
    match fs::OpenOptions::new().read(true).write(true).open(N) {
        Ok(_) => check(N, Level::Pass, "readable and writable", None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => check(
            N,
            Level::Fail,
            "missing",
            Some("sudo modprobe fuse, or enable FUSE for this VM or container".into()),
        ),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => check(
            N,
            Level::Fail,
            "not accessible to this user",
            Some("sudo chmod 0666 /dev/fuse, or add your user to the group that owns it".into()),
        ),
        Err(e) => check(
            N,
            Level::Fail,
            format!("cannot open: {e}"),
            Some("check that the fuse module is loaded: lsmod | grep fuse".into()),
        ),
    }
}

#[cfg(target_os = "linux")]
fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(
            ["/usr/bin", "/bin", "/usr/local/bin"]
                .iter()
                .map(PathBuf::from),
        )
        .map(|d| d.join(bin))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
}

#[cfg(target_os = "linux")]
fn fusermount() -> Check {
    use std::os::unix::fs::MetadataExt;
    const N: &str = "fusermount3";
    let Some(p) = find_in_path(N) else {
        return check(
            N,
            Level::Fail,
            "not found",
            Some("install fuse3 (apt install fuse3, dnf install fuse3, pacman -S fuse3)".into()),
        );
    };
    let Ok(m) = fs::metadata(&p) else {
        return check(N, Level::Fail, format!("cannot stat {}", p.display()), None);
    };
    if m.mode() & 0o4000 != 0 && m.uid() == 0 {
        check(
            N,
            Level::Pass,
            format!("{} is setuid root", p.display()),
            None,
        )
    } else if euid_root() {
        check(
            N,
            Level::Pass,
            format!("{} (running as root)", p.display()),
            None,
        )
    } else {
        check(
            N,
            Level::Fail,
            format!("{} is not setuid root", p.display()),
            Some(format!(
                "sudo chown root {0} && sudo chmod u+s {0}",
                p.display()
            )),
        )
    }
}

pub fn parse_kernel(release: &str) -> Option<(u32, u32)> {
    let mut it = release.trim().split(|c: char| !c.is_ascii_digit());
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    Some((major, minor))
}

#[cfg(target_os = "linux")]
fn kernel_version() -> Option<(u32, u32)> {
    parse_kernel(&read_small(Path::new("/proc/sys/kernel/osrelease")).ok()?)
}

#[cfg(target_os = "linux")]
fn kernel_check(k: Option<(u32, u32)>) -> Check {
    const N: &str = "kernel";
    match k {
        None => check(
            N,
            Level::Warn,
            "could not read /proc/sys/kernel/osrelease",
            None,
        ),
        Some(v) if v < KERNEL_MIN => check(
            N,
            Level::Fail,
            format!(
                "{}.{} is older than {}.{}",
                v.0, v.1, KERNEL_MIN.0, KERNEL_MIN.1
            ),
            Some("upgrade the guest kernel".into()),
        ),
        Some(v) if v >= PASSTHROUGH_MIN => check(
            N,
            Level::Pass,
            format!("{}.{}: FUSE passthrough supported", v.0, v.1),
            None,
        ),
        Some(v) => check(
            N,
            Level::Pass,
            format!(
                "{}.{}: writeback cache only, passthrough needs {}.{}+",
                v.0, v.1, PASSTHROUGH_MIN.0, PASSTHROUGH_MIN.1
            ),
            None,
        ),
    }
}

pub fn parse_cap_eff(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("CapEff:"))?;
    u64::from_str_radix(line.trim(), 16).ok()
}

#[cfg(target_os = "linux")]
fn cap_sys_admin(k: Option<(u32, u32)>) -> Check {
    const N: &str = "CAP_SYS_ADMIN";
    let caps = read_small(Path::new("/proc/self/status"))
        .ok()
        .as_deref()
        .and_then(parse_cap_eff);
    let has = caps.is_some_and(|c| c & (1 << CAP_SYS_ADMIN) != 0);
    let passthrough_kernel = k.is_some_and(|v| v >= PASSTHROUGH_MIN);
    match (has, passthrough_kernel) {
        (true, true) => check(N, Level::Pass, "present: file data can use kernel passthrough", None),
        (true, false) => check(N, Level::Info, "present, but the kernel is too old for passthrough", None),
        (false, _) => check(
            N,
            Level::Warn,
            "absent: file data is served by proj, not kernel passthrough",
            Some("run proj join as root for passthrough, or keep build output (CARGO_TARGET_DIR) outside the mount".into()),
        ),
    }
}

#[cfg(target_os = "linux")]
fn fuse_conf(allow_other: bool) -> Check {
    const N: &str = "fuse.conf";
    if !allow_other {
        return check(
            N,
            Level::Info,
            "user_allow_other not needed without --allow-other",
            None,
        );
    }
    if euid_root() {
        return check(N, Level::Pass, "running as root", None);
    }
    let ok = read_small(Path::new("/etc/fuse.conf"))
        .is_ok_and(|t| t.lines().any(|l| l.trim() == "user_allow_other"));
    if ok {
        check(N, Level::Pass, "user_allow_other is enabled", None)
    } else {
        check(
            N,
            Level::Fail,
            "user_allow_other is not enabled in /etc/fuse.conf",
            Some("echo user_allow_other | sudo tee -a /etc/fuse.conf".into()),
        )
    }
}

#[cfg(unix)]
pub fn is_enotconn(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENOTCONN)
}

// a mount whose daemon is gone: linux reports ENOTCONN, macfuse also reports ENXIO (device not configured)
#[cfg(unix)]
pub fn is_dead_mount(e: &io::Error) -> bool {
    is_enotconn(e) || (cfg!(target_os = "macos") && e.raw_os_error() == Some(libc::ENXIO))
}

// winfsp takes a mount down with the process that served it, so none outlives its daemon
#[cfg(windows)]
pub fn is_dead_mount(_: &io::Error) -> bool {
    false
}

fn unmount_hint(p: &Path) -> String {
    if cfg!(target_os = "macos") {
        format!("diskutil unmount force '{}'", p.display())
    } else {
        format!("fusermount3 -uz '{}'", p.display())
    }
}

fn first_entries(p: &Path) -> io::Result<Vec<OsString>> {
    fs::read_dir(p)?
        .take(2)
        .map(|e| e.map(|e| e.file_name()))
        .collect()
}

// finder creates a .DS_Store in any directory it has shown
pub fn only_finder_litter(names: &[OsString]) -> bool {
    matches!(names, [n] if n.as_os_str() == OsStr::new(FINDER_LITTER))
}

pub fn remove_finder_litter(p: &Path) {
    if cfg!(target_os = "macos") && first_entries(p).is_ok_and(|n| only_finder_litter(&n)) {
        let _ = fs::remove_file(p.join(FINDER_LITTER));
    }
}

// the same rules join applies before mounting
pub fn mount_point_problem(p: &Path) -> Option<(Level, String, Option<String>)> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) if is_dead_mount(&e) => Some((
            Level::Fail,
            if cfg!(target_os = "macos") {
                "stale proj mount (its daemon is gone)".into()
            } else {
                "stale proj mount (transport endpoint is not connected)".into()
            },
            Some(unmount_hint(p)),
        )),
        Err(e) => Some((Level::Fail, format!("cannot inspect: {e}"), None)),
        Ok(m) if !m.is_dir() => Some((
            Level::Fail,
            "exists and is not a directory".into(),
            Some("choose an empty directory".into()),
        )),
        Ok(_) if !owned_by_me(p) => Some((
            Level::Fail,
            "is owned by another user".into(),
            Some("choose a directory you own".into()),
        )),
        Ok(_) => match first_entries(p) {
            Ok(names) if names.is_empty() => None,
            Ok(names) if cfg!(target_os = "macos") && only_finder_litter(&names) => None,
            Ok(_) => Some((
                Level::Fail,
                "is not empty".into(),
                Some("choose an empty directory; proj never mounts over files".into()),
            )),
            Err(e) => Some((Level::Fail, format!("cannot list: {e}"), None)),
        },
    }
}

fn owned_by_me(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(p).is_ok_and(|m| m.uid() == rustix::process::getuid().as_raw())
    }
    #[cfg(windows)]
    {
        crate::sys::private::owned_by_me(p)
    }
}

// the volume proj host would serve from this directory
#[cfg(any(target_os = "macos", windows))]
fn project_volume(dir: &Path) -> Check {
    const N: &str = "project volume";
    match crate::sys::volume_of(dir) {
        Err(e) => check(N, Level::Warn, format!("{}: {e}", dir.display()), None),
        Ok((ty, false, _)) => check(
            N,
            Level::Warn,
            format!(
                "{} is on a network volume ({ty}): its changes are not reported to proj",
                dir.display()
            ),
            Some("keep the project on a local disk and run proj host there".into()),
        ),
        Ok((ty, true, true)) => check(N, Level::Pass, format!("{ty}, case-sensitive"), None),
        Ok((ty, true, false)) => check(
            N,
            Level::Info,
            format!(
                "{ty}, case-insensitive: guests cannot create names that differ only by case or unicode form"
            ),
            None,
        ),
    }
}

// the padded bases some `proj join` of this user has mounted, and the projects attached to each
fn base_mounts(bases: &[hub::Info]) -> Check {
    const N: &str = "base mounts";
    if bases.is_empty() {
        return check(
            N,
            Level::Info,
            "none: no running proj join owns a base",
            None,
        );
    }
    let one = |b: &hub::Info| {
        let names: Vec<String> = b
            .projects
            .iter()
            .map(|r| {
                let name = r.name.as_deref().unwrap_or("(connecting)");
                match (r.primary, r.mounted) {
                    (true, true) => format!("{name} (owner)"),
                    (true, false) => format!("{name} (owner, not mounted yet)"),
                    (false, true) => name.to_owned(),
                    (false, false) => format!("{name} (not mounted yet)"),
                }
            })
            .collect();
        let n = names.len();
        format!(
            "{}: {n} project{} [{}]",
            b.path.display(),
            if n == 1 { "" } else { "s" },
            names.join(", ")
        )
    };
    let list: Vec<String> = bases.iter().map(one).collect();
    check(
        N,
        Level::Pass,
        format!(
            "{}; ending the owning terminal unmounts the base and every project in it",
            list.join("; ")
        ),
        None,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn mount_point(p: Option<&Path>, bases: &[hub::Info]) -> Check {
    const N: &str = "mount point";
    let Some(p) = p else {
        return check(
            N,
            Level::Info,
            "pass --mount PATH to check a specific mount point",
            None,
        );
    };
    if let Some(b) = bases.iter().find(|b| padded::same_base(&b.path, p)) {
        let n = b.projects.len();
        return check(
            N,
            Level::Pass,
            format!(
                "{} is the base of a running proj join with {n} project{} attached",
                p.display(),
                if n == 1 { "" } else { "s" }
            ),
            None,
        );
    }
    match mount_point_problem(p) {
        None => check(N, Level::Pass, format!("{} is usable", p.display()), None),
        Some((level, why, fix)) => check(N, level, format!("{} {why}", p.display()), fix),
    }
}

pub fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && let Some(oct) = b.get(i + 1..i + 4)
            && oct.iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push(((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0'));
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// mount points of proj fuse mounts listed in a mountinfo table
pub fn proj_mounts(mountinfo: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mp) = pre.split(' ').nth(4) else {
            continue;
        };
        let mut post = post.split(' ');
        let (Some(fstype), Some(source)) = (post.next(), post.next()) else {
            continue;
        };
        if fstype.starts_with("fuse") && (fstype.contains("proj") || source == "proj") {
            out.push(PathBuf::from(unescape_mountinfo(mp)));
        }
    }
    out
}

// mount points of proj mounts in `mount` output, lines shaped `source on /path (type, options)`
pub fn proj_mounts_bsd(listing: &str) -> Vec<PathBuf> {
    listing
        .lines()
        .filter_map(|l| {
            let (source, rest) = l.split_once(" on ")?;
            let at = rest.rfind(" (")?;
            let named =
                source == "proj" || source.starts_with("proj@") || source.starts_with("proj://");
            named.then(|| PathBuf::from(&rest[..at]))
        })
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stale_mounts_report(mounts: Vec<PathBuf>) -> Check {
    const N: &str = "stale mounts";
    let stale: Vec<&PathBuf> = mounts
        .iter()
        .filter(|p| fs::metadata(p).is_err_and(|e| is_dead_mount(&e)))
        .collect();
    if let Some(first) = stale.first() {
        let list = stale
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return check(
            N,
            Level::Fail,
            format!("not connected: {list}"),
            Some(unmount_hint(first)),
        );
    }
    match mounts.len() {
        0 => check(N, Level::Pass, "none", None),
        n => check(N, Level::Pass, format!("{n} healthy proj mount(s)"), None),
    }
}

#[cfg(target_os = "linux")]
fn stale_mounts() -> Check {
    let Ok(info) = read_small(Path::new("/proc/self/mountinfo")) else {
        return check(
            "stale mounts",
            Level::Warn,
            "cannot read /proc/self/mountinfo",
            None,
        );
    };
    stale_mounts_report(proj_mounts(&info))
}

#[cfg(target_os = "macos")]
fn stale_mounts() -> Check {
    match run_timeout("/sbin/mount", &[], TOOL_TIMEOUT) {
        Some((true, listing)) => stale_mounts_report(proj_mounts_bsd(&listing)),
        _ => check(
            "stale mounts",
            Level::Warn,
            "cannot list mounts with mount(8)",
            None,
        ),
    }
}

// stdout of a system tool, or None when it cannot start or outlives the limit
#[cfg(target_os = "macos")]
fn run_timeout(prog: &str, args: &[&str], limit: std::time::Duration) -> Option<(bool, String)> {
    use std::io::Read;
    use std::time::{Duration, Instant};
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stdout).take(PROC_MAX).read_to_end(&mut buf);
        buf
    });
    let end = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => break None,
        }
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let out = reader.join().unwrap_or_default();
    Some((
        status?.success(),
        String::from_utf8_lossy(&out).into_owned(),
    ))
}

// the text of the string element that follows a key in an xml property list
pub fn plist_string(plist: &str, key: &str) -> Option<String> {
    let tag = format!("<key>{key}</key>");
    let after = plist[plist.find(&tag)? + tag.len()..]
        .trim_start()
        .strip_prefix("<string>")?;
    Some(after[..after.find("</string>")?].trim().to_owned())
}

// pluginkit -m marks an enabled extension with a leading plus
pub fn pluginkit_enabled(listing: &str, id: &str) -> bool {
    listing
        .lines()
        .any(|l| l.trim_start().starts_with('+') && l.contains(id))
}

#[cfg(target_os = "macos")]
fn macos_guest(o: &Opts) -> Vec<Check> {
    let mut out = Vec::with_capacity(6);
    let installed = Path::new(MACFUSE_BUNDLE).is_dir();
    let module = crate::sys::macos::fskit::status();
    if module == crate::sys::macos::fskit::Status::Enabled {
        out.push(proj_module(module, false, o.mount.is_some()));
        out.push(macfuse_not_needed(installed));
    } else {
        let macfuse_works = installed && crate::sys::macos::fuse3::probe().is_ok();
        out.push(proj_module(module, macfuse_works, o.mount.is_some()));
        out.push(macfuse(installed, o.mount.is_some()));
        if installed {
            out.push(libfuse3());
            out.push(fskit_module());
        }
    }
    out.push(macos_version());
    out
}

// with the native module enabled macFUSE is never loaded or queried; only its bundle plist is read
#[cfg(target_os = "macos")]
fn macfuse_not_needed(installed: bool) -> Check {
    let note = match installed.then(macfuse_version).flatten() {
        Some(v) => format!(" (macFUSE {v} is installed)"),
        None => String::new(),
    };
    check(
        "macFUSE",
        Level::Info,
        format!("not needed: proj's own FSKit module is enabled{note}"),
        None,
    )
}

#[cfg(target_os = "macos")]
fn macfuse_version() -> Option<String> {
    let plist = read_small(&Path::new(MACFUSE_BUNDLE).join("Contents/Info.plist")).ok()?;
    plist_string(&plist, "CFBundleShortVersionString")
}

// the exact command that opens the module's app, or the settings app when it cannot be found
#[cfg(target_os = "macos")]
fn open_module_argv(app: Option<&Path>) -> Vec<String> {
    match app {
        Some(p) => vec!["/usr/bin/open".to_owned(), p.display().to_string()],
        None => ["/usr/bin/open", "-b", "com.apple.systempreferences"]
            .map(str::to_owned)
            .to_vec(),
    }
}

#[cfg(target_os = "macos")]
const MODULE_SETTINGS: &str = "enable \"proj\" in System Settings > General > Login Items & Extensions > File System Extensions (or run `open ~/Applications/Proj.app`)";

// proj's own FSKit module is the backend wherever it is installed; macFUSE only has to work where it is missing
#[cfg(target_os = "macos")]
fn proj_module(
    status: crate::sys::macos::fskit::Status,
    macfuse_works: bool,
    wanted: bool,
) -> Check {
    use crate::sys::macos::fskit::Status;
    const N: &str = "proj FSKit module";
    const INSTALL: &str = "install Proj.app with scripts/macos-app.sh --install";
    match status {
        Status::Enabled => check(N, Level::Pass, "installed and enabled", None),
        Status::Disabled => {
            let mut c = check(
                N,
                Level::Warn,
                "installed but not enabled: proj cannot mount until it is enabled",
                Some(MODULE_SETTINGS.into()),
            );
            c.run = Some(open_module_argv(
                crate::sys::macos::fskit::app_path().as_deref(),
            ));
            c
        }
        Status::Missing if macfuse_works => check(
            N,
            Level::Info,
            "not installed: proj mounts through macFUSE",
            Some(INSTALL.into()),
        ),
        Status::Missing if !wanted => check(
            N,
            Level::Info,
            "not installed (only proj join needs a file system module)",
            Some(INSTALL.into()),
        ),
        Status::Missing => check(
            N,
            Level::Fail,
            "not installed and macFUSE is not usable: proj cannot mount",
            Some(format!(
                "{INSTALL}, or install macFUSE 5.5 or later from https://macfuse.github.io"
            )),
        ),
    }
}

// without --mount a missing macfuse is only informational: a mac that just runs proj host does not need it
#[cfg(target_os = "macos")]
fn macfuse(installed: bool, wanted: bool) -> Check {
    const N: &str = "macFUSE";
    const GET: &str = "install macFUSE 5.5 or later from https://macfuse.github.io";
    if !installed {
        let (level, detail) = if wanted {
            (Level::Fail, "not installed")
        } else {
            (Level::Info, "not installed (only proj join needs it)")
        };
        return check(N, level, detail, Some(GET.into()));
    }
    match macfuse_version() {
        None => check(
            N,
            Level::Warn,
            "installed, but its version could not be read from Contents/Info.plist",
            None,
        ),
        Some(v) => match parse_kernel(&v) {
            Some(n) if n < MACFUSE_MIN => check(
                N,
                Level::Warn,
                format!("{v} is older than {}.{}", MACFUSE_MIN.0, MACFUSE_MIN.1),
                Some("upgrade macFUSE to 5.5 or later from https://macfuse.github.io".into()),
            ),
            Some(_) => check(N, Level::Pass, v, None),
            None => check(N, Level::Warn, format!("unrecognized version {v}"), None),
        },
    }
}

#[cfg(target_os = "macos")]
fn libfuse3() -> Check {
    const N: &str = "libfuse3";
    match crate::sys::macos::fuse3::probe() {
        Ok(()) => check(N, Level::Pass, "loads and provides what proj needs", None),
        Err(e) => check(N, Level::Fail, e.to_string(), None),
    }
}

#[cfg(target_os = "macos")]
fn fskit_module() -> Check {
    const N: &str = "FSKit module";
    match run_timeout("/usr/bin/pluginkit", &["-m", "-i", FSKIT_MODULE_ID], TOOL_TIMEOUT) {
        None => check(N, Level::Info, "cannot query pluginkit", None),
        Some((_, listing)) if pluginkit_enabled(&listing, FSKIT_MODULE_ID) => {
            check(N, Level::Pass, "enabled", None)
        }
        Some(_) => check(
            N,
            Level::Warn,
            "not enabled: proj cannot mount through macFUSE without its FSKit module",
            Some("enable it in System Settings > General > Login Items & Extensions > File System Extensions".into()),
        ),
    }
}

#[cfg(target_os = "macos")]
fn macos_version() -> Check {
    const N: &str = "macOS";
    let darwin = run_timeout("/usr/sbin/sysctl", &["-n", "kern.osrelease"], TOOL_TIMEOUT)
        .filter(|(ok, _)| *ok)
        .and_then(|(_, s)| parse_kernel(&s));
    match darwin {
        None => check(N, Level::Info, "cannot read kern.osrelease", None),
        Some(v) if v < FSKIT_DARWIN_MIN => check(
            N,
            Level::Warn,
            format!(
                "Darwin {}.{}: mounting needs FSKit, which needs macOS 15.4 or later",
                v.0, v.1
            ),
            Some("upgrade to macOS 15.4 or later".into()),
        ),
        Some(v) if (NATIVE_DARWIN_MIN..NATIVE_DARWIN_GOOD).contains(&v) => check(
            N,
            Level::Warn,
            format!(
                "Darwin {}.{}: a mount can show an old file or name for a moment after the host changed it",
                v.0, v.1
            ),
            Some("upgrade to macOS 27.2 or later to join projects on this Mac".into()),
        ),
        Some(v) => check(N, Level::Pass, format!("Darwin {}.{}", v.0, v.1), None),
    }
}

#[cfg(target_os = "macos")]
fn clonefile(cache: &Path) -> Check {
    const N: &str = "clonefile";
    if let Err(e) = config::ensure_private_dir(cache) {
        return check(N, Level::Warn, format!("cache dir unusable: {e}"), None);
    }
    match crate::sys::volume_of(cache) {
        Ok((ty, _, _)) if ty == "apfs" => check(
            N,
            Level::Pass,
            "the cache volume is apfs: staging copies are clones and cost no space",
            None,
        ),
        Ok((ty, _, _)) => check(
            N,
            Level::Info,
            format!(
                "no clonefile on {ty}: staging files are copied, which costs disk and time for large files"
            ),
            None,
        ),
        Err(e) => check(
            N,
            Level::Warn,
            format!("cannot inspect the cache volume: {e}"),
            None,
        ),
    }
}

fn cache_space(cache: &Path) -> Check {
    const N: &str = "cache space";
    match config::free_bytes(cache) {
        Ok(free) => {
            let cap = config::default_cache_cap(cache)
                .unwrap_or_else(|_| config::cache_cap_for_free(free));
            let detail = format!(
                "{} free under {}, default cache cap {}",
                crate::tui::view::fmt_bytes(free),
                cache.display(),
                crate::tui::view::fmt_bytes(cap)
            );
            if free < CACHE_FREE_WARN {
                check(
                    N,
                    Level::Warn,
                    detail,
                    Some("free some space or pass --cache-size to proj join".into()),
                )
            } else {
                check(N, Level::Pass, detail, None)
            }
        }
        Err(e) => check(
            N,
            Level::Warn,
            format!("cannot measure free space: {e}"),
            None,
        ),
    }
}

#[cfg(target_os = "linux")]
fn reflink(cache: &Path) -> Check {
    use std::io::Write;
    const N: &str = "reflink";
    if let Err(e) = config::ensure_private_dir(cache) {
        return check(N, Level::Warn, format!("cache dir unusable: {e}"), None);
    }
    let pid = std::process::id();
    let a = cache.join(format!(".doctor-{pid}-a"));
    let b = cache.join(format!(".doctor-{pid}-b"));
    let res = (|| -> io::Result<()> {
        let mut fa = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&a)?;
        fa.write_all(&[0x5a; 4096])?;
        fa.sync_all()?;
        let fb = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&b)?;
        Ok(rustix::fs::ioctl_ficlone(&fb, &fa)?)
    })();
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    match res {
        Ok(()) => check(
            N,
            Level::Pass,
            "the cache filesystem supports reflinks: staging copies are free",
            None,
        ),
        Err(e) => check(
            N,
            Level::Info,
            format!(
                "no reflinks ({e}): staging files are copied, which costs disk and time for large files"
            ),
            None,
        ),
    }
}

#[cfg(target_os = "linux")]
fn inotify_watches() -> Check {
    const N: &str = "max_user_watches";
    match read_small(Path::new("/proc/sys/fs/inotify/max_user_watches")).ok().and_then(|s| s.trim().parse::<u64>().ok()) {
        Some(n) if n >= WATCHES_MIN => check(N, Level::Pass, n.to_string(), None),
        Some(n) => check(
            N,
            Level::Warn,
            format!("{n}: a Linux host may run out of directory watches"),
            Some("echo fs.inotify.max_user_watches=1048576 | sudo tee /etc/sysctl.d/90-proj.conf && sudo sysctl --system".into()),
        ),
        None => check(N, Level::Info, "cannot read /proc/sys/fs/inotify/max_user_watches", None),
    }
}

pub fn skew_from_report(report: &str) -> Option<i64> {
    let live = report
        .lines()
        .any(|l| l.starts_with("peer ") && l.split(' ').any(|t| t == "state=live"));
    if !live {
        return None;
    }
    let stats = report.lines().find(|l| l.starts_with("stats "))?;
    stats
        .split(' ')
        .find_map(|t| t.strip_prefix("skew_ms="))
        .and_then(|v| unescape(v).parse().ok())
}

fn clock_skew(dirs: &Dirs) -> Check {
    const N: &str = "clock skew";
    let worst = dirs
        .ctl_sockets()
        .iter()
        .filter_map(|p| ctl::request(p, &CtlReq::Status).ok())
        .filter_map(|r| skew_from_report(&r))
        .max_by_key(|s| s.unsigned_abs());
    match worst {
        None => check(N, Level::Info, "measured while connected; run proj doctor during a session to see it", None),
        Some(ms) if ms.unsigned_abs() >= SKEW_WARN_MS => check(
            N,
            Level::Warn,
            format!("{ms} ms between host and guest: tools that compare mtimes (cargo, make) may rebuild or skip work"),
            Some("enable NTP on both machines (timedatectl set-ntp true, or System Settings > Date & Time)".into()),
        ),
        Some(ms) => check(N, Level::Pass, format!("{ms} ms"), None),
    }
}

fn git() -> Check {
    const N: &str = "git";
    match Command::new("git")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => check(
            N,
            Level::Pass,
            String::from_utf8_lossy(&o.stdout).trim().to_owned(),
            None,
        ),
        _ => check(
            N,
            Level::Warn,
            "not found: on a host, tracked files under ignored paths will not be synced",
            Some("install git on the host".into()),
        ),
    }
}

// none outside a repository
fn git_remotes(cwd: &Path) -> Option<Check> {
    const N: &str = "git remotes";
    let root = cwd
        .ancestors()
        .find(|d| d.join(".git").symlink_metadata().is_ok())?;
    Some(match crate::cloud::push::secret_remote_warning(root) {
        Some(w) => check(
            N,
            Level::Warn,
            w,
            Some(
                "run `git remote set-url NAME URL` without it and keep it in a credential helper"
                    .into(),
            ),
        ),
        None => check(N, Level::Pass, "no password or token in a remote url", None),
    })
}

// the gh cli for github.com and the backend the git view will use; no token is read or shown
fn github() -> Check {
    use crate::git::forge::gh;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let found = gh::detect(std::ffi::OsStr::new("gh"), "github.com", &cwd);
    let env_token = ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
    github_report(&found, env_token)
}

fn github_report(found: &crate::git::forge::gh::Detect, env_token: bool) -> Check {
    use crate::git::forge::gh::Detect;
    const N: &str = "github";
    match found {
        Detect::Ready(v) => check(
            N,
            Level::Pass,
            format!("gh {v}, signed in to github.com; backend: gh"),
            None,
        ),
        Detect::SignedOut(v) if env_token => check(
            N,
            Level::Info,
            format!(
                "gh {v} is not signed in to github.com; backend: api (GH_TOKEN or GITHUB_TOKEN)"
            ),
            Some("gh auth login".into()),
        ),
        Detect::SignedOut(v) => check(
            N,
            Level::Warn,
            format!(
                "gh {v} is not signed in to github.com; pull requests, issues and actions are unavailable"
            ),
            Some("gh auth login".into()),
        ),
        Detect::Missing if env_token => check(
            N,
            Level::Info,
            "gh is not installed; backend: api (GH_TOKEN or GITHUB_TOKEN)",
            Some("install gh from https://cli.github.com".into()),
        ),
        Detect::Missing => check(
            N,
            Level::Info,
            "gh is not installed and no GH_TOKEN or GITHUB_TOKEN is set; GitHub features in the git view are unavailable",
            Some("install gh from https://cli.github.com and run gh auth login".into()),
        ),
    }
}

// guests create symlinks, which windows lets an unelevated user make only in developer mode
#[cfg(windows)]
fn windows_symlinks() -> Check {
    use crate::sys::{fd::AsFd, fs};
    const N: &str = "symlinks";
    let dir = std::env::temp_dir();
    let name = format!(".proj-doctor-link-{}", std::process::id());
    let made = fs::open(
        &dir,
        fs::OFlags::RDONLY | fs::OFlags::DIRECTORY,
        fs::Mode::empty(),
    )
    .map_err(io::Error::from)
    .and_then(|d| {
        let r = fs::symlinkat("target", d.as_fd(), &name);
        let _ = fs::unlinkat(d.as_fd(), &name, fs::AtFlags::empty());
        r.map_err(io::Error::from)
    });
    match made {
        Ok(()) => check(N, Level::Pass, "this account can create symlinks", None),
        Err(e) => check(
            N,
            Level::Warn,
            format!("cannot create symlinks ({e}): a guest's symlinks are refused on this host"),
            Some("turn on Developer Mode in Settings > System > For developers".into()),
        ),
    }
}

// proj join mounts through winfsp's native api, so the library must load
#[cfg(windows)]
fn winfsp() -> Check {
    const N: &str = "winfsp";
    match crate::sys::windows::fsp::version() {
        Ok((major, minor)) => check(
            N,
            Level::Pass,
            format!("winfsp {major}.{minor} is installed"),
            None,
        ),
        Err(e) => check(
            N,
            Level::Fail,
            format!("proj join cannot mount ({e})"),
            Some(
                "install WinFsp from https://winfsp.dev/rel/ (winget install WinFsp.WinFsp)".into(),
            ),
        ),
    }
}

// proj opens paths beneath the project itself, but git and build tools on the host need long paths enabled
#[cfg(windows)]
fn windows_long_paths() -> Check {
    const N: &str = "long paths";
    match crate::sys::windows::registry::local_machine_dword(
        r"SYSTEM\CurrentControlSet\Control\FileSystem",
        "LongPathsEnabled",
    ) {
        Some(1) => check(N, Level::Pass, "enabled", None),
        _ => check(
            N,
            Level::Info,
            "off: tools on this machine may fail on paths longer than 260 characters",
            Some(r#"reg add HKLM\SYSTEM\CurrentControlSet\Control\FileSystem /v LongPathsEnabled /t REG_DWORD /d 1 /f"#.into()),
        ),
    }
}

// the key the server holds for this machine as the host of a relay project, against this machine's identity: a
// login from before the identity changed still loads, and only the next host or join finds the mismatch
fn account_key(dirs: &Dirs) -> Option<Check> {
    use crate::cloud::{Account, api::ApiError};
    const N: &str = "account key";
    let acct = match Account::load(dirs) {
        Ok(Some(a)) => a,
        Ok(None) => return None,
        Err(e) => return Some(check(N, Level::Warn, e.to_string(), None)),
    };
    let own = crate::crypto::trust::Identity::load(dirs.trust_dir())
        .ok()?
        .public;
    let api = acct.api();
    let skipped = |e: ApiError| check(N, Level::Info, format!("skipped: {e}"), None);
    let projects = match api.projects() {
        Ok(p) => p,
        Err(e) => return Some(skipped(e)),
    };
    let mut registered = Vec::new();
    for p in projects
        .iter()
        .filter(|p| p.mode == "relay" && p.role == "owner")
    {
        match api.connect(&p.id) {
            Ok(info) if info.host_machine.as_deref() == Some(acct.machine_id.as_str()) => {
                registered.push((p.name.clone(), info.host_key));
            }
            Ok(_) => {}
            Err(e) => return Some(skipped(e)),
        }
    }
    Some(registered_key_check(&own, &registered))
}

fn registered_key_check(
    own: &crate::crypto::trust::PublicKeys,
    registered: &[(String, String)],
) -> Check {
    use crate::crypto::trust::PublicKeys;
    const N: &str = "account key";
    if registered.is_empty() {
        return check(
            N,
            Level::Info,
            "the server holds no host key for this machine, so there is nothing to compare",
            None,
        );
    }
    let stale: Vec<&str> = registered
        .iter()
        .filter(|(_, key)| PublicKeys::from_export(key).as_ref() != Some(own))
        .map(|(name, _)| name.as_str())
        .collect();
    if stale.is_empty() {
        return check(
            N,
            Level::Pass,
            "the server's key for this machine matches its identity",
            None,
        );
    }
    check(
        N,
        Level::Warn,
        format!(
            "the server holds another key for this machine as host of {}: the login predates this identity",
            stale.join(", ")
        ),
        Some("run `proj login` again".into()),
    )
}

fn trust_files(dir: &Path) -> Check {
    const N: &str = "trust files";
    #[cfg(unix)]
    let fix = Some(format!(
        "chmod 700 '{0}' && chmod 600 '{0}/{IDENTITY_FILE}' '{0}/{PEERS_FILE}' '{0}/{APPROVED_FILE}' '{0}/{DENIED_FILE}' '{0}/{LOCK_FILE}' '{0}/{EPOCHS_FILE}'",
        dir.display()
    ));
    #[cfg(windows)]
    let fix = Some(format!(
        "icacls \"{}\" /inheritance:r /grant:r \"%USERNAME%:(OI)(CI)F\" /grant:r \"SYSTEM:(OI)(CI)F\" /T",
        dir.display()
    ));
    match config::check_private_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return check(
                N,
                Level::Info,
                "no identity yet; one is created on first use",
                None,
            );
        }
        Err(e) => return check(N, Level::Fail, e.to_string(), fix),
        Ok(()) => {}
    }
    // the relay approvals decide who attaches as much as the identity does; the lock serialises their writers and
    // the epoch marks keep a rolled-back server from handing out an older shared key
    for f in [
        IDENTITY_FILE,
        PEERS_FILE,
        APPROVED_FILE,
        DENIED_FILE,
        LOCK_FILE,
        EPOCHS_FILE,
    ] {
        match config::open_private(&dir.join(f)) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return check(N, Level::Fail, e.to_string(), fix),
        }
    }
    check(
        N,
        Level::Pass,
        format!("{} is private", dir.display()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_trust_check_covers_the_relay_approvals_and_denies() {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!(
            "proj-doctor-trust-{}",
            crate::crypto::trust::hex(&r)
        ));
        crate::sys::private::create_new_dir(&d).unwrap();
        assert_eq!(trust_files(&d).level, Level::Pass);
        for f in [APPROVED_FILE, DENIED_FILE] {
            let p = d.join(f);
            std::fs::write(&p, b"").unwrap();
            crate::sys::chmod(&p, 0o644).unwrap();
            let c = trust_files(&d);
            assert_eq!(c.level, Level::Fail, "{f}");
            assert!(c.fix.as_deref().is_some_and(|x| x.contains(f)), "{f}");
            crate::sys::chmod(&p, 0o600).unwrap();
            assert_eq!(trust_files(&d).level, Level::Pass, "{f}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_trust_check_covers_the_approvals_lock_and_the_shared_epoch_marks() {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!(
            "proj-doctor-lock-{}",
            crate::crypto::trust::hex(&r)
        ));
        crate::sys::private::create_new_dir(&d).unwrap();
        struct Gone(PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _gone = Gone(d.clone());
        for f in [LOCK_FILE, EPOCHS_FILE] {
            let p = d.join(f);
            std::fs::write(&p, b"").unwrap();
            crate::sys::chmod(&p, 0o600).unwrap();
            assert_eq!(trust_files(&d).level, Level::Pass, "{f}");
            for loose in [0o644, 0o640, 0o604] {
                crate::sys::chmod(&p, loose).unwrap();
                let c = trust_files(&d);
                assert_eq!(c.level, Level::Fail, "{f} at {loose:o}");
                assert!(c.fix.as_deref().is_some_and(|x| x.contains(f)), "{f}");
            }
            std::fs::remove_file(&p).unwrap();
            std::fs::create_dir(&p).unwrap();
            assert_eq!(trust_files(&d).level, Level::Fail, "{f} as a directory");
            std::fs::remove_dir(&p).unwrap();
            std::os::unix::fs::symlink(d.join("elsewhere"), &p).unwrap();
            std::fs::write(d.join("elsewhere"), b"").unwrap();
            crate::sys::chmod(d.join("elsewhere"), 0o600).unwrap();
            assert_eq!(trust_files(&d).level, Level::Fail, "{f} as a link");
            std::fs::remove_file(&p).unwrap();
            std::fs::remove_file(d.join("elsewhere")).unwrap();
            assert_eq!(trust_files(&d).level, Level::Pass, "{f} absent");
        }
    }

    #[test]
    fn the_github_check_names_the_backend_and_never_a_token() {
        use crate::git::forge::gh::Detect;
        let c = github_report(&Detect::Ready("2.40.1".into()), false);
        assert_eq!((c.name, c.level), ("github", Level::Pass));
        assert!(
            c.detail.contains("gh 2.40.1") && c.detail.contains("backend: gh"),
            "{}",
            c.detail
        );
        let c = github_report(&Detect::SignedOut("2.40.1".into()), true);
        assert!(
            c.level == Level::Info && c.detail.contains("backend: api"),
            "{}",
            c.detail
        );
        assert_eq!(
            github_report(&Detect::SignedOut("2.40.1".into()), false).level,
            Level::Warn
        );
        assert_eq!(github_report(&Detect::Missing, true).level, Level::Info);
        let c = github_report(&Detect::Missing, false);
        assert!(c.detail.contains("not installed") && c.fix.is_some());
        assert!(
            !github_report(&Detect::Missing, true)
                .detail
                .contains("ghp_")
        );
    }

    #[test]
    fn a_remote_url_with_a_token_is_a_warning_from_anywhere_in_the_repository() {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!(
            "proj-doctor-remotes-{}",
            crate::crypto::trust::hex(&r)
        ));
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(
            d.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://x-access-token:s3cret@github.com/o/r.git\n",
        )
        .unwrap();
        let c = git_remotes(&d.join("src")).unwrap();
        assert_eq!((c.name, c.level), ("git remotes", Level::Warn));
        assert!(c.detail.contains("origin") && !c.detail.contains("s3cret"));
        assert!(c.fix.is_some());
        fs::write(d.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        assert_eq!(git_remotes(&d).unwrap().level, Level::Pass);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn parses_kernel_and_caps() {
        assert_eq!(parse_kernel("6.8.0-45-generic\n"), Some((6, 8)));
        assert_eq!(
            parse_kernel("5.15.167.4-microsoft-standard-WSL2"),
            Some((5, 15))
        );
        assert_eq!(parse_kernel("garbage"), None);
        assert_eq!(
            parse_cap_eff("Name:\tx\nCapEff:\t000001ffffffffff\n"),
            Some(0x1ff_ffff_ffff)
        );
        assert_eq!(parse_cap_eff("CapEff:\tzz\n"), None);
    }

    #[test]
    fn finds_proj_mounts_and_unescapes_paths() {
        let info = "36 35 0:31 / /home/u/my\\040proj rw,nosuid - fuse.proj proj rw,user_id=1000\n\
                    37 35 0:32 / /mnt/other rw - fuse.sshfs host:/ rw\n\
                    38 35 0:33 / /mnt/c rw - fuse proj rw\n";
        assert_eq!(
            proj_mounts(info),
            vec![PathBuf::from("/home/u/my proj"), PathBuf::from("/mnt/c")]
        );
        assert_eq!(unescape_mountinfo("a\\134b\\9"), "a\\b\\9");
    }

    #[test]
    fn reads_the_macfuse_version_from_a_plist() {
        let plist = "<plist version=\"1.0\"><dict>\n\
            \t<key>CFBundleVersion</key>\n\t<string>5500</string>\n\
            \t<key>CFBundleShortVersionString</key>\n\t<string> 5.5.1 </string>\n\
            </dict></plist>";
        assert_eq!(
            plist_string(plist, "CFBundleShortVersionString").as_deref(),
            Some("5.5.1")
        );
        assert_eq!(
            plist_string(plist, "CFBundleVersion").as_deref(),
            Some("5500")
        );
        assert_eq!(plist_string(plist, "Missing"), None);
        assert_eq!(plist_string("<key>K</key><true/>", "K"), None);
        assert_eq!(plist_string("<key>K</key><string>open", "K"), None);
        assert_eq!(parse_kernel("5.5.1"), Some((5, 5)));
        assert!(parse_kernel("5.4.2") < Some((5, 5)));
    }

    #[test]
    fn pluginkit_marks_enabled_extensions_with_a_plus() {
        let id = "io.macfuse.app.fsmodule.macfuse";
        assert!(pluginkit_enabled(&format!("+    {id}(5.5.0)\n"), id));
        assert!(pluginkit_enabled(
            &format!("-    other(1)\n+    {id}(5.5.0)\n"),
            id
        ));
        assert!(!pluginkit_enabled(&format!("-    {id}(5.5.0)\n"), id));
        assert!(!pluginkit_enabled(&format!("     {id}(5.5.0)\n"), id));
        assert!(!pluginkit_enabled("+    com.example.other(1)\n", id));
        assert!(!pluginkit_enabled("", id));
    }

    #[test]
    fn finds_proj_mounts_in_bsd_mount_output() {
        let out = "/dev/disk3s1 on / (apfs, sealed, local, journaled)\n\
                   proj on /Users/u/my proj (macfuse, nodev, nosuid, mounted by u)\n\
                   proj@macfuse0 on /Volumes/c (macfuse, nodev)\n\
                   sshfs on /Volumes/s (macfuse, nodev)\n";
        assert_eq!(
            proj_mounts_bsd(out),
            vec![
                PathBuf::from("/Users/u/my proj"),
                PathBuf::from("/Volumes/c")
            ]
        );
    }

    #[test]
    fn the_native_module_mount_is_a_proj_mount() {
        let out = "proj://mach/H2X57PJPJ6.app.coretools.proj.mabc?v=p on /Users/u/work (proj, nodev)\n\
                   other://mach/x on /Volumes/o (proj, nodev)\n";
        assert_eq!(proj_mounts_bsd(out), vec![PathBuf::from("/Users/u/work")]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_proj_module_check_reports_each_state() {
        use crate::sys::macos::fskit::Status;
        let c = proj_module(Status::Enabled, false, true);
        assert_eq!((c.name, c.level), ("proj FSKit module", Level::Pass));
        let c = proj_module(Status::Disabled, true, true);
        assert_eq!(c.level, Level::Warn);
        assert!(c.fix.unwrap().contains("File System Extensions"));
        assert!(c.detail.contains("cannot mount until it is enabled"));
        assert!(
            proj_module(Status::Disabled, false, false)
                .detail
                .contains("cannot mount")
        );
        let c = proj_module(Status::Missing, true, true);
        assert_eq!(c.level, Level::Info);
        assert!(c.fix.unwrap().contains("scripts/macos-app.sh --install"));
        assert_eq!(
            proj_module(Status::Missing, false, false).level,
            Level::Info
        );
        let c = proj_module(Status::Missing, false, true);
        assert_eq!(c.level, Level::Fail);
        assert!(c.fix.unwrap().contains("scripts/macos-app.sh --install"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macfuse_is_one_info_line_once_the_module_is_enabled() {
        assert_eq!(macfuse(false, true).level, Level::Fail);
        let c = macfuse_not_needed(false);
        assert_eq!((c.name, c.level), ("macFUSE", Level::Info));
        assert_eq!(c.detail, "not needed: proj's own FSKit module is enabled");
        assert!(c.fix.is_none() && c.run.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_disabled_module_opens_its_app_and_an_unfound_app_opens_settings() {
        let app = Path::new("/Users/u/Applications/Proj.app");
        assert_eq!(
            open_module_argv(Some(app)),
            ["/usr/bin/open", "/Users/u/Applications/Proj.app"]
        );
        assert_eq!(
            open_module_argv(None),
            ["/usr/bin/open", "-b", "com.apple.systempreferences"]
        );
        use crate::sys::macos::fskit::Status;
        assert!(proj_module(Status::Enabled, false, true).run.is_none());
        assert!(proj_module(Status::Missing, false, true).run.is_none());
        let c = proj_module(Status::Disabled, true, true);
        assert_eq!(c.run.unwrap()[0], "/usr/bin/open");
    }

    fn skill(state: crate::skills::State) -> crate::skills::Status {
        crate::skills::Status {
            label: "Claude Code",
            path: PathBuf::from("/h/.claude/skills/proj"),
            state,
            via: None,
        }
    }

    #[test]
    fn a_missing_or_outdated_skill_is_information_with_a_runnable_install() {
        use crate::skills::State;
        let install = ["proj", "skills", "install"];
        for state in [State::Missing, State::Outdated] {
            let c = skills_report(&[skill(state)]);
            assert_eq!((c.name, c.level), ("agent skill", Level::Info));
            assert_eq!(c.fix.as_deref(), Some("proj skills install"));
            assert_eq!(c.run.as_deref(), Some(&install.map(str::to_owned)[..]));
        }
        let c = skills_report(&[skill(State::Current)]);
        assert_eq!(c.level, Level::Pass);
        assert!(c.fix.is_none() && c.run.is_none());
    }

    #[test]
    fn a_lone_ds_store_is_not_a_reason_to_refuse_a_mount_point() {
        let names = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(only_finder_litter(&names(&[".DS_Store"])));
        assert!(!only_finder_litter(&names(&[])));
        assert!(!only_finder_litter(&names(&["notes.txt"])));
        assert!(!only_finder_litter(&names(&[".DS_Store", "notes.txt"])));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mount_point_with_only_a_ds_store_is_usable_and_cleared() {
        let dir = std::env::temp_dir().join(format!("proj-doctor-ds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FINDER_LITTER), b"x").unwrap();
        assert!(mount_point_problem(&dir).is_none());
        remove_finder_litter(&dir);
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        fs::write(dir.join(FINDER_LITTER), b"x").unwrap();
        fs::write(dir.join("keep"), b"x").unwrap();
        assert!(mount_point_problem(&dir).is_some());
        remove_finder_litter(&dir);
        assert!(dir.join(FINDER_LITTER).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skew_needs_a_live_peer() {
        let r = "session role=guest\npeer id=1 state=live\nstats files=1 skew_ms=-1500\n";
        assert_eq!(skew_from_report(r), Some(-1500));
        assert_eq!(
            skew_from_report("peer id=1 state=disconnected\nstats skew_ms=9\n"),
            None
        );
    }

    #[test]
    fn the_build_cache_check_is_info_and_opt_in_by_default() {
        use crate::cloud::buildcache::{Defaults, PROJ_FILE};
        let dir = std::env::temp_dir().join(format!("proj-doctor-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("go.mod"), "").unwrap();
        let c = build_cache_at(&dir, &Defaults::default());
        assert_eq!(c.level, Level::Info);
        assert_eq!(
            c.detail,
            "off (opt-in): only the user turns it on, in their own terminal"
        );
        std::fs::write(dir.join(PROJ_FILE), "[cache]\nenabled = false\n").unwrap();
        let c = build_cache_at(&dir, &Defaults::default());
        assert_eq!(
            (c.level, c.detail.as_str()),
            (Level::Info, "disabled by .proj or the config file")
        );
        std::fs::write(dir.join(PROJ_FILE), "[cache]\nenabled = true\ntools = []\n").unwrap();
        let c = build_cache_at(&dir, &Defaults::default());
        assert_eq!(c.detail, "no cacheable build tools detected here");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_frust_check_reports_availability_and_preference() {
        let c = frust_check(true, true);
        assert_eq!(
            (c.level, c.detail.as_str()),
            (Level::Pass, "fcargo and fclippy on PATH (prefer_frust on)")
        );
        assert!(
            frust_check(true, false)
                .detail
                .ends_with("(prefer_frust off)")
        );
        let c = frust_check(false, true);
        assert_eq!(
            (c.level, c.detail.as_str()),
            (Level::Info, "not installed: proj uses cargo")
        );
    }

    fn base(path: &str, rows: &[(Option<&str>, bool, bool)]) -> hub::Info {
        hub::Info {
            path: PathBuf::from(path),
            projects: rows
                .iter()
                .map(|(name, mounted, primary)| hub::Row {
                    name: name.map(str::to_owned),
                    mount: None,
                    mounted: *mounted,
                    primary: *primary,
                })
                .collect(),
        }
    }

    #[test]
    fn no_running_base_is_information() {
        let c = base_mounts(&[]);
        assert_eq!(c.name, "base mounts");
        assert_eq!(c.level, Level::Info);
        assert!(c.detail.contains("none"), "{}", c.detail);
    }

    #[test]
    fn a_base_lists_every_attached_project_with_its_state() {
        let b = base(
            r"C:\work\base",
            &[
                (Some("site"), true, true),
                (Some("docs"), true, false),
                (Some("api"), false, false),
                (None, false, false),
            ],
        );
        let c = base_mounts(&[b, base("X:", &[(Some("solo"), true, true)])]);
        assert_eq!(c.level, Level::Pass);
        assert!(
            c.detail.contains(r"C:\work\base: 4 projects"),
            "{}",
            c.detail
        );
        assert!(c.detail.contains("site (owner)"), "{}", c.detail);
        assert!(c.detail.contains("docs,"), "{}", c.detail);
        assert!(c.detail.contains("api (not mounted yet)"), "{}", c.detail);
        assert!(
            c.detail.contains("(connecting) (not mounted yet)"),
            "{}",
            c.detail
        );
        assert!(
            c.detail.contains("X:: 1 project [solo (owner)]"),
            "{}",
            c.detail
        );
        assert!(c.detail.contains("unmounts the base"), "{}", c.detail);
        assert_eq!(group(c.name), "Mounting");
    }

    #[test]
    fn a_checked_mount_point_that_is_a_running_base_is_not_called_full() {
        let bases = [base(r"C:\Work\Base", &[(Some("site"), true, true)])];
        let c = mount_point(Some(Path::new(r"c:\work\base\")), &bases);
        assert_eq!(c.level, Level::Pass);
        assert!(c.detail.contains("1 project attached"), "{}", c.detail);
        let dir = std::env::temp_dir().join(format!("proj-doctor-mp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file"), b"x").unwrap();
        let c = mount_point(Some(&dir), &bases);
        assert_eq!(c.level, Level::Fail, "{}", c.detail);
        assert!(c.detail.contains("not empty"), "{}", c.detail);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_check_belongs_to_a_named_group() {
        for n in [
            "/dev/fuse",
            "fusermount3",
            "kernel",
            "CAP_SYS_ADMIN",
            "fuse.conf",
            "macFUSE",
            "libfuse3",
            "FSKit module",
            "proj FSKit module",
            "macOS",
            "macOS backend",
            "mount point",
            "stale mounts",
            "base mounts",
            "cache space",
            "reflink",
            "clonefile",
            "max_user_watches",
            "project volume",
            "git",
            "git remotes",
            "github",
            "build cache",
            "agent skill",
            "frust",
            "clock skew",
            "trust files",
            "config file",
            "server",
        ] {
            assert_ne!(group(n), "Other", "{n}");
            assert!(GROUPS.contains(&group(n)));
        }
    }

    #[test]
    fn json_output_escapes() {
        let c = vec![check("a", Level::Warn, "x\"y", None)];
        assert_eq!(
            render_json(&c),
            "[{\"check\":\"a\",\"level\":\"warn\",\"detail\":\"x\\\"y\",\"fix\":null,\"run\":null}]"
        );
    }

    #[test]
    fn json_output_lists_a_runnable_fix_as_an_argv_array() {
        let c = vec![
            check("a", Level::Info, "d", Some("proj skills install".into()))
                .runnable(&["proj", "skills", "install"]),
        ];
        assert_eq!(
            render_json(&c),
            "[{\"check\":\"a\",\"level\":\"info\",\"detail\":\"d\",\"fix\":\"proj skills install\",\"run\":[\"proj\",\"skills\",\"install\"]}]"
        );
    }

    #[test]
    fn a_login_from_before_the_identity_changed_is_told_to_log_in_again() {
        use crate::crypto::trust::{Identity, PublicKeys};
        let dir = std::env::temp_dir().join(format!("proj-doctor-acct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::sys::private::create_new_dir(&dir).unwrap();
        let own = Identity::load_or_create(&dir).unwrap().public;
        let other = {
            let sub = dir.join("other");
            crate::sys::private::create_new_dir(&sub).unwrap();
            Identity::load_or_create(&sub).unwrap().public
        };
        assert_ne!(own, other);
        let export = |k: &PublicKeys| k.export();
        let c = registered_key_check(&own, &[("orbit".into(), export(&own))]);
        assert_eq!(c.level, Level::Pass);
        let c = registered_key_check(
            &own,
            &[
                ("orbit".into(), export(&own)),
                ("moon".into(), export(&other)),
                ("junk".into(), "not a key".into()),
            ],
        );
        assert_eq!(c.level, Level::Warn);
        assert!(c.detail.contains("moon, junk") && !c.detail.contains("orbit"));
        assert_eq!(c.fix.as_deref(), Some("run `proj login` again"));
        let c = registered_key_check(&own, &[]);
        assert_eq!(c.level, Level::Info);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
