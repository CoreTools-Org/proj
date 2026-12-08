// the macfuse mount: backend choice, finding a proj mount in the mount table, and removing a dead one
use super::{
    fs::{Core, GuestFs, IO_MAX},
    fuse::{Backend, BackgroundSession, MountOpts, mount},
    wipe,
};
use crate::{
    settings::{self, MacBackend},
    sys::macos::{fskit, fuse3},
};
use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

// the longest a macfuse kernel accepts; handler waits scale with file size and can pass it, a mount that stalls that long is dead
const DAEMON_TIMEOUT_S: u32 = 600;
const UNMOUNT_DEADLINE: Duration = Duration::from_secs(10);
const FS_NAMES: [&str; 4] = ["macfuse", "fskit", "osxfuse", "proj"];

// the backends to try; auto never touches macfuse while proj's own module is installed, since a macfuse mount can prompt to enable its extensions
fn backend_order(pref: MacBackend, native_installed: bool, macfuse_loads: bool) -> Vec<Backend> {
    match pref {
        MacBackend::Auto if native_installed => vec![Backend::Native],
        MacBackend::Auto if macfuse_loads => vec![Backend::FsKit],
        MacBackend::Auto => Vec::new(),
        MacBackend::Native => vec![Backend::Native],
        MacBackend::FsKit => vec![Backend::FsKit],
    }
}

pub fn attach(
    core: &Arc<Core>,
    at: &Path,
    volname: &str,
    allow_other: bool,
) -> io::Result<BackgroundSession> {
    let opts = MountOpts {
        volname: volname.to_owned(),
        allow_other,
        daemon_timeout: DAEMON_TIMEOUT_S,
        iosize: IO_MAX,
    };
    let pref = settings::macos_backend();
    let native = fskit::installed();
    // macfuse is only loaded when it is the backend in play
    let macfuse_loads = match pref {
        MacBackend::Auto if !native => Some(fuse3::probe()),
        _ => None,
    };
    if let Some(Err(e)) = macfuse_loads {
        return Err(fskit::probe().err().unwrap_or(e));
    }
    let mut failed: Vec<(Backend, io::Error)> = Vec::new();
    for b in backend_order(pref, native, macfuse_loads.is_some()) {
        match mount(GuestFs::new(core.clone()), at, &opts, b) {
            Ok(bg) => return Ok(bg),
            Err(e) => failed.push((b, e)),
        }
    }
    Err(match failed.as_slice() {
        [(b, one)] if pref != MacBackend::Auto => io::Error::new(
            one.kind(),
            format!(
                "the {} mount failed ({one}); mount.macos_backend is set to {} in the config file",
                label(*b),
                pref.word()
            ),
        ),
        _ => failure(&failed),
    })
}

fn label(b: Backend) -> &'static str {
    match b {
        Backend::Native => "proj module",
        Backend::FsKit => "FSKit",
    }
}

// every attempted backend and why it failed
fn failure(failed: &[(Backend, io::Error)]) -> io::Error {
    let each: Vec<String> = failed
        .iter()
        .map(|(b, e)| format!("the {} mount failed ({e})", label(*b)))
        .collect();
    io::Error::other(each.join("; "))
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    from: String,
    on: PathBuf,
    fstype: String,
}

// one line of mount(8): `from on /path (fstype, option, ...)`
fn parse_line(l: &str) -> Option<Entry> {
    let (from, rest) = l.split_once(" on ")?;
    let (on, opts) = rest.rsplit_once(" (")?;
    let fstype = opts.trim_end_matches(')').split(',').next()?.trim();
    Some(Entry {
        from: from.to_owned(),
        on: PathBuf::from(on),
        fstype: fstype.to_owned(),
    })
}

fn fuse_type(name: &str) -> bool {
    let ty = name.to_ascii_lowercase();
    FS_NAMES.iter().any(|n| ty.contains(n))
}

fn is_proj(e: &Entry, at: &Path) -> bool {
    e.on == at && e.from.starts_with("proj") && fuse_type(&e.fstype)
}

fn fstype_of(st: &rustix::fs::StatFs) -> String {
    let raw: Vec<u8> = st
        .f_fstypename
        .iter()
        .map(|&c| c as u8)
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8_lossy(&raw).into_owned()
}

