// https releases only, the manifest signature checked against the keys built in, the archive against the manifest and its listing before install

use crate::cli::{Coded, EXIT_ENV, EXIT_FAIL, EXIT_OK, EXIT_UPDATE_AVAILABLE, EXIT_USAGE};
use crate::crypto::trust::hex;
use crate::release_sig;
use crate::sys;
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    env,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const RELEASES: &str = "https://github.com/CoreTools-Org/proj/releases";
const TAG_PREFIX: &str = "https://github.com/CoreTools-Org/proj/releases/tag/";
const INSTALL_URL: &str = "https://proj.sh";
// the three entries every release archive has, in byte order
#[cfg(unix)]
const BIN: &str = "proj";
#[cfg(windows)]
const BIN: &str = "proj.exe";
#[cfg(unix)]
const ARCHIVE_ENTRIES: [&str; 3] = ["LICENSE", "README.md", BIN];
#[cfg(windows)]
const ARCHIVE_ENTRIES: [&str; 3] = ["LICENSE", "README.md", BIN];
// the binary a replaced windows executable is renamed to until the next update can delete it
const ASIDE_PREFIX: &str = ".proj-old-";
const APP_ZIP: &str = "Proj-macos.zip";
const APP_DIR_NAME: &str = "Proj.app";
const APP_TEAM: &str = "H2X57PJPJ6";
const APP_ID: &str = "app.coretools.proj";
const PLISTBUDDY: &str = "/usr/libexec/PlistBuddy";
// the first Darwin major whose macOS ships the native app's minimum system version
const APP_MIN_DARWIN: u32 = 27;
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
const PLUGINKIT: &str = "/usr/bin/pluginkit";
const CODESIGN: &str = "/usr/bin/codesign";
const DITTO: &str = "/usr/bin/ditto";
const SMALL_TIMEOUT: Duration = Duration::from_secs(60);
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(300);
const TAR_TIMEOUT: Duration = Duration::from_secs(120);
const DITTO_TIMEOUT: Duration = Duration::from_secs(300);
const CODESIGN_TIMEOUT: Duration = Duration::from_secs(120);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(30);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const OUT_CAP: u64 = 1 << 20;
const ERR_CAP: u64 = 4096;
const MANIFEST: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";
const MANIFEST_CAP: u64 = 64 * 1024;
const SIGNATURE_CAP: u64 = 16 * 1024;

pub struct Opts {
    pub check: bool,
    pub version: Option<String>,
    pub json: bool,
}

// what proj update replaces: the whole native app or the bare binary
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    App,
    Cli,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::App => "app",
            Kind::Cli => "cli",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub kind: Kind,
    // the .app directory for an app, the binary for a cli
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreIdent>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum PreIdent {
    Num(u64),
    Alpha(String),
}

impl Ord for Version {
    fn cmp(&self, o: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(o.major, o.minor, o.patch))
            .then_with(|| match (self.pre.is_empty(), o.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&o.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub text: String,
    pub version: Version,
}

fn fail(code: u8, msg: impl Into<String>) -> Coded {
    Coded {
        code,
        msg: msg.into(),
        tag: None,
    }
}

fn number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn pre_ident(s: &str) -> Option<PreIdent> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return None;
    }
    if s.bytes().all(|c| c.is_ascii_digit()) {
        return Some(PreIdent::Num(s.parse().ok()?));
    }
    Some(PreIdent::Alpha(s.to_owned()))
}

// MAJOR.MINOR.PATCH with an optional -prerelease and +build; the build part never affects ordering
pub fn parse_version(s: &str) -> Option<Version> {
    let (rest, build) = match s.split_once('+') {
        Some((r, b)) => (r, Some(b)),
        None => (s, None),
    };
    if let Some(b) = build {
        let ok = b
            .split('.')
            .all(|i| !i.is_empty() && i.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
        if !ok {
            return None;
        }
    }
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let mut parts = core.split('.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = number(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre {
        None => Vec::new(),
        Some(p) => p.split('.').map(pre_ident).collect::<Option<Vec<_>>>()?,
    };
    Some(Version {
        major,
        minor,
        patch,
        pre,
    })
}

pub fn strip_v(s: &str) -> &str {
    s.strip_prefix('v').unwrap_or(s)
}

// the same charset install.sh accepts for PROJ_VERSION, plus a version that parses
pub fn parse_release(input: &str) -> Result<Release, String> {
    let ok = !input.is_empty()
        && input
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'+' | b'-'));
    if !ok {
        return Err(format!(
            "invalid version '{input}': only letters, digits, '.', '+' and '-' are allowed"
        ));
    }
    let text = strip_v(input);
    let version = parse_version(text)
        .ok_or_else(|| format!("invalid version '{input}': expected MAJOR.MINOR.PATCH"))?;
    Ok(Release {
        tag: format!("v{text}"),
        text: text.to_owned(),
        version,
    })
}

// the release a github redirect to .../releases/tag/<tag> names
pub fn release_from_url(url: &str) -> Option<Release> {
    let url = url.trim();
    let head = url.get(..TAG_PREFIX.len())?;
    if !head.eq_ignore_ascii_case(TAG_PREFIX) {
        return None;
    }
    parse_release(&url[TAG_PREFIX.len()..]).ok()
}

// the release target install.sh picks: static musl on Linux, native arch under rosetta
pub fn release_target(os: &str, arch: &str, translated: bool) -> Result<String, String> {
    let os = match os {
        "macos" => "apple-darwin",
        "linux" => "unknown-linux-musl",
        "windows" => "pc-windows-msvc",
        o => {
            return Err(format!(
                "unsupported OS {o}; proj runs on macOS, Linux and Windows"
            ));
        }
    };
    let arch = match arch {
        "aarch64" | "arm64" => "aarch64",
        "x86_64" | "amd64" => "x86_64",
        a => return Err(format!("unsupported architecture {a}")),
    };
    let arch = if os == "apple-darwin" && arch == "x86_64" && translated {
        "aarch64"
    } else {
        arch
    };
    Ok(format!("{arch}-{os}"))
}

// windows releases are zips, which the tar windows ships reads as well
pub fn archive_name(target: &str) -> String {
    if target.ends_with("-windows-msvc") {
        format!("proj-{target}.zip")
    } else {
        format!("proj-{target}.tar.gz")
    }
}

// the app zip is universal, so it has no target in its name
pub fn asset_name(kind: Kind, target: &str) -> String {
    match kind {
        Kind::App => APP_ZIP.to_owned(),
        Kind::Cli => archive_name(target),
    }
}

// the .app directory when exe (already canonical) is <name>.app/Contents/Helpers/proj
pub fn host_app(exe: &Path) -> Option<PathBuf> {
    let helpers = exe.parent()?;
    let contents = helpers.parent()?;
    let app = contents.parent()?;
    let hosted = exe.file_name()? == "proj"
        && helpers.file_name()? == "Helpers"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app";
    hosted.then(|| app.to_path_buf())
}

// Proj.app is the only bundle whose helper may be replaced as an app; a bare binary inside any other
// bundle is not ours to replace
pub fn install_of_with(
    exe: &Path,
    identifier: &dyn Fn(&Path) -> Option<String>,
) -> Result<Install, String> {
    if let Some(path) = host_app(exe)
        && identifier(&path).as_deref() == Some(APP_ID)
    {
        return Ok(Install {
            kind: Kind::App,
            path,
        });
    }
    if let Some(bundle) = exe
        .ancestors()
        .skip(1)
        .find(|a| a.extension().is_some_and(|e| e == "app"))
    {
        return Err(format!(
            "this proj lives inside {}, which is not {APP_DIR_NAME}; update it with that app or install proj on its own",
            bundle.display()
        ));
    }
    Ok(Install {
        kind: Kind::Cli,
        path: exe.to_path_buf(),
    })
}

pub fn install_of(exe: &Path) -> Result<Install, String> {
    install_of_with(exe, &bundle_identifier)
}

// the CFBundleIdentifier line of `PlistBuddy -c "Print :CFBundleIdentifier"` output
pub fn parse_bundle_identifier(output: &str) -> Option<String> {
    let id = output.trim();
    let ok = !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'));
    ok.then(|| id.to_owned())
}

fn bundle_identifier(app: &Path) -> Option<String> {
    let run = run_bounded(
        Command::new(PLISTBUDDY)
            .args(["-c", "Print :CFBundleIdentifier"])
            .arg(app.join("Contents/Info.plist")),
        VERIFY_TIMEOUT,
        ERR_CAP,
    )
    .ok()
    .filter(|r| r.ok)?;
    parse_bundle_identifier(&String::from_utf8_lossy(&run.stdout))
}

