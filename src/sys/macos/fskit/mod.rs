// proj's own file system module for macOS: the guest is mounted through FSKit by Proj.app's extension, which forwards every operation over a socket to this process

pub mod mach;
pub mod serve;
pub mod wire;

use crate::{
    crypto::trust::hex,
    sys::macos::fuse3::{self, BackgroundSession, Filesystem, MountOpts},
};
use mach::Listener;
pub use serve::{Outcome, Responder, Serving, Writer};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const SERVICE_PREFIX: &str = "H2X57PJPJ6.app.coretools.proj.m";
const APPEX: &str = "Contents/Extensions/ProjFS.appex";
const APP_BINARY: &str = "Contents/MacOS/Proj";
const MOUNT_DEADLINE: Duration = Duration::from_secs(30);
const HANDOFF_WAIT: Duration = Duration::from_secs(10);
// how long a module that was just installed may stay unknown to fskitd
const REGISTER_WAIT: Duration = Duration::from_secs(8);
const REGISTER_POLL: Duration = Duration::from_millis(250);
const STATUS_DEADLINE: Duration = Duration::from_secs(3);
const CAPTURE_MAX: u64 = 1 << 20;

const DISABLED: &str = "the proj file system module is disabled: enable \"proj\" in System Settings > General > Login Items & Extensions > File System Extensions (or run `open ~/Applications/Proj.app`)";
const MISSING: &str = "the proj file system module is not installed: install Proj.app (scripts/macos-app.sh --install)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Enabled,
    Disabled,
    Missing,
}

fn has_module(app: &Path) -> bool {
    app.join(APPEX).is_dir()
}

fn find_app(home: Option<&Path>, system: &Path) -> Option<PathBuf> {
    home.map(|h| h.join("Applications/Proj.app"))
        .into_iter()
        .chain([system.join("Proj.app")])
        .find(|app| has_module(app))
}

// the Proj.app that carries the extension, in the user's or the system applications folder
pub fn app_path() -> Option<PathBuf> {
    let home = crate::config::home().ok();
    find_app(home.as_deref(), Path::new("/Applications"))
}

pub fn installed() -> bool {
    app_path().is_some()
}

// the status word the app prints for --status
pub fn parse_status(out: &str) -> Status {
    let out = out.to_ascii_lowercase();
    if out.contains("disabled") || out.contains("not enabled") {
        Status::Disabled
    } else if out.contains("enabled") {
        Status::Enabled
    } else if out.contains("missing") {
        Status::Missing
    } else {
        Status::Disabled
    }
}

// asks the installed app whether the system has the extension enabled; an app that cannot answer counts as not enabled
pub fn status() -> Status {
    let Some(app) = app_path() else {
        return Status::Missing;
    };
    let mut cmd = Command::new(app.join(APP_BINARY));
    cmd.arg("--status");
    match run_capture(&mut cmd, STATUS_DEADLINE) {
        Ok(out) => parse_status(&out.stdout),
        Err(_) => Status::Disabled,
    }
}

// succeeds when this Mac can mount the guest: the proj module is installed, or macFUSE loads
pub fn probe() -> io::Result<()> {
    if installed() {
        return Ok(());
    }
    fuse3::probe().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "no file system module is available: install Proj.app (scripts/macos-app.sh --install), or use macFUSE: {e}"
            ),
        )
    })
}

fn service_name() -> io::Result<String> {
    let mut r = [0u8; 16];
    getrandom::fill(&mut r).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!("{SERVICE_PREFIX}{}", hex(&r)))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn mount_url(service: &str, volname: &str) -> String {
    let vol = if volname.is_empty() { "proj" } else { volname };
    format!("proj://mach/{service}?v={}", percent_encode(vol))
}

// fskitd answers this until a freshly installed module is registered
fn not_registered_yet(stderr: &str) -> bool {
    let t = stderr.to_ascii_lowercase();
    t.contains("file system named") && t.contains("not found")
}

