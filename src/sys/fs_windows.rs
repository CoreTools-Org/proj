use super::{
    Swap,
    fd::{AsFd, BorrowedFd, OwnedFd},
    invalid, key_size, same_version,
    windows::{
        fs::{self as wfs, AtFlags, Errno, Mode, OFlags, RenameFlags},
        nt::{self, Create},
    },
};
use crate::{
    index::tree::StatKey,
    proto::{NAME_MAX, RelPath, path::TMP_PREFIX},
};
use std::io;
use windows_sys::{
    Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT},
    Win32::{
        Storage::FileSystem::{
            DELETE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_READ_EA, FILE_SHARE_DELETE,
            FILE_SHARE_READ, SYNCHRONIZE,
        },
        System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN},
    },
};

const COPY_BUF: usize = 1 << 20;

// a guarded swap moves the destination aside and then lands the source, so the watcher sees it named twice
pub const SWAP_MOVES: u8 = 2;

// the temp name a guarded swap gives the displaced destination; the committer never knows it in advance
pub(crate) const ASIDE: &str = "aside";

pub(crate) fn check_component(c: &str) -> io::Result<()> {
    if c.len() > NAME_MAX || !wfs::valid_name(c) {
        return Err(invalid("path component is not a plain name"));
    }
    Ok(())
}

pub fn open_beneath(root: BorrowedFd<'_>, p: &RelPath, flags: OFlags) -> io::Result<OwnedFd> {
    open_beneath_mode(root, p, flags, Mode::from_bits_truncate(0o666))
}

// nt resolves links in every component but the last, so the path is walked one nofollow open at a time
pub fn open_beneath_mode(
    root: BorrowedFd<'_>,
    p: &RelPath,
    flags: OFlags,
    mode: Mode,
) -> io::Result<OwnedFd> {
    open_walk(root, p.as_str(), flags, mode)
}

pub(crate) fn open_walk(
    root: BorrowedFd<'_>,
    p: &str,
    flags: OFlags,
    mode: Mode,
) -> io::Result<OwnedFd> {
    if p.is_empty() {
        return Ok(wfs::openat(root, ".", flags, mode)?);
    }
    let (parent, last) = p.rsplit_once('/').unwrap_or(("", p));
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW;
    let mut cur: Option<OwnedFd> = None;
    if !parent.is_empty() {
        for c in parent.split('/') {
            check_component(c)?;
            let base = cur.as_ref().map_or(root, |f| f.as_fd());
            cur = Some(wfs::openat(base, c, dir_flags, Mode::empty())?);
        }
    }
    check_component(last)?;
    let base = cur.as_ref().map_or(root, |f| f.as_fd());
    Ok(wfs::openat(base, last, flags | OFlags::NOFOLLOW, mode)?)
}

pub fn rename_noreplace(dir: BorrowedFd<'_>, from: &str, to: &str) -> io::Result<()> {
    check_component(from)?;
    check_component(to)?;
    Ok(wfs::renameat_with(
        dir,
        from,
        dir,
        to,
        RenameFlags::NOREPLACE,
    )?)
}

// a handle that reads but lets no one else write is taken, with delete access so it can be moved aside by itself
fn hold_unwritten(dir: BorrowedFd<'_>, name: &str) -> Result<OwnedFd, Errno> {
    wfs::guard_name(dir, name, Errno::NOENT)?;
    nt::create(
        dir,
        &nt::wide(name),
        &Create {
            access: DELETE | FILE_READ_DATA | FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE,
            attrs: 0,
            share: FILE_SHARE_READ | FILE_SHARE_DELETE,
            disposition: FILE_OPEN,
            options: FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE,
        },
    )
}