// the requirement that ties a bundle to an Apple-issued Developer ID of our team
pub fn app_requirement() -> String {
    format!(
        "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"{APP_TEAM}\""
    )
}

// the leading number of a Darwin release such as 27.2.0
pub fn darwin_major(release: &str) -> Option<u32> {
    number(release.trim().split('.').next()?)?.try_into().ok()
}

pub fn app_available(os: &str, darwin_release: &str) -> bool {
    os == "macos" && darwin_major(darwin_release).is_some_and(|m| m >= APP_MIN_DARWIN)
}

fn app_hint_for(inst: &Install, os: &str, darwin_release: &str) -> Option<&'static str> {
    (inst.kind == Kind::Cli && app_available(os, darwin_release))
        .then_some("the native Proj app is available on this Mac; install it with: curl -fsSL https://proj.sh | sh")
}

// shown by update --check on a bare cli where the app could be installed
pub fn app_hint() -> Option<&'static str> {
    let (_, inst) = running().ok()?;
    app_hint_for(&inst, env::consts::OS, &darwin_release()?)
}

fn darwin_release() -> Option<String> {
    let run = run_bounded(
        Command::new("/usr/bin/uname").arg("-r"),
        PROBE_TIMEOUT,
        ERR_CAP,
    )
    .ok()
    .filter(|r| r.ok)?;
    Some(String::from_utf8_lossy(&run.stdout).trim().to_owned())
}

// the TeamIdentifier line of `codesign -dv` output
pub fn team_identifier(output: &str) -> Option<&str> {
    output
        .lines()
        .find_map(|l| l.strip_prefix("TeamIdentifier="))
        .map(str::trim)
}

pub fn check_team(output: &str) -> Result<(), String> {
    match team_identifier(output) {
        Some(APP_TEAM) => Ok(()),
        Some(other) => Err(format!(
            "the app is signed by team '{other}', expected {APP_TEAM}"
        )),
        None => Err("the app carries no team identifier".to_owned()),
    }
}

pub fn check_identifier(found: Option<&str>) -> Result<(), String> {
    match found {
        Some(APP_ID) => Ok(()),
        Some(other) => Err(format!(
            "the app's bundle identifier is '{other}', expected {APP_ID}"
        )),
        None => Err("cannot read the app's bundle identifier".to_owned()),
    }
}

pub fn app_helper(app: &Path) -> PathBuf {
    app.join("Contents/Helpers/proj")
}

pub fn appex_path(app: &Path) -> PathBuf {
    app.join("Contents/Extensions/ProjFS.appex")
}

pub fn check_json(current: &str, latest: &str, available: bool, inst: &Install) -> String {
    serde_json::json!({
        "current": current,
        "latest": latest,
        "available": available,
        "target": inst.kind.word(),
        "path": inst.path.to_string_lossy(),
    })
    .to_string()
}

pub fn updated_json(updated: bool, from: &str, to: &str, inst: &Install) -> String {
    serde_json::json!({
        "updated": updated,
        "from": from,
        "to": to,
        "target": inst.kind.word(),
        "path": inst.path.to_string_lossy(),
    })
    .to_string()
}

// the first line of a .sha256 file: a lowercase sha-256 hex digest, optionally followed by the archive name
pub fn parse_checksum(text: &str, archive: &str) -> Result<String, String> {
    let malformed = || "malformed checksum file".to_owned();
    let mut fields = text.lines().next().unwrap_or("").split_whitespace();
    let digest = fields.next().ok_or_else(malformed)?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(malformed());
    }
    if let Some(name) = fields.next() {
        let name = name.strip_prefix('*').unwrap_or(name);
        if name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(format!("checksum file names a path ('{name}')"));
        }
        if name != archive {
            return Err(format!("checksum file is for '{name}', not '{archive}'"));
        }
    }
    if fields.next().is_some() {
        return Err(malformed());
    }
    Ok(digest.to_owned())
}

// install.sh's check: exactly LICENSE, README.md and proj, an optional leading ./ ignored
pub fn check_listing(listing: &str) -> Result<(), String> {
    let mut names: Vec<&str> = listing
        .lines()
        .map(|l| l.strip_prefix("./").unwrap_or(l))
        .collect();
    names.sort_unstable();
    if names == ARCHIVE_ENTRIES {
        Ok(())
    } else {
        Err(format!("unexpected archive contents: {}", names.join(" ")))
    }
}

// what tar left in the extraction directory: the same three names, proj a regular file
pub fn check_extracted(dir: &Path) -> Result<(), String> {
    let mut names = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| format!("cannot read the extracted files: {e}"))? {
        let e = e.map_err(|e| format!("cannot read the extracted files: {e}"))?;
        names.push(e.file_name().to_string_lossy().into_owned());
    }
    names.sort_unstable();
    if names != ARCHIVE_ENTRIES {
        return Err(format!("unexpected extracted files: {}", names.join(" ")));
    }
    match fs::symlink_metadata(dir.join(BIN)) {
        Ok(m) if m.file_type().is_file() => Ok(()),
        _ => Err("archive proj is not a regular file".to_owned()),
    }
}

// what ditto left in the extraction directory: one real Proj.app directory holding a regular helper binary
pub fn check_extracted_app(dir: &Path) -> Result<(), String> {
    let mut names = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| format!("cannot read the extracted files: {e}"))? {
        let e = e.map_err(|e| format!("cannot read the extracted files: {e}"))?;
        names.push(e.file_name().to_string_lossy().into_owned());
    }
    if names != [APP_DIR_NAME] {
        names.sort_unstable();
        return Err(format!("unexpected extracted files: {}", names.join(" ")));
    }
    let app = dir.join(APP_DIR_NAME);
    match fs::symlink_metadata(&app) {
        Ok(m) if m.file_type().is_dir() => {}
        _ => return Err(format!("archive {APP_DIR_NAME} is not a directory")),
    }
    match fs::symlink_metadata(app_helper(&app)) {
        Ok(m) if m.file_type().is_file() => Ok(()),
        _ => Err("the app's helper proj is not a regular file".to_owned()),
    }
}

pub fn version_output_matches(out: &str, version: &str) -> bool {
    out.split_whitespace().any(|t| t == version)
}