fn mount_error(stderr: &str, installed: bool, code: Option<i32>) -> io::Error {
    let text = stderr.trim();
    if text.to_ascii_lowercase().contains("is disabled") {
        return io::Error::new(io::ErrorKind::PermissionDenied, DISABLED);
    }
    if !installed {
        return io::Error::new(io::ErrorKind::NotFound, MISSING);
    }
    io::Error::other(match (text.is_empty(), code) {
        (false, _) => format!("mount failed: {text}"),
        (true, Some(c)) => format!("mount exited with status {c}"),
        (true, None) => "mount was stopped by a signal".to_owned(),
    })
}

struct Captured {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = pipe {
            let _ = p.take(CAPTURE_MAX).read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

// runs a command to its end or its deadline, whichever comes first
fn run_capture(cmd: &mut Command, deadline: Duration) -> io::Result<Captured> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let end = Instant::now() + deadline;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() < end => thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out.join();
                let _ = err.join();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the command did not finish in time",
                ));
            }
        }
    };
    Ok(Captured {
        success: status.success(),
        code: status.code(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

fn discard(rx: &mpsc::Receiver<io::Result<Serving>>) {
    if let Ok(Ok(serving)) = rx.try_recv() {
        serving.stop();
        serving.join();
    }
}

// mounts fs at `at` through the proj module; the session starts serving the moment the module connects, since mount(8) only returns once the volume answers
pub fn mount<F: Filesystem>(fs: F, at: &Path, opts: &MountOpts) -> io::Result<BackgroundSession> {
    let mountpoint = std::fs::canonicalize(at)?;
    let service = service_name()?;
    let listener = Listener::check_in(&service)?;
    let euid = rustix::process::geteuid().as_raw();
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<io::Result<Serving>>();
    let hello = {
        let cancel = Arc::clone(&cancel);
        thread::Builder::new()
            .name("proj-fskit-hello".to_owned())
            .spawn(move || {
                let deadline = Instant::now() + MOUNT_DEADLINE + HANDOFF_WAIT;
                let served = listener
                    .accept(deadline, &cancel, euid)
                    .and_then(|stream| Serving::start(fs, stream));
                let _ = tx.send(served);
            })?
    };
    let started = Instant::now();
    let ran = loop {
        let mut cmd = Command::new("/sbin/mount");
        cmd.args(["-F", "-t", "proj"])
            .arg(mount_url(&service, &opts.volname))
            .arg(&mountpoint);
        let ran = run_capture(&mut cmd, MOUNT_DEADLINE);
        match &ran {
            Ok(out)
                if !out.success
                    && not_registered_yet(&out.stderr)
                    && started.elapsed() < REGISTER_WAIT =>
            {
                thread::sleep(REGISTER_POLL);
            }
            _ => break ran,
        }
    };
    if let Ok(out) = &ran
        && out.success
    {
        match rx.recv_timeout(HANDOFF_WAIT) {
            Ok(Ok(serving)) => {
                let _ = hello.join();
                return Ok(BackgroundSession::native(serving, mountpoint));
            }
            Ok(Err(e)) => {
                let _ = hello.join();
                return Err(e);
            }
            Err(_) => {}
        }
    }
    cancel.store(true, Ordering::Release);
    let _ = hello.join();
    discard(&rx);
    Err(match ran {
        Ok(out) if out.success => {
            io::Error::other("the mount finished but the proj file system module never connected")
        }
        Ok(out) => mount_error(&out.stderr, installed(), out.code),
        Err(e) => e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("proj-fskit-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn app_in(root: &Path, with_module: bool) -> PathBuf {
        let app = root.join("Proj.app");
        let dir = if with_module {
            app.join(APPEX)
        } else {
            app.join("Contents/MacOS")
        };
        std::fs::create_dir_all(dir).unwrap();
        app
    }

    #[test]
    fn the_app_is_found_in_the_user_folder_first_and_only_with_its_extension() {
        let home = scratch("home");
        let system = scratch("system");
        std::fs::create_dir_all(home.join("Applications")).unwrap();
        assert_eq!(find_app(Some(&home), &system), None);
        let sys_app = app_in(&system, true);
        assert_eq!(find_app(Some(&home), &system), Some(sys_app.clone()));
        assert_eq!(find_app(None, &system), Some(sys_app));
        let bare = app_in(&home.join("Applications"), false);
        assert!(bare.is_dir());
        assert_eq!(
            find_app(Some(&home), &system).unwrap().parent(),
            Some(system.as_path())
        );
        let user_app = app_in(&home.join("Applications"), true);
        assert_eq!(find_app(Some(&home), &system), Some(user_app));
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&system);
    }

    #[test]
    fn only_an_unknown_file_system_name_is_retried() {
        assert!(not_registered_yet(
            "mount: File system named proj not found\n"
        ));
        assert!(!not_registered_yet("mount: proj is disabled"));
        assert!(!not_registered_yet("mount: /x: No such file or directory"));
        assert!(!not_registered_yet(""));
    }

    #[test]
    fn the_status_word_is_read_loosely() {
        assert_eq!(parse_status("enabled\n"), Status::Enabled);
        assert_eq!(parse_status("Enabled"), Status::Enabled);
        assert_eq!(parse_status("disabled\n"), Status::Disabled);
        assert_eq!(parse_status("not enabled"), Status::Disabled);
        assert_eq!(parse_status("missing"), Status::Missing);
        assert_eq!(parse_status(""), Status::Disabled);
        assert_eq!(parse_status("???"), Status::Disabled);
    }

    #[test]
    fn service_names_are_prefixed_32_hex_and_unique() {
        let a = service_name().unwrap();
        let b = service_name().unwrap();
        assert_ne!(a, b);
        let hexpart = a.strip_prefix("H2X57PJPJ6.app.coretools.proj.m").unwrap();
        assert_eq!(hexpart.len(), 32);
        assert!(
            hexpart
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        );
    }

    #[test]
    fn the_mount_url_names_the_service_and_encodes_the_volume() {
        assert_eq!(
            mount_url("svc", "my proj/é"),
            "proj://mach/svc?v=my%20proj%2F%C3%A9"
        );
        assert_eq!(mount_url("svc", ""), "proj://mach/svc?v=proj");
        assert_eq!(percent_encode("a-b.c_d~e"), "a-b.c_d~e");
        assert_eq!(percent_encode("a&b=c"), "a%26b%3Dc");
    }

    #[test]
    fn mount_failures_say_how_to_fix_them() {
        let e = mount_error(
            "mount: Module app.coretools.proj.fskit is disabled\n",
            true,
            Some(1),
        );
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        let s = e.to_string();
        assert!(s.contains("Login Items & Extensions > File System Extensions"));
        assert!(s.contains("open ~/Applications/Proj.app"));
        let e = mount_error("mount: unknown file system type", false, Some(1));
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("scripts/macos-app.sh --install"));
        assert_eq!(
            mount_error("boom\n", true, Some(1)).to_string(),
            "mount failed: boom"
        );
        assert!(
            mount_error("", true, Some(7))
                .to_string()
                .contains("status 7")
        );
        assert!(mount_error("", true, None).to_string().contains("signal"));
    }

    #[test]
    fn a_captured_command_reports_output_failure_and_timeout() {
        let ok = run_capture(
            Command::new("sh").args(["-c", "echo out; echo err >&2"]),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(ok.success);
        assert_eq!((ok.stdout.trim(), ok.stderr.trim()), ("out", "err"));
        let bad = run_capture(
            Command::new("sh").args(["-c", "exit 3"]),
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!((bad.success, bad.code), (false, Some(3)));
        let slow = run_capture(Command::new("sleep").arg("30"), Duration::from_millis(100));
        assert_eq!(slow.err().map(|e| e.kind()), Some(io::ErrorKind::TimedOut));
        assert!(
            run_capture(
                &mut Command::new("proj-no-such-program"),
                Duration::from_secs(1)
            )
            .is_err()
        );
    }
}