// the path shows the volume once its type is a fuse one or its device is no longer the one it had before the mount
pub(super) fn shows_volume(fstype: &str, dev: u64, before: Option<u64>) -> bool {
    fuse_type(fstype) || before.is_some_and(|b| b != dev)
}

// statfs on the path itself holds before the mount table lists the mount
pub(super) fn volume_dev(at: &Path, before: Option<u64>) -> Option<u64> {
    let dev = wipe::device_of(at)?;
    let st = rustix::fs::statfs(at).ok()?;
    shows_volume(&fstype_of(&st), dev, before).then_some(dev)
}

// the kernel resolves symlinks in a mount point, so the table names it by its real path; the leaf may be dead
fn real(at: &Path) -> PathBuf {
    match (at.parent(), at.file_name()) {
        (Some(dir), Some(leaf)) => std::fs::canonicalize(dir)
            .map(|d| d.join(leaf))
            .unwrap_or_else(|_| at.to_path_buf()),
        _ => at.to_path_buf(),
    }
}

// mount(8) lists without a per-filesystem call, so a mount whose daemon is gone cannot stall it
fn proj_mounted_at(at: &Path) -> bool {
    let Ok(out) = Command::new("/sbin/mount").stdin(Stdio::null()).output() else {
        return false;
    };
    let at = real(at);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(parse_line)
        .any(|e| is_proj(&e, &at))
}

fn run_bounded(program: &str, args: &[&OsStr]) -> bool {
    let spawned = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return false;
    };
    let end = Instant::now() + UNMOUNT_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < end => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

// true once nothing proj is mounted there any more
pub fn force_unmount(at: &Path) -> bool {
    let path = at.as_os_str();
    run_bounded(
        "diskutil",
        &[OsStr::new("unmount"), OsStr::new("force"), path],
    );
    if !proj_mounted_at(at) {
        return true;
    }
    run_bounded("umount", &[OsStr::new("-f"), path]);
    !proj_mounted_at(at)
}

fn dead(errno: i32) -> bool {
    errno == libc::ENOTCONN || errno == libc::ENXIO
}