// a package manager's prefix: its files are replaced by that tool, not by proj
pub fn managed_by(path: &Path) -> Option<&'static str> {
    const PREFIXES: [(&str, &str); 8] = [
        ("/opt/homebrew/", "Homebrew"),
        ("/usr/local/Cellar/", "Homebrew"),
        ("/home/linuxbrew/", "Homebrew"),
        ("/nix/store/", "Nix"),
        ("/usr/bin/", "the system package manager"),
        ("/usr/sbin/", "the system package manager"),
        ("/bin/", "the system package manager"),
        ("/sbin/", "the system package manager"),
    ];
    const WINDOWS: [(&str, &str); 3] = [
        (r"\scoop\apps\", "Scoop"),
        (r"\winget\packages\", "WinGet"),
        (r"\chocolatey\", "Chocolatey"),
    ];
    let s = path.to_str()?;
    let lower = s.to_ascii_lowercase();
    PREFIXES
        .iter()
        .find(|(p, _)| s.starts_with(p))
        .or_else(|| WINDOWS.iter().find(|(p, _)| lower.contains(p)))
        .map(|(_, n)| *n)
}

// versioned package directories are never rewritten in place, writable or not
pub fn in_package_store(path: &Path) -> bool {
    path.starts_with("/nix/store") || path.components().any(|c| c.as_os_str() == "Cellar")
}

struct Run {
    ok: bool,
    stdout: Vec<u8>,
    stderr: String,
}

fn drain<R: Read>(mut r: R, cap: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = (&mut r).take(cap).read_to_end(&mut buf);
    let _ = io::copy(&mut r, &mut io::sink());
    buf
}

// runs a tool without a shell or stdin and kills it at the limit; stdout and stderr are capped
fn run_bounded(cmd: &mut Command, limit: Duration, cap: u64) -> io::Result<Run> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = child
        .stdout
        .take()
        .map(|s| thread::spawn(move || drain(s, cap)));
    let err = child
        .stderr
        .take()
        .map(|s| thread::spawn(move || drain(s, ERR_CAP)));
    let end = Instant::now() + limit;
    let status = loop {
        match child.try_wait().unwrap_or(None) {
            Some(st) => break Some(st),
            None if Instant::now() < end => thread::sleep(Duration::from_millis(20)),
            None => break None,
        }
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let stdout = out.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
    match status {
        Some(st) => Ok(Run {
            ok: st.success(),
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }),
        None => Err(io::Error::from(io::ErrorKind::TimedOut)),
    }
}

fn tool_error(tool: &str, e: io::Error) -> Coded {
    match e.kind() {
        io::ErrorKind::NotFound => fail(EXIT_ENV, format!("{tool} is required for proj update")),
        io::ErrorKind::TimedOut => {
            fail(EXIT_FAIL, format!("{tool} timed out")).tagged("network", true)
        }
        _ => fail(EXIT_FAIL, format!("cannot run {tool}: {e}")),
    }
}

// windows ships curl and a bsdtar that reads zips in System32; whatever else is on PATH may not
fn tool(name: &str) -> Command {
    #[cfg(windows)]
    {
        let root = env::var_os("SystemRoot").unwrap_or_else(|| "C:/Windows".into());
        Command::new(
            Path::new(&root)
                .join("System32")
                .join(format!("{name}.exe")),
        )
    }
    #[cfg(unix)]
    {
        Command::new(name)
    }
}

const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

fn curl() -> Command {
    let mut c = tool("curl");
    c.args([
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--retry",
        "3",
    ]);
    c
}

fn fetch(url: &str, dest: &Path, limit: Duration) -> Result<(), Coded> {
    let run = run_bounded(curl().arg(url).arg("-o").arg(dest), limit, OUT_CAP)
        .map_err(|e| tool_error("curl", e))?;
    if run.ok {
        Ok(())
    } else {
        Err(fail(
            EXIT_FAIL,
            format!("download of {url} failed: {}", run.stderr.trim()),
        )
        .tagged("network", true))
    }
}

// the newest release's version, for interfaces that show an update hint
pub fn latest_version() -> Result<String, Coded> {
    latest_release().map(|r| r.text)
}

// the final url of github's releases/latest redirect names the newest release tag
fn latest_release() -> Result<Release, Coded> {
    let mut cmd = tool("curl");
    cmd.args([
        "-fsSLI",
        "-o",
        NULL_DEVICE,
        "-w",
        "%{url_effective}",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--retry",
        "3",
    ])
    .arg(format!("{RELEASES}/latest"));
    let run = run_bounded(&mut cmd, SMALL_TIMEOUT, ERR_CAP).map_err(|e| tool_error("curl", e))?;
    if !run.ok {
        return Err(fail(
            EXIT_FAIL,
            format!("cannot look up the latest release: {}", run.stderr.trim()),
        )
        .tagged("network", true));
    }
    let url = String::from_utf8_lossy(&run.stdout).into_owned();
    release_from_url(&url).ok_or_else(|| {
        fail(
            EXIT_FAIL,
            format!(
                "the latest release lookup ended at an unexpected address ({})",
                url.trim()
            ),
        )
    })
}

fn random_hex() -> io::Result<String> {
    let mut r = [0u8; 8];
    getrandom::fill(&mut r).map_err(|_| io::Error::other("system random source failed"))?;
    Ok(hex(&r))
}

// a private directory removed on every exit path
struct Scratch(PathBuf);

impl Scratch {
    fn create(parent: &Path) -> io::Result<Scratch> {
        let p = parent.join(format!("proj-update-{}", random_hex()?));
        sys::private::create_new_dir(&p)?;
        Ok(Scratch(p))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// the new binary beside its target, removed unless the rename succeeded
struct Staged {
    path: PathBuf,
    armed: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd as _;
        sys::full_fsync(File::open(dir)?.as_fd())
    }
    #[cfg(windows)]
    {
        sys::sync_dir(dir)
    }
}

fn stage(dir: &Path, src: &Path) -> io::Result<Staged> {
    if !fs::symlink_metadata(src)?.file_type().is_file() {
        return Err(io::Error::other("archive proj is not a regular file"));
    }
    let path = dir.join(format!(
        ".proj-update-{}{}",
        random_hex()?,
        env::consts::EXE_SUFFIX
    ));
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o755);
    let mut out = o.open(&path)?;
    let staged = Staged { path, armed: true };
    io::copy(&mut File::open(src)?, &mut out)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsFd as _;
        out.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        sys::full_fsync(out.as_fd())?;
    }
    #[cfg(windows)]
    out.sync_all()?;
    Ok(staged)
}

fn dest_error(dir: &Path, what: &str, e: io::Error) -> Coded {
    match e.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => fail(
            EXIT_ENV,
            format!("cannot write to {}: {e}; {}", dir.display(), write_hint()),
        ),
        _ => fail(EXIT_FAIL, format!("{what}: {e}")),
    }
}

fn write_hint() -> String {
    format!(
        "rerun the install script (curl -fsSL {INSTALL_URL} | sh) or run proj update as a user that can write there"
    )
}