// moves `from` over `to` only while `to` is still the version `expect` describes; false leaves `from` in place
fn replace_if_unchanged(
    from_dir: BorrowedFd<'_>,
    from: &str,
    to_dir: BorrowedFd<'_>,
    to: &str,
    expect: &StatKey,
) -> io::Result<bool> {
    check_component(from)?;
    check_component(to)?;
    wfs::guard_name(from_dir, from, Errno::NOENT)?;
    // while the guard is open no writer can open the destination, and an open writer makes the guard fail
    let guard = match hold_unwritten(to_dir, to) {
        Ok(g) => g,
        Err(Errno::BUSY) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !stat_key(guard.as_fd()).is_ok_and(|now| same_version(&now, expect)) {
        return Ok(false);
    }
    let src = nt::create(
        from_dir,
        &nt::wide(from),
        &Create {
            access: DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            attrs: 0,
            share: nt::SHARE_ALL,
            disposition: FILE_OPEN,
            options: FILE_OPEN_REPARSE_POINT,
        },
    )?;
    displace(guard, src, to_dir, to, expect)
}

// the guard handle is renamed aside first, so `to` is vacated atomically and a save that landed after the version
// check can no longer be overwritten
fn displace(
    guard: OwnedFd,
    src: OwnedFd,
    to_dir: BorrowedFd<'_>,
    to: &str,
    expect: &StatKey,
) -> io::Result<bool> {
    let mut r = [0u8; 8];
    getrandom::fill(&mut r).map_err(|_| io::Error::other("system random source failed"))?;
    let aside = format!("{TMP_PREFIX}{ASIDE}{:016x}", u64::from_le_bytes(r));
    if let Err(e) = wfs::rename_handle(guard.as_fd(), to_dir, &aside, false) {
        let unchanged = stat_key_at(to_dir, to).is_ok_and(|now| same_version(&now, expect));
        return if unchanged && e != Errno::BUSY {
            Err(e.into())
        } else {
            Ok(false)
        };
    }
    land(guard, src, to_dir, to)
}

// the displaced version is dropped once `src` takes its name, or when a newer save already holds it
fn land(guard: OwnedFd, src: OwnedFd, to_dir: BorrowedFd<'_>, to: &str) -> io::Result<bool> {
    match wfs::rename_handle(src.as_fd(), to_dir, to, false) {
        Ok(()) => {
            let _ = wfs::delete_by_handle(guard.as_fd());
            Ok(true)
        }
        Err(Errno::EXIST) => {
            let _ = wfs::delete_by_handle(guard.as_fd());
            Ok(false)
        }
        Err(e) => {
            let _ = wfs::rename_handle(guard.as_fd(), to_dir, to, false);
            Err(e.into())
        }
    }
}

pub fn exchange_checked(
    dir: BorrowedFd<'_>,
    tmp: &str,
    dest: &str,
    _old: BorrowedFd<'_>,
    k1: &StatKey,
) -> io::Result<Swap> {
    if replace_if_unchanged(dir, tmp, dir, dest, k1)? {
        return Ok(Swap::Committed);
    }
    wfs::unlinkat(dir, tmp, AtFlags::empty())?;
    Ok(Swap::Raced)
}

pub fn move_over_checked(
    from_dir: BorrowedFd<'_>,
    from: &str,
    to_dir: BorrowedFd<'_>,
    to: &str,
    _old: BorrowedFd<'_>,
    expect: &StatKey,
) -> io::Result<bool> {
    replace_if_unchanged(from_dir, from, to_dir, to, expect)
}

pub fn fsync(fd: BorrowedFd<'_>) -> io::Result<()> {
    Ok(wfs::fsync(fd)?)
}

pub fn fdatasync(fd: BorrowedFd<'_>) -> io::Result<()> {
    Ok(wfs::fdatasync(fd)?)
}

// FlushFileBuffers reaches the media on ntfs, so there is no stronger flush to ask for
pub fn full_fsync(fd: BorrowedFd<'_>) -> io::Result<()> {
    fsync(fd)
}

fn key_of(s: &wfs::Stat) -> StatKey {
    StatKey {
        dev: s.dev,
        ino: s.ino,
        size: key_size(s.mode, s.size),
        mtime_ns: s.mtime,
        ctime_ns: s.ctime,
        mode: s.mode,
    }
}

pub fn stat_key(fd: BorrowedFd<'_>) -> io::Result<StatKey> {
    Ok(key_of(&wfs::fstat_raw(fd)?))
}

pub fn stat_key_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<StatKey> {
    check_component(name)?;
    Ok(key_of(&wfs::statat_raw(dir, name)?))
}

pub fn clone_or_copy(src: BorrowedFd<'_>, dst: BorrowedFd<'_>) -> io::Result<()> {
    copy_rw(src, dst)
}

pub(crate) fn copy_rw(src: BorrowedFd<'_>, dst: BorrowedFd<'_>) -> io::Result<()> {
    let mut buf = vec![0u8; COPY_BUF];
    let mut off = 0u64;
    loop {
        let n = wfs::pread(src, &mut buf[..], off)?;
        if n == 0 {
            break;
        }
        let mut done = 0;
        while done < n {
            match wfs::pwrite(dst, &buf[done..n], off + done as u64)? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                w => done += w,
            }
        }
        off += n as u64;
    }
    Ok(wfs::ftruncate(dst, off)?)
}