// only a proj mount is touched, since ENXIO also means a vanished disk
pub fn clear_stale(at: &Path) {
    if !proj_mounted_at(at) {
        return;
    }
    let gone = std::fs::metadata(at).is_err_and(|e| e.raw_os_error().is_some_and(dead))
        || rustix::fs::statfs(at).is_err_and(|e| dead(e.raw_os_error()));
    if gone {
        force_unmount(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_line_splits_into_source_path_and_type() {
        let e = parse_line(
            "proj@macfuse0 on /private/tmp/proj (macfuse, nodev, nosuid, mounted by me)",
        )
        .unwrap();
        assert_eq!(e.from, "proj@macfuse0");
        assert_eq!(e.on, Path::new("/private/tmp/proj"));
        assert_eq!(e.fstype, "macfuse");
    }

    #[test]
    fn a_path_with_spaces_and_parentheses_stays_whole() {
        let e = parse_line("proj on /Volumes/my proj (x) (fskit, nobrowse)").unwrap();
        assert_eq!(e.on, Path::new("/Volumes/my proj (x)"));
        assert_eq!(e.fstype, "fskit");
    }

    #[test]
    fn lines_that_are_not_mounts_are_skipped() {
        assert!(parse_line("").is_none());
        assert!(parse_line("map auto_home on /System/Volumes/Data/home").is_none());
    }

    #[test]
    fn only_a_proj_fuse_mount_at_the_path_counts() {
        let at = Path::new("/private/tmp/proj");
        let line = |s| parse_line(s).unwrap();
        assert!(is_proj(
            &line("proj@macfuse0 on /private/tmp/proj (macfuse, nodev)"),
            at
        ));
        assert!(is_proj(
            &line("proj on /private/tmp/proj (FSKit, nodev)"),
            at
        ));
        assert!(!is_proj(
            &line("sshfs@macfuse1 on /private/tmp/proj (macfuse)"),
            at
        ));
        assert!(!is_proj(
            &line("proj@macfuse0 on /private/tmp/other (macfuse)"),
            at
        ));
        assert!(!is_proj(
            &line("proj on /private/tmp/proj (apfs, local)"),
            at
        ));
    }

    #[test]
    fn a_path_shows_the_volume_by_its_type_or_by_a_new_device() {
        assert!(shows_volume("macfuse", 7, Some(7)));
        assert!(shows_volume("FSKit", 7, None));
        assert!(shows_volume("apfs", 8, Some(7)));
        assert!(!shows_volume("apfs", 7, Some(7)));
        assert!(!shows_volume("apfs", 7, None));
    }

    #[test]
    fn a_directory_that_is_not_a_mount_never_shows_a_volume() {
        let tmp = std::env::temp_dir();
        let dev = wipe::device_of(&tmp).unwrap();
        assert_eq!(volume_dev(&tmp, Some(dev)), None);
        assert_eq!(volume_dev(&tmp, Some(dev ^ 1)), Some(dev));
        assert_eq!(
            volume_dev(Path::new("/proj-no-such-mount-point"), None),
            None
        );
    }

    #[test]
    fn the_filesystem_type_is_read_up_to_its_terminator() {
        let ty = fstype_of(&rustix::fs::statfs("/").unwrap());
        assert!(!ty.is_empty() && ty.bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[test]
    fn a_mount_point_is_compared_by_its_real_parent() {
        let tmp = std::env::temp_dir();
        let want = std::fs::canonicalize(&tmp)
            .unwrap()
            .join("proj-no-such-mount");
        assert_eq!(real(&tmp.join("proj-no-such-mount")), want);
        assert_eq!(real(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn nothing_is_mounted_at_a_made_up_path() {
        assert!(!proj_mounted_at(Path::new("/proj-no-such-mount-point")));
    }

    #[test]
    fn both_dead_mount_errors_are_recognised() {
        assert!(dead(libc::ENOTCONN) && dead(libc::ENXIO));
        assert!(!dead(libc::ENOENT) && !dead(libc::ETIMEDOUT));
    }

    #[test]
    fn failed_mounts_name_every_attempted_backend_and_its_cause() {
        let e = failure(&[
            (Backend::Native, io::Error::other("one")),
            (Backend::FsKit, io::Error::other("two")),
        ]);
        let s = e.to_string();
        assert!(s.contains("proj module") && s.contains("(one)"));
        assert!(s.contains("FSKit") && s.contains("(two)"));
        let s = failure(&[(Backend::FsKit, io::Error::other("x"))]).to_string();
        assert!(s.contains("FSKit") && !s.contains("proj module"));
    }

    #[test]
    fn auto_uses_native_alone_when_installed_and_macfuse_only_without_it() {
        use Backend::{FsKit, Native};
        let auto = |native, macfuse| backend_order(MacBackend::Auto, native, macfuse);
        assert_eq!(auto(true, true), [Native]);
        assert_eq!(auto(true, false), [Native]);
        assert_eq!(auto(false, true), [FsKit]);
        assert!(auto(false, false).is_empty());
    }

    #[test]
    fn a_forced_backend_is_the_only_one_tried_whatever_is_installed() {
        for (native, macfuse) in [(true, true), (true, false), (false, true), (false, false)] {
            let forced = |pref| backend_order(pref, native, macfuse);
            assert_eq!(forced(MacBackend::Native), [Backend::Native]);
            assert_eq!(forced(MacBackend::FsKit), [Backend::FsKit]);
        }
    }

    #[test]
    fn the_native_mount_is_recognised_by_its_url_source_and_type() {
        let at = Path::new("/private/tmp/proj");
        let line = "proj://mach/H2X57PJPJ6.app.coretools.proj.m00112233445566778899aabbccddeeff?v=my%20proj on /private/tmp/proj (proj, nodev, nosuid, mounted by me)";
        let e = parse_line(line).unwrap();
        assert_eq!(
            e.from,
            "proj://mach/H2X57PJPJ6.app.coretools.proj.m00112233445566778899aabbccddeeff?v=my%20proj"
        );
        assert_eq!(e.fstype, "proj");
        assert!(is_proj(&e, at));
        assert!(!is_proj(&e, Path::new("/private/tmp/other")));
        let other = parse_line("other://x on /private/tmp/proj (proj)").unwrap();
        assert!(!is_proj(&other, at));
        assert!(shows_volume("proj", 7, Some(7)));
    }

    #[test]
    fn a_bounded_run_reports_success_failure_and_a_missing_program() {
        assert!(run_bounded("true", &[]));
        assert!(!run_bounded("false", &[]));
        assert!(!run_bounded("proj-no-such-program", &[]));
    }
}