// writes src beside target, lets verify check the staged file, then renames it over target
pub fn replace_binary(
    target: &Path,
    src: &Path,
    verify: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(), Coded> {
    let dir = target
        .parent()
        .ok_or_else(|| fail(EXIT_FAIL, format!("{} has no directory", target.display())))?;
    let mut staged =
        stage(dir, src).map_err(|e| dest_error(dir, "cannot stage the new binary", e))?;
    fsync_dir(dir).map_err(|e| dest_error(dir, "cannot sync the install directory", e))?;
    verify(&staged.path).map_err(|m| fail(EXIT_FAIL, m))?;
    swap_binary(&staged.path, target, dir)
        .map_err(|e| dest_error(dir, "cannot replace the running binary", e))?;
    staged.armed = false;
    let _ = fsync_dir(dir);
    Ok(())
}

#[cfg(unix)]
fn swap_binary(staged: &Path, target: &Path, _dir: &Path) -> io::Result<()> {
    fs::rename(staged, target)
}

// a running windows executable can be renamed but not replaced: it moves aside and the next update deletes it
#[cfg(windows)]
fn swap_binary(staged: &Path, target: &Path, dir: &Path) -> io::Result<()> {
    let aside = dir.join(format!("{ASIDE_PREFIX}{}", random_hex()?));
    fs::rename(target, &aside)?;
    if let Err(e) = fs::rename(staged, target) {
        let _ = fs::rename(&aside, target);
        return Err(e);
    }
    Ok(())
}

// binaries earlier updates moved aside, deleted once the process they belonged to has exited
fn sweep_aside(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if e.file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(ASIDE_PREFIX))
        {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn verify_new_binary(path: &Path, version: &str) -> Result<(), String> {
    let run = run_bounded(Command::new(path).arg("--version"), VERIFY_TIMEOUT, ERR_CAP)
        .map_err(|e| format!("the new binary does not run: {e}"))?;
    if !run.ok {
        return Err("the new binary failed to print its version".to_owned());
    }
    let out = String::from_utf8_lossy(&run.stdout);
    if version_output_matches(&out, version) {
        Ok(())
    } else {
        Err(format!(
            "the new binary reports '{}', expected {version}",
            out.trim()
        ))
    }
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(hex(h.finalize().as_slice()))
}

fn dir_writable(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        rustix::fs::access(
            dir,
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
        )
        .is_ok()
    }
    // windows has no access check short of trying: a file is created and removed
    #[cfg(windows)]
    {
        let Ok(h) = random_hex() else { return false };
        let probe = dir.join(format!(".proj-probe-{h}"));
        let ok = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .is_ok();
        let _ = fs::remove_file(&probe);
        ok
    }
}

fn check_destination(exe: &Path, dir: &Path) -> Result<(), Coded> {
    if let Some(home) = crate::config::BUILD_HOME {
        return Err(fail(
            EXIT_ENV,
            format!(
                "{} is a development build rooted at {home}; rebuild it from source instead",
                exe.display()
            ),
        ));
    }
    let writable = dir_writable(dir);
    let managed = managed_by(exe).filter(|_| !writable || in_package_store(exe));
    if let Some(tool) = managed {
        return Err(fail(
            EXIT_ENV,
            format!(
                "{} belongs to {tool}; update it with that tool instead",
                exe.display()
            ),
        ));
    }
    if !writable {
        return Err(fail(
            EXIT_ENV,
            format!("cannot write to {}; {}", dir.display(), write_hint()),
        ));
    }
    Ok(())
}

fn rosetta() -> bool {
    run_bounded(
        Command::new("/usr/sbin/sysctl").args(["-n", "sysctl.proc_translated"]),
        PROBE_TIMEOUT,
        ERR_CAP,
    )
    .ok()
    .filter(|r| r.ok)
    .is_some_and(|r| String::from_utf8_lossy(&r.stdout).trim() == "1")
}

fn tar(args: &[&OsStr]) -> Result<Run, Coded> {
    let run = run_bounded(tool("tar").args(args), TAR_TIMEOUT, OUT_CAP)
        .map_err(|e| tool_error("tar", e))?;
    if run.ok {
        Ok(run)
    } else {
        Err(fail(
            EXIT_FAIL,
            format!("cannot unpack the archive: {}", run.stderr.trim()),
        ))
    }
}

// a staged app directory beside its target, removed unless the rename succeeded
struct StagedApp {
    path: PathBuf,
    armed: bool,
}

impl Drop for StagedApp {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn ditto(args: &[&OsStr], what: &str) -> Result<(), Coded> {
    let run = run_bounded(Command::new(DITTO).args(args), DITTO_TIMEOUT, OUT_CAP)
        .map_err(|e| tool_error("ditto", e))?;
    if run.ok {
        Ok(())
    } else {
        Err(fail(EXIT_FAIL, format!("{what}: {}", run.stderr.trim())))
    }
}

fn codesign(args: &[&OsStr]) -> Result<Run, String> {
    let run = run_bounded(Command::new(CODESIGN).args(args), CODESIGN_TIMEOUT, OUT_CAP)
        .map_err(|e| format!("cannot run codesign: {e}"))?;
    if run.ok {
        Ok(run)
    } else {
        Err(format!(
            "the app's signature does not verify: {}",
            run.stderr.trim()
        ))
    }
}

// signature intact and anchored to our team's Apple certificate, our bundle identifier, and a helper that reports the release version
fn verify_app(app: &Path, version: &str) -> Result<(), String> {
    let requirement = format!("-R={}", app_requirement());
    codesign(&[
        OsStr::new("--verify"),
        OsStr::new("--deep"),
        OsStr::new("--strict"),
        OsStr::new(&requirement),
        app.as_os_str(),
    ])?;
    let details = codesign(&[OsStr::new("-dv"), app.as_os_str()])?;
    check_team(&details.stderr)?;
    check_identifier(bundle_identifier(app).as_deref())?;
    verify_new_binary(&app_helper(app), version)
}

// renames the old app aside, the staged one in, and drops the old; the old comes back if the swap fails
fn swap_in(staged: &mut StagedApp, target: &Path, dir: &Path) -> Result<(), Coded> {
    let tag = random_hex().map_err(|e| fail(EXIT_FAIL, e.to_string()))?;
    let aside = dir.join(format!(".proj-old-{tag}.app"));
    let had_old = fs::symlink_metadata(target).is_ok();
    if had_old {
        fs::rename(target, &aside)
            .map_err(|e| dest_error(dir, "cannot move the old app aside", e))?;
    }
    if let Err(e) = fs::rename(&staged.path, target) {
        let mut err = dest_error(dir, "cannot move the new app into place", e);
        if had_old && let Err(restore) = fs::rename(&aside, target) {
            err.msg = format!(
                "{}; the previous app could not be restored ({restore}) and is at {}",
                err.msg,
                aside.display()
            );
        }
        return Err(err);
    }
    staged.armed = false;
    if had_old {
        let _ = fs::remove_dir_all(&aside);
    }
    let _ = fsync_dir(dir);
    Ok(())
}

// copies src beside target, lets verify check the copy, then swaps it in for target
pub fn replace_app(
    target: &Path,
    src: &Path,
    verify: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(), Coded> {
    let dir = target
        .parent()
        .ok_or_else(|| fail(EXIT_FAIL, format!("{} has no directory", target.display())))?;
    let path = dir.join(format!(
        ".proj-update-{}.app",
        random_hex().map_err(|e| fail(EXIT_FAIL, e.to_string()))?
    ));
    let mut staged = StagedApp { path, armed: true };
    ditto(
        &[src.as_os_str(), staged.path.as_os_str()],
        "cannot stage the new app",
    )?;
    verify(&staged.path).map_err(|m| fail(EXIT_FAIL, m))?;
    swap_in(&mut staged, target, dir)
}

// failures here leave a working install, so they warn instead of failing the update
fn register_app(app: &Path) {
    let appex = appex_path(app);
    let mut steps = vec![(
        LSREGISTER,
        vec![OsStr::new("-f"), OsStr::new("-R"), app.as_os_str()],
    )];
    if appex.is_dir() {
        steps.push((PLUGINKIT, vec![OsStr::new("-a"), appex.as_os_str()]));
    }
    for (tool, args) in steps {
        let ok = run_bounded(Command::new(tool).args(&args), REGISTER_TIMEOUT, ERR_CAP)
            .is_ok_and(|r| r.ok);
        if !ok {
            eprintln!("proj: warning: {tool} failed; open the app once to register it");
        }
    }
}

fn running() -> Result<(PathBuf, Install), Coded> {
    let exe = env::current_exe()
        .and_then(|p| sys::paths::canonicalize(&p))
        .map_err(|e| {
            fail(
                EXIT_FAIL,
                format!("cannot locate the running proj binary: {e}"),
            )
        })?;
    let inst = install_of(&exe).map_err(|m| fail(EXIT_ENV, m))?;
    Ok((exe, inst))
}

// the digest the signed manifest lists for one asset: exactly one line may name it
fn manifest_digest(manifest: &str, asset: &str) -> Result<String, String> {
    let mut lines = manifest.lines().filter(|l| {
        l.split_whitespace()
            .nth(1)
            .is_some_and(|n| n.strip_prefix('*').unwrap_or(n) == asset)
    });
    let line = lines
        .next()
        .ok_or_else(|| format!("the release manifest does not list {asset}"))?;
    if lines.next().is_some() {
        return Err(format!("the release manifest lists {asset} twice"));
    }
    parse_checksum(line, asset)
}

fn read_capped(path: &Path, cap: u64) -> Result<String, Coded> {
    let mut text = String::new();
    File::open(path)
        .and_then(|f| f.take(cap).read_to_string(&mut text))
        .map_err(|_| fail(EXIT_FAIL, "malformed release manifest"))?;
    Ok(text)
}

// downloads the asset and the signed manifest, checks the signature against the keys built into this binary
// and returns the verified file's path
fn download_verified(base: &str, tag: &str, asset: &str, scratch: &Path) -> Result<PathBuf, Coded> {
    let asset_path = scratch.join(asset);
    let manifest_path = scratch.join(MANIFEST);
    let signature_path = scratch.join(SIGNATURE);

    fetch(&format!("{base}/{asset}"), &asset_path, ARCHIVE_TIMEOUT).map_err(|e| {
        fail(
            e.code,
            format!("{}; no release asset named {asset}?", e.msg),
        )
    })?;
    fetch(
        &format!("{base}/{}", MANIFEST),
        &manifest_path,
        SMALL_TIMEOUT,
    )?;
    fetch(
        &format!("{base}/{}", SIGNATURE),
        &signature_path,
        SMALL_TIMEOUT,
    )?;

    let manifest = read_capped(&manifest_path, MANIFEST_CAP)?;
    let signature = read_capped(&signature_path, SIGNATURE_CAP)?;
    release_sig::verify(tag, manifest.as_bytes(), &signature).map_err(|m| fail(EXIT_FAIL, m))?;
    let expected = manifest_digest(&manifest, asset).map_err(|m| fail(EXIT_FAIL, m))?;
    let actual = sha256_file(&asset_path)
        .map_err(|e| fail(EXIT_FAIL, format!("cannot hash the download: {e}")))?;
    if expected != actual {
        return Err(fail(
            EXIT_FAIL,
            format!("checksum mismatch (expected {expected}, got {actual})"),
        ));
    }
    Ok(asset_path)
}

fn private_dir(path: &Path) -> Result<(), Coded> {
    sys::private::create_new_dir(path).map_err(|e| {
        fail(
            EXIT_FAIL,
            format!("cannot create a temporary directory: {e}"),
        )
    })
}

fn install_app(release: &Release, base: &str, inst: &Install) -> Result<(), Coded> {
    let scratch = Scratch::create(&env::temp_dir()).map_err(|e| {
        fail(
            EXIT_ENV,
            format!("cannot create a temporary directory: {e}"),
        )
    })?;
    eprintln!("proj: downloading {APP_ZIP} ({})", release.tag);
    let zip = download_verified(base, &release.tag, APP_ZIP, &scratch.0)?;
    let unpacked = scratch.0.join("x");
    private_dir(&unpacked)?;
    ditto(
        &[
            OsStr::new("-x"),
            OsStr::new("-k"),
            zip.as_os_str(),
            unpacked.as_os_str(),
        ],
        "cannot unpack the archive",
    )?;
    check_extracted_app(&unpacked).map_err(|m| fail(EXIT_FAIL, m))?;
    replace_app(&inst.path, &unpacked.join(APP_DIR_NAME), &|p| {
        verify_app(p, &release.text)
    })?;
    register_app(&inst.path);
    Ok(())
}

fn install(
    release: &Release,
    current: &str,
    json: bool,
    exe: &Path,
    inst: &Install,
) -> Result<u8, Coded> {
    let dir = match inst.kind {
        Kind::App => inst.path.parent(),
        Kind::Cli => exe.parent(),
    }
    .ok_or_else(|| fail(EXIT_FAIL, format!("{} has no directory", exe.display())))?;
    check_destination(exe, dir)?;
    let base = format!("{RELEASES}/download/{}", release.tag);
    if inst.kind == Kind::App {
        install_app(release, &base, inst)?;
        return Ok(finish(release, current, json, inst));
    }

    let translated = env::consts::OS == "macos" && env::consts::ARCH == "x86_64" && rosetta();
    let target = release_target(env::consts::OS, env::consts::ARCH, translated)
        .map_err(|e| fail(EXIT_ENV, e))?;
    let archive = asset_name(Kind::Cli, &target);
    let scratch = Scratch::create(&env::temp_dir()).map_err(|e| {
        fail(
            EXIT_ENV,
            format!("cannot create a temporary directory: {e}"),
        )
    })?;
    eprintln!("proj: downloading {archive} ({})", release.tag);
    let archive_path = download_verified(&base, &release.tag, &archive, &scratch.0)?;

    let (list, extract) = if cfg!(windows) {
        ("-tf", "-xf")
    } else {
        ("-tzf", "-xzf")
    };
    let listing = tar(&[OsStr::new(list), archive_path.as_os_str()])?;
    check_listing(&String::from_utf8_lossy(&listing.stdout)).map_err(|m| fail(EXIT_FAIL, m))?;

    let unpacked = scratch.0.join("x");
    private_dir(&unpacked)?;
    tar(&[
        OsStr::new(extract),
        archive_path.as_os_str(),
        OsStr::new("-C"),
        unpacked.as_os_str(),
    ])?;
    check_extracted(&unpacked).map_err(|m| fail(EXIT_FAIL, m))?;

    sweep_aside(dir);
    replace_binary(exe, &unpacked.join(BIN), &|p| {
        verify_new_binary(p, &release.text)
    })?;
    Ok(finish(release, current, json, inst))
}

// the human line goes to stderr under --json so stdout carries only the result object
fn finish(release: &Release, current: &str, json: bool, inst: &Install) -> u8 {
    let line = format!(
        "proj updated: {current} -> {}; restart any running host or join sessions to use it",
        release.text
    );
    if json {
        eprintln!("{line}");
        println!("{}", updated_json(true, current, &release.text, inst));
    } else {
        println!("{line}");
    }
    EXIT_OK
}

pub fn run(opts: &Opts) -> Result<u8, Coded> {
    let current_text = env!("CARGO_PKG_VERSION");
    let current = parse_version(current_text).ok_or_else(|| {
        fail(
            EXIT_FAIL,
            format!("cannot parse the running version {current_text}"),
        )
    })?;
    let pinned = opts
        .version
        .as_deref()
        .map(parse_release)
        .transpose()
        .map_err(|e| fail(EXIT_USAGE, e))?;
    let release = match &pinned {
        Some(r) => r.clone(),
        None => latest_release()?,
    };
    let order = release.version.cmp(&current);

    let located = running();

    if opts.check {
        let available = order == Ordering::Greater;
        let code = if available {
            EXIT_UPDATE_AVAILABLE
        } else {
            EXIT_OK
        };
        if opts.json {
            let (_, inst) = located?;
            println!(
                "{}",
                check_json(current_text, &release.text, available, &inst)
            );
            return Ok(code);
        }
        println!("current: {current_text}");
        println!("latest: {}", release.text);
        if available {
            println!("update available; run `proj update`");
        } else {
            println!("proj {current_text} is up to date");
        }
        if let Some(hint) = located.ok().and_then(|(_, inst)| {
            darwin_release().and_then(|r| app_hint_for(&inst, env::consts::OS, &r))
        }) {
            println!("{hint}");
        }
        return Ok(code);
    }
    if pinned.is_none() && order != Ordering::Greater {
        if opts.json {
            let (_, inst) = located?;
            println!("{}", updated_json(false, current_text, current_text, &inst));
        } else {
            println!("proj {current_text} is up to date");
        }
        return Ok(EXIT_OK);
    }
    if pinned.is_some() {
        match order {
            Ordering::Less => eprintln!(
                "proj: {} is older than {current_text}; installing it as a deliberate downgrade",
                release.text
            ),
            Ordering::Equal => eprintln!("proj: reinstalling {current_text}"),
            Ordering::Greater => {}
        }
    }
    let (exe, inst) = located?;
    install(&release, current_text, opts.json, &exe, &inst)
}

const HINT_FILE: &str = "update-check";
const HINT_EVERY_S: u64 = 86_400;

// stamp format: `<unix time of the last lookup> <latest tag, if found>`
pub fn hint_from(stamp: &str, now: u64, current: &str) -> (Option<String>, bool) {
    let mut it = stamp.split_whitespace();
    let at = it.next().and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
    let stale = at == 0 || now.saturating_sub(at) >= HINT_EVERY_S;
    let hint = it
        .next()
        .and_then(|t| parse_release(t).ok())
        .zip(parse_version(current))
        .filter(|(r, c)| r.version > *c)
        .map(|(r, _)| {
            format!(
                "proj {} is available (you have {current}); run `proj update`",
                r.text
            )
        });
    (hint, stale)
}

// never installs; a failed lookup is silent
pub fn daily_hint(dirs: &crate::config::Dirs) -> Option<String> {
    let current = env!("CARGO_PKG_VERSION");
    let stamp = fs::read_to_string(dirs.state.join(HINT_FILE)).unwrap_or_default();
    let now = crate::crypto::trust::now_unix();
    let (hint, stale) = hint_from(&stamp, now, current);
    if stale {
        let state = dirs.state.clone();
        let known = stamp.split_whitespace().nth(1).map(str::to_owned);
        // claim the interval first so a second process starting meanwhile does not repeat the lookup
        let claim = format!("{now} {}", known.as_deref().unwrap_or_default());
        let _ = crate::config::write_private(&state, HINT_FILE, claim.as_bytes());
        let _ = thread::Builder::new()
            .name("proj-update-check".into())
            .spawn(move || {
                let tag = latest_release()
                    .ok()
                    .map(|r| r.tag)
                    .or(known)
                    .unwrap_or_default();
                let _ = crate::config::write_private(
                    &state,
                    HINT_FILE,
                    format!("{now} {tag}").as_bytes(),
                );
            });
    }
    hint
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daily_hint_needs_a_newer_release_and_refreshes_after_a_day() {
        let now = 10_000_000;
        let (h, stale) = hint_from(&format!("{now} v9.0.0"), now, "0.1.0");
        assert!(h.unwrap().contains("9.0.0") && !stale);
        let (h, stale) = hint_from(&format!("{} v9.0.0", now - HINT_EVERY_S), now, "0.1.0");
        assert!(h.is_some() && stale);
        assert_eq!(hint_from(&format!("{now} v0.1.0"), now, "0.1.0").0, None);
        assert_eq!(hint_from(&format!("{now} v0.0.9"), now, "0.1.0").0, None);
        assert_eq!(hint_from(&format!("{now} "), now, "0.1.0"), (None, false));
        assert_eq!(hint_from("", now, "0.1.0"), (None, true));
        assert_eq!(hint_from("junk", now, "0.1.0"), (None, true));
    }

    fn v(s: &str) -> Version {
        parse_version(strip_v(s)).unwrap_or_else(|| panic!("{s} should parse"))
    }

    #[test]
    fn compares_versions() {
        let table = [
            ("1.2.3", "1.2.3", Ordering::Equal),
            ("1.2.4", "1.2.3", Ordering::Greater),
            ("1.10.0", "1.9.0", Ordering::Greater),
            ("2.0.0", "1.99.99", Ordering::Greater),
            ("0.1.0", "0.2.0", Ordering::Less),
            ("v1.2.3", "1.2.3", Ordering::Equal),
            ("1.0.0-rc.1", "1.0.0", Ordering::Less),
            ("1.0.0", "1.0.0-rc.1", Ordering::Greater),
            ("1.0.0-rc.1", "1.0.0-rc.2", Ordering::Less),
            ("1.0.0-rc.2", "1.0.0-rc.10", Ordering::Less),
            ("1.0.0-alpha", "1.0.0-alpha.1", Ordering::Less),
            ("1.0.0-1", "1.0.0-alpha", Ordering::Less),
            ("1.0.0-alpha", "1.0.0-beta", Ordering::Less),
            ("1.0.0+build5", "1.0.0+build9", Ordering::Equal),
            ("1.0.0+zzz", "1.0.1", Ordering::Less),
            ("1.0.0-rc.1+a", "1.0.0-rc.1+b", Ordering::Equal),
        ];
        for (a, b, want) in table {
            assert_eq!(v(a).cmp(&v(b)), want, "{a} vs {b}");
            assert_eq!(v(b).cmp(&v(a)), want.reverse(), "{b} vs {a}");
        }
    }

    #[test]
    fn rejects_malformed_versions() {
        for s in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1..3",
            "1.2.3-",
            "1.2.3-a..b",
            "1.2.3+",
            "v1.2.3",
            "..",
            "1.2.3+a+b",
            "99999999999999999999.0.0",
        ] {
            assert!(parse_version(s).is_none(), "{s:?}");
        }
    }

    #[test]
    fn validates_requested_versions() {
        let r = parse_release("1.2.3").unwrap();
        assert_eq!((r.tag.as_str(), r.text.as_str()), ("v1.2.3", "1.2.3"));
        let r = parse_release("v1.2.3-rc.1+b5").unwrap();
        assert_eq!(
            (r.tag.as_str(), r.text.as_str()),
            ("v1.2.3-rc.1+b5", "1.2.3-rc.1+b5")
        );
        for s in [
            "",
            "v",
            "..",
            "../1.2.3",
            "1/2/3",
            "1.2.3 ",
            "1.2.3;rm -rf /",
            "$(id)",
            "`id`",
            "1.2.3&x",
            "1.2.3\n",
            "vv1.2.3",
            "latest",
            "1.2",
        ] {
            assert!(parse_release(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn reads_the_tag_from_the_redirect_url() {
        let r = release_from_url("https://github.com/CoreTools-Org/proj/releases/tag/v0.2.0\n")
            .unwrap();
        assert_eq!(r.tag, "v0.2.0");
        assert_eq!(r.version, v("0.2.0"));
        for u in [
            "",
            "http://github.com/CoreTools-Org/proj/releases/tag/v0.2.0",
            "https://github.com.evil.example/CoreTools-Org/proj/releases/tag/v0.2.0",
            "https://github.com/Other/proj/releases/tag/v0.2.0",
            "https://github.com/CoreTools-Org/proj/releases/tag/",
            "https://github.com/CoreTools-Org/proj/releases/tag/v0.2.0/extra",
            "https://github.com/CoreTools-Org/proj/releases/tag/v0.2.0?x=1",
            "https://github.com/CoreTools-Org/proj/releases",
            "https://github.com/CoreTools-Org/proj/releases/tag/nightly",
        ] {
            assert!(release_from_url(u).is_none(), "{u:?}");
        }
    }

    #[test]
    fn picks_the_release_target() {
        let table = [
            ("macos", "aarch64", false, "aarch64-apple-darwin"),
            ("macos", "x86_64", false, "x86_64-apple-darwin"),
            ("macos", "x86_64", true, "aarch64-apple-darwin"),
            ("macos", "aarch64", true, "aarch64-apple-darwin"),
            ("linux", "aarch64", false, "aarch64-unknown-linux-musl"),
            ("linux", "x86_64", false, "x86_64-unknown-linux-musl"),
            ("linux", "x86_64", true, "x86_64-unknown-linux-musl"),
        ];
        for (os, arch, translated, want) in table {
            assert_eq!(release_target(os, arch, translated).as_deref(), Ok(want));
        }
        assert!(release_target("freebsd", "x86_64", false).is_err());
        assert!(release_target("linux", "riscv64", false).is_err());
        assert_eq!(
            archive_name("aarch64-apple-darwin"),
            "proj-aarch64-apple-darwin.tar.gz"
        );
    }

    const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const ARCHIVE: &str = "proj-x86_64-unknown-linux-musl.tar.gz";

    #[test]
    fn parses_checksum_files() {
        let ok = [
            format!("{HASH}  {ARCHIVE}\n"),
            format!("{HASH} *{ARCHIVE}\n"),
            format!("{HASH}\n"),
            format!("{HASH}  {ARCHIVE}\nignored second line\n"),
        ];
        for text in ok {
            assert_eq!(
                parse_checksum(&text, ARCHIVE).as_deref(),
                Ok(HASH),
                "{text:?}"
            );
        }
        let bad = [
            String::new(),
            "\n".to_owned(),
            format!("{}  {ARCHIVE}\n", &HASH[..63]),
            format!("{HASH}0  {ARCHIVE}\n"),
            format!("{}  {ARCHIVE}\n", HASH.to_uppercase()),
            format!("{}g  {ARCHIVE}\n", &HASH[..63]),
            format!("{HASH}  {ARCHIVE} extra\n"),
            format!("{HASH}  proj-aarch64-apple-darwin.tar.gz\n"),
            format!("{HASH}  dist/{ARCHIVE}\n"),
            format!("{HASH}  /tmp/{ARCHIVE}\n"),
            format!("{HASH}  ../{ARCHIVE}\n"),
            format!("{HASH}  ..\n"),
            format!("{HASH}  {ARCHIVE}/..\n"),
            format!("{HASH}  dist\\{ARCHIVE}\n"),
            "not a checksum\n".to_owned(),
        ];
        for text in bad {
            assert!(parse_checksum(&text, ARCHIVE).is_err(), "{text:?}");
        }
        let err = parse_checksum(&format!("{HASH}  ../{ARCHIVE}\n"), ARCHIVE).unwrap_err();
        assert!(err.contains("path"), "{err}");
    }

    #[test]
    fn finds_one_asset_in_the_manifest() {
        let other = "0".repeat(64);
        let manifest =
            format!("{other}  proj-a.tar.gz\n{HASH}  {ARCHIVE}\n{other} *Proj-macos.zip\n");
        assert_eq!(manifest_digest(&manifest, ARCHIVE).as_deref(), Ok(HASH));
        assert_eq!(
            manifest_digest(&manifest, APP_ZIP).as_deref(),
            Ok(other.as_str())
        );
        assert!(manifest_digest(&manifest, "proj-b.tar.gz").is_err());
        let twice = format!("{manifest}{HASH}  {ARCHIVE}\n");
        assert!(
            manifest_digest(&twice, ARCHIVE)
                .unwrap_err()
                .contains("twice")
        );
        assert!(manifest_digest(&format!("{HASH}  ../{ARCHIVE}\n"), ARCHIVE).is_err());
    }

    #[test]
    fn checks_the_archive_listing() {
        for ok in [
            format!("{BIN}\nLICENSE\nREADME.md\n"),
            format!("LICENSE\nREADME.md\n{BIN}\n"),
            format!("./{BIN}\n./LICENSE\n./README.md\n"),
        ] {
            assert_eq!(check_listing(&ok), Ok(()), "{ok:?}");
        }
        for bad in [
            "",
            "proj\nLICENSE\n",
            "proj\nLICENSE\nREADME.md\nextra\n",
            "proj\nLICENSE\nREADME.md\nproj\n",
            "proj\nLICENSE\nREADME.md\n.hidden\n",
            "/proj\nLICENSE\nREADME.md\n",
            "../proj\nLICENSE\nREADME.md\n",
            "proj\nLICENSE\nREADME.md/..\n",
            "proj/\nLICENSE\nREADME.md\n",
            "proj/proj\nLICENSE\nREADME.md\n",
            "./\nproj\nLICENSE\nREADME.md\n",
            "proj\nlicense\nREADME.md\n",
            "/etc/passwd\nLICENSE\nREADME.md\n",
        ] {
            let err = check_listing(bad).unwrap_err();
            assert!(
                err.starts_with("unexpected archive contents"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn matches_the_version_output() {
        assert!(version_output_matches("proj 0.2.0\n", "0.2.0"));
        assert!(!version_output_matches("proj 0.2.0\n", "0.2"));
        assert!(!version_output_matches("proj 0.2.01\n", "0.2.0"));
        assert!(!version_output_matches("", "0.2.0"));
    }

    #[test]
    fn spots_package_managed_paths() {
        assert_eq!(
            managed_by(Path::new("/opt/homebrew/bin/proj")),
            Some("Homebrew")
        );
        assert_eq!(
            managed_by(Path::new("/usr/bin/proj")),
            Some("the system package manager")
        );
        assert_eq!(
            managed_by(Path::new("/nix/store/abc-proj/bin/proj")),
            Some("Nix")
        );
        assert_eq!(managed_by(Path::new("/home/me/.local/bin/proj")), None);
        assert_eq!(managed_by(Path::new("/usr/local/bin/proj")), None);
        assert!(in_package_store(Path::new(
            "/opt/homebrew/Cellar/proj/0.1.0/bin/proj"
        )));
        assert!(in_package_store(Path::new("/nix/store/abc-proj/bin/proj")));
        assert!(!in_package_store(Path::new("/opt/homebrew/bin/proj")));
    }

    #[test]
    fn hashes_a_file() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let f = dir.0.join("abc");
        fs::write(&f, b"abc").unwrap();
        assert_eq!(sha256_file(&f).unwrap(), HASH);
    }

    #[test]
    fn bounds_a_slow_tool_and_reports_a_missing_one() {
        let slow = run_bounded(
            Command::new("sleep").arg("5"),
            Duration::from_millis(100),
            ERR_CAP,
        );
        assert_eq!(slow.err().map(|e| e.kind()), Some(io::ErrorKind::TimedOut));
        let echo = run_bounded(Command::new("echo").arg("hi"), SMALL_TIMEOUT, ERR_CAP).unwrap();
        assert!(echo.ok);
        assert_eq!(echo.stdout, b"hi\n");
        let missing = run_bounded(
            &mut Command::new("proj-no-such-tool"),
            SMALL_TIMEOUT,
            ERR_CAP,
        );
        assert_eq!(
            missing.err().map(|e| e.kind()),
            Some(io::ErrorKind::NotFound)
        );
    }

    #[cfg(unix)]
    #[test]
    fn scratch_directory_is_private_and_removed() {
        let parent = Scratch::create(&env::temp_dir()).unwrap();
        let path = {
            let inner = Scratch::create(&parent.0).unwrap();
            fs::write(inner.0.join("f"), b"x").unwrap();
            let mode = crate::sys::mode_of(&inner.0) & 0o777;
            assert_eq!(mode, 0o700);
            inner.0.clone()
        };
        assert!(!path.exists());
    }

    #[test]
    fn checks_extracted_files() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        for n in ARCHIVE_ENTRIES {
            fs::write(dir.0.join(n), b"x").unwrap();
        }
        assert_eq!(check_extracted(&dir.0), Ok(()));
        fs::write(dir.0.join("extra"), b"x").unwrap();
        assert!(check_extracted(&dir.0).is_err());
        fs::remove_file(dir.0.join("extra")).unwrap();
        fs::remove_file(dir.0.join(BIN)).unwrap();
        crate::sys::symlink("LICENSE", dir.0.join(BIN)).unwrap();
        let err = check_extracted(&dir.0).unwrap_err();
        assert!(err.contains("regular file"), "{err}");
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    }

    #[cfg(unix)]
    #[test]
    fn replaces_the_binary_atomically_with_mode_755() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("proj");
        let src = dir.0.join("new");
        fs::write(&target, b"old").unwrap();
        crate::sys::chmod(&target, 0o700).unwrap();
        fs::write(&src, b"new binary").unwrap();
        crate::sys::chmod(&src, 0o600).unwrap();

        let seen = std::cell::RefCell::new(None);
        replace_binary(&target, &src, &|staged| {
            assert_eq!(staged.parent(), Some(dir.0.as_path()));
            assert_eq!(fs::read(staged).unwrap(), b"new binary");
            assert_eq!(fs::read(&target).unwrap(), b"old");
            *seen.borrow_mut() = Some(crate::sys::mode_of(staged) & 0o777);
            Ok(())
        })
        .unwrap();

        assert_eq!(*seen.borrow(), Some(0o755));
        assert_eq!(fs::read(&target).unwrap(), b"new binary");
        assert_eq!(crate::sys::mode_of(&target) & 0o777, 0o755);
        assert_eq!(names(&dir.0), ["new", "proj"]);
    }

    #[test]
    fn a_failed_verification_keeps_the_old_binary_and_leaves_no_temp_file() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("proj");
        let src = dir.0.join("new");
        fs::write(&target, b"old").unwrap();
        fs::write(&src, b"new binary").unwrap();

        let err = replace_binary(&target, &src, &|_| Err("wrong version".to_owned())).unwrap_err();
        assert_eq!((err.code, err.msg.as_str()), (EXIT_FAIL, "wrong version"));
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["new", "proj"]);
    }

    #[test]
    fn a_missing_or_irregular_source_leaves_the_target_and_no_temp_file() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("proj");
        fs::write(&target, b"old").unwrap();
        let never = |_: &Path| -> Result<(), String> { panic!("verify must not run") };

        let missing = dir.0.join("missing");
        assert!(replace_binary(&target, &missing, &never).is_err());

        let link = dir.0.join("link");
        crate::sys::symlink(&target, &link).unwrap();
        assert!(replace_binary(&target, &link, &never).is_err());

        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["link", "proj"]);
    }

    fn inst(kind: Kind, path: &str) -> Install {
        Install {
            kind,
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn detects_an_app_hosted_binary() {
        let app = Path::new("/Users/me/Applications/Proj.app");
        assert_eq!(
            host_app(Path::new(
                "/Users/me/Applications/Proj.app/Contents/Helpers/proj"
            )),
            Some(app.to_path_buf())
        );
        for no in [
            "/Users/me/.local/bin/proj",
            "/Applications/Proj.app/Contents/MacOS/Proj",
            "/Applications/Proj.app/Contents/Helpers/other",
            "/Applications/Proj.app/Contents/Resources/proj",
            "/Applications/Proj/Contents/Helpers/proj",
            "/Helpers/proj",
            "proj",
            "/",
        ] {
            assert_eq!(host_app(Path::new(no)), None, "{no}");
        }
    }

    #[test]
    fn a_symlink_to_the_app_helper_resolves_to_the_app() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let root = dir.0.canonicalize().unwrap();
        let helpers = root.join("Apps/Proj.app/Contents/Helpers");
        fs::create_dir_all(&helpers).unwrap();
        fs::write(helpers.join("proj"), b"x").unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        crate::sys::symlink(helpers.join("proj"), root.join("bin/proj")).unwrap();

        let via_link = root.join("bin/proj");
        assert_eq!(host_app(&via_link), None);
        let resolved = via_link.canonicalize().unwrap();
        let ours = |_: &Path| Some(APP_ID.to_owned());
        assert_eq!(
            install_of_with(&resolved, &ours),
            Ok(Install {
                kind: Kind::App,
                path: root.join("Apps/Proj.app"),
            })
        );

        fs::remove_file(root.join("bin/proj")).unwrap();
        fs::write(root.join("bin/proj"), b"x").unwrap();
        let plain = root.join("bin/proj").canonicalize().unwrap();
        let plain_install = install_of_with(&plain, &ours).unwrap();
        assert_eq!(plain_install.kind, Kind::Cli);
        assert_eq!(plain_install.path, plain);
    }

    #[test]
    fn a_foreign_app_helper_is_never_replaced_as_proj() {
        let helper = Path::new("/Applications/Other.app/Contents/Helpers/proj");
        let foreign = |_: &Path| Some("com.example.other".to_owned());
        let err = install_of_with(helper, &foreign).unwrap_err();
        assert!(err.contains("/Applications/Other.app"), "{err}");
        let unreadable = |_: &Path| None;
        assert!(install_of_with(helper, &unreadable).is_err());

        let inside = Path::new("/Applications/Other.app/Contents/MacOS/proj");
        let ours = |_: &Path| Some(APP_ID.to_owned());
        assert!(install_of_with(inside, &ours).is_err());

        let bare = Path::new("/Users/me/.local/bin/proj");
        assert_eq!(install_of_with(bare, &foreign).unwrap().kind, Kind::Cli);
    }

    #[test]
    fn parses_and_checks_the_bundle_identifier() {
        assert_eq!(
            parse_bundle_identifier("app.coretools.proj\n").as_deref(),
            Some(APP_ID)
        );
        for bad in ["", "\n", "a b", "app;id", "Print: no such key"] {
            assert_eq!(parse_bundle_identifier(bad), None, "{bad:?}");
        }
        assert_eq!(check_identifier(Some(APP_ID)), Ok(()));
        let err = check_identifier(Some("com.example.other")).unwrap_err();
        assert!(
            err.contains("com.example.other") && err.contains(APP_ID),
            "{err}"
        );
        assert!(check_identifier(None).is_err());
    }

    #[test]
    fn the_signature_requirement_is_anchored_to_apple_and_our_team() {
        assert_eq!(
            app_requirement(),
            "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"H2X57PJPJ6\""
        );
    }

    #[test]
    fn reads_the_darwin_major_and_gates_the_app() {
        assert_eq!(darwin_major("27.2.0\n"), Some(27));
        assert_eq!(darwin_major("24.6.0"), Some(24));
        assert_eq!(darwin_major("27"), Some(27));
        for bad in ["", "x.1", ".5", "-1.0"] {
            assert_eq!(darwin_major(bad), None, "{bad:?}");
        }
        assert!(app_available("macos", "27.0.0"));
        assert!(app_available("macos", "28.1.0"));
        assert!(!app_available("macos", "26.9.0"));
        assert!(!app_available("macos", "garbage"));
        assert!(!app_available("linux", "27.0.0"));
    }

    #[test]
    fn a_bare_cli_on_a_new_mac_gets_the_app_hint_and_an_app_does_not() {
        let cli = inst(Kind::Cli, "/Users/me/.local/bin/proj");
        let app = inst(Kind::App, "/Applications/Proj.app");
        assert!(app_hint_for(&cli, "macos", "27.2.0").is_some());
        assert!(app_hint_for(&app, "macos", "27.2.0").is_none());
        assert!(app_hint_for(&cli, "macos", "26.0.0").is_none());
        assert!(app_hint_for(&cli, "linux", "27.2.0").is_none());
    }

    #[test]
    fn parses_the_team_identifier_from_codesign_output() {
        let out = "Executable=/x/Proj.app/Contents/MacOS/Proj\nIdentifier=sh.proj.app\n\
                   Authority=Developer ID Application: Example (H2X57PJPJ6)\n\
                   TeamIdentifier=H2X57PJPJ6\nSealed Resources version=2 rules=13 files=9\n";
        assert_eq!(team_identifier(out), Some("H2X57PJPJ6"));
        assert_eq!(check_team(out), Ok(()));
        let other = "Identifier=x\nTeamIdentifier=ABCDE12345\n";
        let err = check_team(other).unwrap_err();
        assert!(
            err.contains("ABCDE12345") && err.contains(APP_TEAM),
            "{err}"
        );
        let adhoc = "Identifier=x\nTeamIdentifier=not set\n";
        assert!(check_team(adhoc).is_err());
        assert!(check_team("Identifier=x\n").is_err());
        assert!(check_team("").is_err());
        let spoof = "Authority=TeamIdentifier=H2X57PJPJ6\nIdentifier=x\n";
        assert!(check_team(spoof).is_err());
        assert!(check_team(" TeamIdentifier=H2X57PJPJ6\n").is_err());
    }

    #[test]
    fn names_the_release_asset_per_kind() {
        assert_eq!(
            asset_name(Kind::App, "aarch64-apple-darwin"),
            "Proj-macos.zip"
        );
        assert_eq!(
            asset_name(Kind::App, "x86_64-apple-darwin"),
            "Proj-macos.zip"
        );
        assert_eq!(
            asset_name(Kind::Cli, "aarch64-apple-darwin"),
            "proj-aarch64-apple-darwin.tar.gz"
        );
        let line = format!("{HASH}  Proj-macos.zip\n");
        assert_eq!(parse_checksum(&line, APP_ZIP).as_deref(), Ok(HASH));
        assert!(parse_checksum(&line, ARCHIVE).is_err());
    }

    #[test]
    fn locates_bundle_parts() {
        let app = Path::new("/Applications/Proj.app");
        assert_eq!(
            app_helper(app),
            Path::new("/Applications/Proj.app/Contents/Helpers/proj")
        );
        assert_eq!(
            appex_path(app),
            Path::new("/Applications/Proj.app/Contents/Extensions/ProjFS.appex")
        );
    }

    #[test]
    fn json_shapes_carry_target_and_path() {
        let app = inst(Kind::App, "/Applications/Proj.app");
        let v: serde_json::Value =
            serde_json::from_str(&check_json("0.2.1", "0.3.0", true, &app)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "current": "0.2.1",
                "latest": "0.3.0",
                "available": true,
                "target": "app",
                "path": "/Applications/Proj.app",
            })
        );
        let cli = inst(Kind::Cli, "/home/me/.local/bin/proj");
        let v: serde_json::Value =
            serde_json::from_str(&check_json("0.3.0", "0.3.0", false, &cli)).unwrap();
        assert_eq!(v["available"], false);
        assert_eq!(v["target"], "cli");
        assert_eq!(v["path"], "/home/me/.local/bin/proj");
        let v: serde_json::Value =
            serde_json::from_str(&updated_json(true, "0.2.1", "0.3.0", &app)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "updated": true,
                "from": "0.2.1",
                "to": "0.3.0",
                "target": "app",
                "path": "/Applications/Proj.app",
            })
        );
        assert!(!updated_json(false, "0.3.0", "0.3.0", &cli).contains('\n'));
    }

    fn make_app(dir: &Path, with_helper: bool) {
        let helpers = dir.join("Proj.app/Contents/Helpers");
        fs::create_dir_all(&helpers).unwrap();
        if with_helper {
            fs::write(helpers.join("proj"), b"x").unwrap();
        }
    }

    #[test]
    fn checks_the_extracted_app() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        make_app(&dir.0, true);
        assert_eq!(check_extracted_app(&dir.0), Ok(()));
        fs::write(dir.0.join("extra"), b"x").unwrap();
        let err = check_extracted_app(&dir.0).unwrap_err();
        assert!(err.starts_with("unexpected extracted files"), "{err}");
        fs::remove_file(dir.0.join("extra")).unwrap();

        let empty = Scratch::create(&env::temp_dir()).unwrap();
        assert!(check_extracted_app(&empty.0).is_err());

        let nohelper = Scratch::create(&env::temp_dir()).unwrap();
        make_app(&nohelper.0, false);
        let err = check_extracted_app(&nohelper.0).unwrap_err();
        assert!(err.contains("regular file"), "{err}");

        let linked = Scratch::create(&env::temp_dir()).unwrap();
        crate::sys::symlink("/Applications", linked.0.join("Proj.app")).unwrap();
        let err = check_extracted_app(&linked.0).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");

        let helperlink = Scratch::create(&env::temp_dir()).unwrap();
        make_app(&helperlink.0, false);
        crate::sys::symlink(
            "/bin/sh",
            helperlink.0.join("Proj.app/Contents/Helpers/proj"),
        )
        .unwrap();
        assert!(check_extracted_app(&helperlink.0).is_err());
    }

    #[test]
    fn swapping_in_an_app_replaces_the_old_one_and_leaves_nothing_behind() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("Proj.app");
        fs::create_dir_all(target.join("Contents")).unwrap();
        fs::write(target.join("Contents/old"), b"old").unwrap();
        let path = dir.0.join(".proj-update-stage.app");
        fs::create_dir_all(path.join("Contents")).unwrap();
        fs::write(path.join("Contents/new"), b"new").unwrap();
        let mut staged = StagedApp { path, armed: true };

        swap_in(&mut staged, &target, &dir.0).unwrap();
        drop(staged);
        assert!(target.join("Contents/new").exists());
        assert!(!target.join("Contents/old").exists());
        assert_eq!(names(&dir.0), ["Proj.app"]);
    }

    #[test]
    fn swapping_in_an_app_works_without_an_old_copy_and_a_dropped_stage_is_removed() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("Proj.app");
        let path = dir.0.join(".proj-update-stage.app");
        fs::create_dir_all(&path).unwrap();
        let mut staged = StagedApp { path, armed: true };
        swap_in(&mut staged, &target, &dir.0).unwrap();
        assert_eq!(names(&dir.0), ["Proj.app"]);

        let path = dir.0.join(".proj-update-unused.app");
        fs::create_dir_all(&path).unwrap();
        drop(StagedApp {
            path: path.clone(),
            armed: true,
        });
        assert!(!path.exists());
    }

    #[test]
    fn a_failed_swap_puts_the_old_app_back() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("Proj.app");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("old"), b"old").unwrap();
        let mut staged = StagedApp {
            path: dir.0.join("missing-stage.app"),
            armed: false,
        };
        assert!(swap_in(&mut staged, &target, &dir.0).is_err());
        assert_eq!(fs::read(target.join("old")).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["Proj.app"]);
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_directory_is_an_environment_error() {
        let dir = Scratch::create(&env::temp_dir()).unwrap();
        let target = dir.0.join("proj");
        let src = dir.0.join("new");
        fs::write(&target, b"old").unwrap();
        fs::write(&src, b"new").unwrap();
        crate::sys::chmod(&dir.0, 0o500).unwrap();
        let writable = dir_writable(&dir.0);
        let result = replace_binary(&target, &src, &|_| Ok(()));
        crate::sys::chmod(&dir.0, 0o700).unwrap();
        if writable {
            // running as root: permissions do not apply
            return;
        }
        let err = result.unwrap_err();
        assert_eq!(err.code, EXIT_ENV);
        assert!(err.msg.contains("install script"), "{}", err.msg);
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["new", "proj"]);
    }
}