pub fn clone_at(
    src_dir: BorrowedFd<'_>,
    src: &str,
    dst_dir: BorrowedFd<'_>,
    dst: &str,
) -> io::Result<()> {
    check_component(src)?;
    check_component(dst)?;
    let s = wfs::openat(
        src_dir,
        src,
        OFlags::RDONLY | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let perm = stat_key(s.as_fd())?.mode & 0o7777;
    let d = wfs::openat(
        dst_dir,
        dst,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
        Mode::from_bits_truncate(perm),
    )?;
    let res = clone_or_copy(s.as_fd(), d.as_fd())
        .and_then(|()| Ok(wfs::fchmod(d.as_fd(), Mode::from_bits_truncate(perm))?));
    if let Err(e) = res {
        drop(d);
        let _ = wfs::unlinkat(dst_dir, dst, AtFlags::empty());
        return Err(e);
    }
    Ok(())
}

// background mode lowers both cpu and io priority, for the calling thread alone
pub fn lower_thread_priority() {
    // safety: the pseudo handle names the calling thread and the call only changes its scheduling.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

// (case_fold, norm_fold) of the volume holding dir, learned from an internal probe name that is removed again
pub fn probe_fold(dir: BorrowedFd<'_>) -> io::Result<(bool, bool)> {
    let mut r = [0u8; 8];
    getrandom::fill(&mut r).map_err(|_| io::Error::other("system random source failed"))?;
    let name = format!("{TMP_PREFIX}fold{:016x}\u{e9}", u64::from_le_bytes(r));
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
    drop(wfs::openat(
        dir,
        name.as_str(),
        flags,
        Mode::from_bits_truncate(0o600),
    )?);
    let case = stat_key_at(dir, &name.to_uppercase()).is_ok();
    let norm = stat_key_at(dir, &name.replace('\u{e9}', "e\u{301}")).is_ok();
    let _ = wfs::unlinkat(dir, name.as_str(), AtFlags::empty());
    Ok((case, norm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{
        S_IFMT, S_IFREG, kind_of_mode, read_dir_plus, same_bytes,
        windows::fs::{fchmod, symlinkat},
    };
    use std::{fs, io::Write, os::windows::fs::FileTypeExt, path::PathBuf};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn tmp(tag: &str) -> Tmp {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "proj-sys-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(crate::sys::paths::canonicalize(&p).unwrap())
    }
    fn open_dir(p: &std::path::Path) -> OwnedFd {
        wfs::open(p, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap()
    }
    fn rel(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    #[test]
    fn utimensat_stamps_the_link_or_its_target_as_asked() {
        let t = tmp("utimes");
        fs::write(t.0.join("file"), b"x").unwrap();
        let d = open_dir(&t.0);
        symlinkat("file", d.as_fd(), "link").unwrap();
        let at = |sec: i64| wfs::Timestamps {
            last_access: wfs::Timespec {
                tv_sec: sec,
                tv_nsec: 0,
            },
            last_modification: wfs::Timespec {
                tv_sec: sec,
                tv_nsec: 0,
            },
        };
        let mtime = |follow: bool| {
            let m = if follow {
                fs::metadata(t.0.join("link"))
            } else {
                fs::symlink_metadata(t.0.join("link"))
            };
            m.unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        wfs::utimensat(
            d.as_fd(),
            "link",
            &at(1_600_000_000),
            wfs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
        assert_eq!(mtime(false), 1_600_000_000);
        assert_ne!(mtime(true), 1_600_000_000);
        wfs::utimensat(d.as_fd(), "link", &at(1_500_000_000), wfs::AtFlags::empty()).unwrap();
        assert_eq!(mtime(true), 1_500_000_000);
        assert_eq!(mtime(false), 1_600_000_000);
    }

    #[test]
    fn symlinks_are_created_and_read_back() {
        let t = tmp("link");
        fs::create_dir(t.0.join("real")).unwrap();
        fs::write(t.0.join("real/file"), b"ok").unwrap();
        let d = open_dir(&t.0);
        symlinkat("real/file", d.as_fd(), "flink").unwrap();
        symlinkat("real", d.as_fd(), "dlink").unwrap();
        assert_eq!(
            wfs::readlinkat(d.as_fd(), "flink", Vec::new())
                .unwrap()
                .to_str()
                .unwrap(),
            "real/file"
        );
        assert_eq!(
            wfs::readlinkat(d.as_fd(), "dlink", Vec::new())
                .unwrap()
                .to_str()
                .unwrap(),
            "real"
        );
        assert_eq!(fs::read(t.0.join("flink")).unwrap(), b"ok");
        assert!(fs::metadata(t.0.join("dlink")).unwrap().is_dir());
        for n in ["flink", "dlink"] {
            assert_eq!(
                kind_of_mode(stat_key_at(d.as_fd(), n).unwrap().mode),
                Some(crate::proto::Kind::Symlink)
            );
        }
        wfs::unlinkat(d.as_fd(), "dlink", AtFlags::empty()).unwrap();
        assert!(t.0.join("real/file").exists());
    }

    #[test]
    fn link_kind_follows_the_target_resolved_beside_the_link() {
        let t = tmp("linkkind");
        fs::create_dir_all(t.0.join("shared")).unwrap();
        fs::create_dir_all(t.0.join("sub/inner")).unwrap();
        fs::write(t.0.join("sub/file"), b"x").unwrap();
        let d = open_dir(&t.0.join("sub"));
        let kind = |n: &str| {
            fs::symlink_metadata(t.0.join("sub").join(n))
                .unwrap()
                .file_type()
        };
        symlinkat("../shared", d.as_fd(), "up").unwrap();
        symlinkat("./inner/../inner", d.as_fd(), "same").unwrap();
        symlinkat("..", d.as_fd(), "parent").unwrap();
        symlinkat("file", d.as_fd(), "plain").unwrap();
        symlinkat("../missing", d.as_fd(), "dangling").unwrap();
        symlinkat(&format!("{}x", "../".repeat(40)), d.as_fd(), "above").unwrap();
        for n in ["up", "same", "parent"] {
            assert!(kind(n).is_symlink_dir(), "{n}");
        }
        for n in ["plain", "dangling", "above"] {
            assert!(kind(n).is_symlink_file(), "{n}");
        }
    }

    #[test]
    fn absolute_and_unc_targets_become_file_links_and_resolve_when_local() {
        let t = tmp("linkabs");
        let d = open_dir(&t.0);
        for target in [
            "//attacker.invalid/share/a",
            "\\\\attacker.invalid\\share\\a",
            "/x",
        ] {
            symlinkat(target, d.as_fd(), "remote").unwrap();
            let m = fs::symlink_metadata(t.0.join("remote"))
                .unwrap()
                .file_type();
            assert!(m.is_symlink_file(), "{target}");
            wfs::unlinkat(d.as_fd(), "remote", AtFlags::empty()).unwrap();
        }
        fs::create_dir(t.0.join("real")).unwrap();
        let plain =
            t.0.to_str()
                .unwrap()
                .trim_start_matches(r"\\?\")
                .replace('\\', "/");
        let abs = format!("{plain}/real");
        symlinkat(&abs, d.as_fd(), "local").unwrap();
        assert_eq!(
            wfs::readlinkat(d.as_fd(), "local", Vec::new())
                .unwrap()
                .to_str()
                .unwrap(),
            abs
        );
        assert!(fs::metadata(t.0.join("local")).unwrap().is_dir());
    }

    #[test]
    fn open_beneath_refuses_symlink_escape_and_dotdot() {
        let t = tmp("beneath");
        let outside = tmp("outside");
        fs::create_dir(t.0.join("real")).unwrap();
        fs::write(t.0.join("real/file"), b"ok").unwrap();
        fs::write(outside.0.join("secret"), b"no").unwrap();
        let root = open_dir(&t.0);
        let r = root.as_fd();
        symlinkat("real", r, "dirlink").unwrap();
        symlinkat(outside.0.join("secret").to_str().unwrap(), r, "esc").unwrap();
        symlinkat(outside.0.to_str().unwrap(), r, "escdir").unwrap();

        assert!(open_beneath(r, &rel("real/file"), OFlags::RDONLY).is_ok());
        assert!(open_beneath(r, &RelPath::root(), OFlags::RDONLY | OFlags::DIRECTORY).is_ok());
        assert!(open_beneath(r, &rel("esc"), OFlags::RDONLY).is_err());
        assert!(open_beneath(r, &rel("escdir/secret"), OFlags::RDONLY).is_err());
        assert!(open_beneath(r, &rel("dirlink/file"), OFlags::RDONLY).is_err());
        assert!(open_beneath(r, &rel("escdir"), OFlags::RDONLY | OFlags::DIRECTORY).is_err());
        for bad in [
            "../x",
            "real/../real/file",
            "real//file",
            "./real/file",
            "real/.",
            "a:b",
            "real\\file",
        ] {
            let e = open_walk(r, bad, OFlags::RDONLY, Mode::empty()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    #[test]
    fn names_windows_cannot_hold_are_refused_before_reaching_ntfs() {
        let t = tmp("names");
        let d = open_dir(&t.0);
        for bad in [
            "a:b",
            "con",
            "NUL.txt",
            "com1",
            "trailing.",
            "trailing ",
            "q?",
            "lt<",
        ] {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
            assert!(
                wfs::openat(d.as_fd(), bad, flags, Mode::empty()).is_err(),
                "{bad}"
            );
        }
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn exchange_checked_commits_or_rolls_back() {
        let t = tmp("cas");
        let d = open_dir(&t.0);
        fs::write(t.0.join("dest"), b"old").unwrap();
        fs::write(t.0.join("tmp1"), b"new").unwrap();
        let old = wfs::openat(
            d.as_fd(),
            "dest",
            OFlags::RDONLY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .unwrap();
        let k1 = stat_key(old.as_fd()).unwrap();
        assert_eq!(
            exchange_checked(d.as_fd(), "tmp1", "dest", old.as_fd(), &k1).unwrap(),
            Swap::Committed
        );
        assert_eq!(fs::read(t.0.join("dest")).unwrap(), b"new");
        assert!(!t.0.join("tmp1").exists());
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 1);
        drop(old);

        fs::write(t.0.join("tmp2"), b"mine").unwrap();
        let old = wfs::openat(
            d.as_fd(),
            "dest",
            OFlags::RDONLY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .unwrap();
        let k1 = stat_key(old.as_fd()).unwrap();
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(t.0.join("dest"))
            .unwrap();
        f.write_all(b" plus a host write").unwrap();
        drop(f);
        assert_eq!(
            exchange_checked(d.as_fd(), "tmp2", "dest", old.as_fd(), &k1).unwrap(),
            Swap::Raced
        );
        assert_eq!(
            fs::read(t.0.join("dest")).unwrap(),
            b"new plus a host write"
        );
        assert!(!t.0.join("tmp2").exists());
    }

    #[test]
    fn a_writer_holding_the_destination_open_makes_the_swap_race() {
        let t = tmp("cas-open");
        let d = open_dir(&t.0);
        fs::write(t.0.join("dest"), b"old").unwrap();
        fs::write(t.0.join("tmp"), b"new").unwrap();
        let k1 = stat_key_at(d.as_fd(), "dest").unwrap();
        let writer = fs::OpenOptions::new()
            .write(true)
            .open(t.0.join("dest"))
            .unwrap();
        let old = wfs::openat(d.as_fd(), "dest", OFlags::RDONLY, Mode::empty()).unwrap();
        assert_eq!(
            exchange_checked(d.as_fd(), "tmp", "dest", old.as_fd(), &k1).unwrap(),
            Swap::Raced
        );
        drop(writer);
        assert_eq!(fs::read(t.0.join("dest")).unwrap(), b"old");
    }

    #[test]
    fn move_over_checked_replaces_only_the_expected_version() {
        let t = tmp("mov");
        let d = open_dir(&t.0);
        fs::write(t.0.join("a"), b"A").unwrap();
        fs::write(t.0.join("b"), b"B").unwrap();
        let old = wfs::openat(d.as_fd(), "b", OFlags::RDONLY, Mode::empty()).unwrap();
        let kb = stat_key(old.as_fd()).unwrap();
        assert!(move_over_checked(d.as_fd(), "a", d.as_fd(), "b", old.as_fd(), &kb).unwrap());
        assert_eq!(fs::read(t.0.join("b")).unwrap(), b"A");
        assert!(!t.0.join("a").exists());
        fs::write(t.0.join("c"), b"C").unwrap();
        assert!(!move_over_checked(d.as_fd(), "c", d.as_fd(), "b", old.as_fd(), &kb).unwrap());
        assert_eq!(fs::read(t.0.join("b")).unwrap(), b"A");
        assert_eq!(fs::read(t.0.join("c")).unwrap(), b"C");
    }

    #[test]
    fn a_save_landing_before_the_aside_rename_is_not_overwritten() {
        let t = tmp("cas-before");
        let d = open_dir(&t.0);
        fs::write(t.0.join("dest"), b"old").unwrap();
        fs::write(t.0.join("from"), b"ours").unwrap();
        let k = stat_key_at(d.as_fd(), "dest").unwrap();
        let guard = hold_unwritten(d.as_fd(), "dest").unwrap();
        fs::write(t.0.join("save"), b"editor").unwrap();
        wfs::renameat(d.as_fd(), "save", d.as_fd(), "dest").unwrap();
        let src = wfs::openat(d.as_fd(), "from", OFlags::RDONLY, Mode::empty()).unwrap();
        let src = wfs::reopen(src.as_fd(), DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0).unwrap();
        assert!(!displace(guard, src, d.as_fd(), "dest", &k).unwrap());
        assert_eq!(fs::read(t.0.join("dest")).unwrap(), b"editor");
        assert_eq!(fs::read(t.0.join("from")).unwrap(), b"ours");
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 2);
    }

    #[test]
    fn a_save_landing_after_the_aside_rename_wins_and_the_old_copy_is_dropped() {
        let t = tmp("cas-after");
        let d = open_dir(&t.0);
        fs::write(t.0.join("dest"), b"old").unwrap();
        fs::write(t.0.join("from"), b"ours").unwrap();
        let guard = hold_unwritten(d.as_fd(), "dest").unwrap();
        wfs::rename_handle(guard.as_fd(), d.as_fd(), "aside", false).unwrap();
        fs::write(t.0.join("dest"), b"editor").unwrap();
        let src = wfs::openat(d.as_fd(), "from", OFlags::RDONLY, Mode::empty()).unwrap();
        let src = wfs::reopen(src.as_fd(), DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0).unwrap();
        assert!(!land(guard, src, d.as_fd(), "dest").unwrap());
        assert_eq!(fs::read(t.0.join("dest")).unwrap(), b"editor");
        assert_eq!(fs::read(t.0.join("from")).unwrap(), b"ours");
        assert!(!t.0.join("aside").exists());
    }

    // the 8.3 alias ntfs generated for `p`, or None when the volume made none
    fn short_name(p: &std::path::Path) -> Option<String> {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = vec![0u16; 1024];
        // safety: w is nul-terminated and buf is writable for its length.
        let n =
            unsafe { GetShortPathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..n]);
        let last = full.rsplit('\\').next()?.to_owned();
        let long = p.file_name()?.to_str()?;
        (last.contains('~') && !last.eq_ignore_ascii_case(long)).then_some(last)
    }

    #[test]
    fn short_names_do_not_reach_guarded_entries() {
        let t = tmp("alias");
        fs::create_dir_all(t.0.join(".git/hooks")).unwrap();
        fs::write(t.0.join(".proj~x"), b"internal").unwrap();
        let (git, internal) = match (
            short_name(&t.0.join(".git")),
            short_name(&t.0.join(".proj~x")),
        ) {
            (Some(g), Some(i)) => (g, i),
            (g, i) => {
                eprintln!(
                    "skipped: no 8.3 short names on this volume (.git: {g:?}, .proj~x: {i:?})"
                );
                return;
            }
        };
        let d = open_dir(&t.0);
        let r = d.as_fd();
        let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
        assert!(open_walk(r, &format!("{git}/hooks/x"), create, Mode::empty()).is_err());
        assert!(!t.0.join(".git/hooks/x").exists());
        assert_eq!(
            wfs::unlinkat(r, &git, AtFlags::REMOVEDIR),
            Err(Errno::NOENT)
        );
        assert_eq!(wfs::unlinkat(r, &git, AtFlags::empty()), Err(Errno::NOENT));
        assert!(t.0.join(".git/hooks").is_dir());
        assert!(stat_key_at(r, &git).is_err());
        fs::write(t.0.join("f"), b"mine").unwrap();
        assert!(rename_noreplace(r, "f", &internal).is_err());
        assert!(wfs::renameat(r, "f", r, &internal).is_err());
        assert_eq!(fs::read(t.0.join(".proj~x")).unwrap(), b"internal");
        assert_eq!(fs::read(t.0.join("f")).unwrap(), b"mine");
        assert!(open_walk(r, ".GIT/hooks/x", create, Mode::empty()).is_ok());
        assert!(t.0.join(".git/hooks/x").exists());
        let plain = open_walk(r, "a~b", create, Mode::empty());
        assert!(plain.is_ok());
        assert!(stat_key_at(r, "a~b").is_ok());
    }

    #[test]
    fn posix_unlink_and_rename_work_on_open_files() {
        let t = tmp("posix");
        let d = open_dir(&t.0);
        fs::write(t.0.join("f"), b"x").unwrap();
        let held = fs::File::open(t.0.join("f")).unwrap();
        rename_noreplace(d.as_fd(), "f", "g").unwrap();
        wfs::unlinkat(d.as_fd(), "g", AtFlags::empty()).unwrap();
        assert!(!t.0.join("g").exists());
        drop(held);
        fs::write(t.0.join("h"), b"x").unwrap();
        fs::write(t.0.join("i"), b"y").unwrap();
        let e = rename_noreplace(d.as_fd(), "h", "i").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        fs::create_dir(t.0.join("full")).unwrap();
        fs::write(t.0.join("full/x"), b"").unwrap();
        assert_eq!(
            wfs::unlinkat(d.as_fd(), "full", AtFlags::REMOVEDIR),
            Err(Errno::NOTEMPTY)
        );
        assert_eq!(
            wfs::unlinkat(d.as_fd(), "full", AtFlags::empty()),
            Err(Errno::ISDIR)
        );
        fs::create_dir(t.0.join("empty")).unwrap();
        fs::create_dir(t.0.join("src")).unwrap();
        wfs::renameat(d.as_fd(), "src", d.as_fd(), "empty").unwrap();
        assert!(!t.0.join("src").exists() && t.0.join("empty").is_dir());
    }

    #[test]
    fn modes_survive_through_lxmod_and_the_readonly_attribute() {
        let t = tmp("mode");
        let d = open_dir(&t.0);
        fs::write(t.0.join("f"), b"x").unwrap();
        let fd = wfs::openat(
            d.as_fd(),
            "f",
            OFlags::RDONLY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .unwrap();
        assert_eq!(stat_key(fd.as_fd()).unwrap().mode, S_IFREG | 0o644);
        fchmod(fd.as_fd(), Mode::from_bits_truncate(0o755)).unwrap();
        assert_eq!(stat_key(fd.as_fd()).unwrap().mode, S_IFREG | 0o755);
        let mut ents = Vec::new();
        read_dir_plus(d.as_fd(), &mut ents).unwrap();
        assert_eq!(ents[0].stat, stat_key(fd.as_fd()).unwrap());
        fchmod(fd.as_fd(), Mode::from_bits_truncate(0o444)).unwrap();
        assert_eq!(stat_key(fd.as_fd()).unwrap().mode, S_IFREG | 0o444);
        assert!(
            fs::metadata(t.0.join("f"))
                .unwrap()
                .permissions()
                .readonly()
        );
        fchmod(fd.as_fd(), Mode::from_bits_truncate(0o644)).unwrap();
        assert_eq!(stat_key(fd.as_fd()).unwrap().mode & S_IFMT, S_IFREG);
        assert!(
            !fs::metadata(t.0.join("f"))
                .unwrap()
                .permissions()
                .readonly()
        );
    }

    #[test]
    fn stat_keys_from_a_listing_match_those_from_a_handle() {
        let t = tmp("keys");
        fs::create_dir(t.0.join("sub")).unwrap();
        for i in 0..300 {
            fs::write(t.0.join(format!("f{i:03}")), vec![b'a'; i]).unwrap();
        }
        fs::write(t.0.join(".proj~tmp"), b"internal").unwrap();
        let d = open_dir(&t.0);
        let mut ents = Vec::new();
        read_dir_plus(d.as_fd(), &mut ents).unwrap();
        assert_eq!(ents.len(), 301);
        for e in &ents {
            let k = stat_key_at(d.as_fd(), e.name.as_str()).unwrap();
            assert_eq!(e.stat, k, "{}", e.name.as_str());
            assert!(same_bytes(&e.stat, &k));
        }
    }

    #[test]
    fn clone_and_copy_match_source() {
        let t = tmp("clone");
        let data: Vec<u8> = (0..(3 * COPY_BUF + 17)).map(|i| (i % 251) as u8).collect();
        fs::write(t.0.join("src"), &data).unwrap();
        fs::write(t.0.join("dst"), vec![9u8; 5 * COPY_BUF]).unwrap();
        let d = open_dir(&t.0);
        let s = wfs::openat(d.as_fd(), "src", OFlags::RDONLY, Mode::empty()).unwrap();
        let o = wfs::openat(d.as_fd(), "dst", OFlags::RDWR, Mode::empty()).unwrap();
        clone_or_copy(s.as_fd(), o.as_fd()).unwrap();
        drop(o);
        assert_eq!(fs::read(t.0.join("dst")).unwrap(), data);
        clone_at(d.as_fd(), "src", d.as_fd(), "dst2").unwrap();
        assert_eq!(fs::read(t.0.join("dst2")).unwrap(), data);
        assert!(clone_at(d.as_fd(), "src", d.as_fd(), "dst2").is_err());
    }

    #[test]
    fn probe_fold_reports_ntfs_case_folding() {
        let t = tmp("fold");
        let d = open_dir(&t.0);
        assert_eq!(probe_fold(d.as_fd()).unwrap(), (true, false));
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 0);
    }
}
