// proj's own binding to winfsp's native user-mode api, shaped like the part of fuser 0.19 that the guest uses

mod ffi;
mod pad;
mod reply;
mod serve;
mod session;
mod types;

pub use ffi::version;
pub use pad::PadHandle;
pub use reply::{
    BackingId, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
};
pub use session::{BackgroundSession, Filesystem, Notifier, mount};
pub use types::{
    BsdFileFlags, CopyFileRangeFlags, Errno, FileAttr, FileHandle, FileType, FopenFlags,
    Generation, INodeNo, InitFlags, KernelConfig, LockOwner, OpenAccMode, OpenFlags, Owner,
    RenameFlags, Request, TimeOrNow, WriteFlags,
};

// loads the library without mounting, so a missing winfsp is reported before any mount work
pub fn probe() -> std::io::Result<()> {
    version().map(|_| ())
}

// a volume whose root lists one folder per project attached through the handle, and refuses anything else there
pub fn mount_padded(
    at: &std::path::Path,
    allow_other: bool,
) -> std::io::Result<(BackgroundSession, PadHandle)> {
    let pad = pad::Pad::new();
    let shared = pad.shared();
    let bg = mount(pad, at, allow_other)?;
    let handle = PadHandle::new(shared, bg.notifier());
    Ok((bg, handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsStr,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicI64, Ordering},
        },
        time::{Duration, SystemTime},
    };

    const HELLO: &[u8] = b"hello from winfsp\n";

    // inodes from here up only come from directory listings, so their lookups can be balanced exactly
    const LISTED: u64 = 100;
    const LISTED_COUNT: u64 = 2000;

    struct Tiny {
        owed: Arc<AtomicI64>,
        destroyed: Arc<AtomicBool>,
    }

    fn attr(ino: u64) -> FileAttr {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let (kind, size, perm) = match ino {
            1 => (FileType::Directory, 0, 0o755),
            _ => (FileType::RegularFile, HELLO.len() as u64, 0o644),
        };
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: 1,
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind,
            perm,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    impl Filesystem for Tiny {
        fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            if parent == INodeNo::ROOT && name == "hello.txt" {
                reply.entry(&Duration::ZERO, &attr(2), Generation(0));
            } else {
                reply.error(Errno::ENOENT);
            }
        }
        fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
            reply.attr(&Duration::ZERO, &attr(ino.0));
        }
        fn read(
            &self,
            _: &Request,
            _: INodeNo,
            _: FileHandle,
            offset: u64,
            size: u32,
            _: OpenFlags,
            _: Option<LockOwner>,
            reply: ReplyData,
        ) {
            let start = (offset as usize).min(HELLO.len());
            let end = (start + size as usize).min(HELLO.len());
            reply.data(&HELLO[start..end]);
        }
        fn forget(&self, _: &Request, ino: INodeNo, nlookup: u64) {
            if ino.0 >= LISTED {
                self.owed.fetch_sub(nlookup as i64, Ordering::SeqCst);
            }
        }
        fn destroy(&mut self) {
            self.destroyed.store(true, Ordering::SeqCst);
        }
        fn readdirplus(
            &self,
            _: &Request,
            _: INodeNo,
            _: FileHandle,
            offset: u64,
            mut reply: ReplyDirectoryPlus,
        ) {
            for k in offset..=LISTED_COUNT {
                let (ino, name) = if k == 0 {
                    (2, "hello.txt".to_owned())
                } else {
                    (LISTED + k, format!("f{k}"))
                };
                let full = reply.add(
                    INodeNo(ino),
                    k + 1,
                    name,
                    &Duration::ZERO,
                    &attr(ino),
                    Generation(0),
                );
                if full {
                    break;
                }
                if ino >= LISTED {
                    self.owed.fetch_add(1, Ordering::SeqCst);
                }
            }
            reply.ok();
        }
        fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
            reply.statfs(1 << 20, 1 << 19, 1 << 19, 0, 0, 4096, 255, 4096);
        }
    }

    #[test]
    fn a_tiny_filesystem_mounts_lists_and_reads() {
        if probe().is_err() {
            eprintln!("winfsp is not installed; skipping");
            return;
        }
        let at = std::env::temp_dir().join(format!("proj-fsp-{}", std::process::id()));
        let _ = std::fs::remove_dir(&at);
        let owed = Arc::new(AtomicI64::new(0));
        let destroyed = Arc::new(AtomicBool::new(false));
        let fs = Tiny {
            owed: owed.clone(),
            destroyed: destroyed.clone(),
        };
        let bg = mount(fs, &at, false).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&at)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len() as u64, LISTED_COUNT + 1);
        assert!(names.iter().any(|n| n == "hello.txt"));
        assert_eq!(std::fs::read(at.join("hello.txt")).unwrap(), HELLO);
        assert!(std::fs::metadata(at.join("missing")).is_err());
        let md = std::fs::metadata(at.join("hello.txt")).unwrap();
        assert_eq!(md.len(), HELLO.len() as u64);
        bg.unmount().unwrap();
        assert!(!at.exists());
        assert!(destroyed.load(Ordering::SeqCst), "destroy runs at unmount");
        assert_eq!(
            owed.load(Ordering::SeqCst),
            0,
            "every listed lookup is forgotten"
        );
    }

    fn tiny() -> (Tiny, Arc<AtomicI64>, Arc<AtomicBool>) {
        let owed = Arc::new(AtomicI64::new(0));
        let destroyed = Arc::new(AtomicBool::new(false));
        let fs = Tiny {
            owed: owed.clone(),
            destroyed: destroyed.clone(),
        };
        (fs, owed, destroyed)
    }

    fn names_in(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    // windows learns of a detach through a change notification, so the view catches up shortly after
    fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(std::time::Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn denied(r: std::io::Result<()>) -> bool {
        matches!(r, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
    }

    #[test]
    fn a_padded_volume_lists_its_projects_and_keeps_them_apart() {
        if probe().is_err() {
            eprintln!("winfsp is not installed; skipping");
            return;
        }
        let at = std::env::temp_dir().join(format!("proj-fsp-pad-{}", std::process::id()));
        let _ = std::fs::remove_dir(&at);
        let (a, a_owed, a_done) = tiny();
        let (b, b_owed, b_done) = tiny();
        let (bg, pad) = mount_padded(&at, false).unwrap();
        let (sa, fa, _) = pad.attach("a", Box::new(a)).unwrap();
        let (_, fb, _) = pad.attach("b", Box::new(b)).unwrap();
        assert_eq!((fa.as_str(), fb.as_str()), ("a", "b"));
        assert_eq!(names_in(&at), ["a", "b"]);
        assert_eq!(
            std::fs::read(at.join("a").join("hello.txt")).unwrap(),
            HELLO
        );
        assert_eq!(
            std::fs::read(at.join("B").join("hello.txt")).unwrap(),
            HELLO,
            "project folders are found in any case"
        );
        assert_eq!(names_in(&at.join("b")).len() as u64, LISTED_COUNT + 1);
        assert!(std::fs::metadata(at.join("c")).is_err());

        assert!(denied(std::fs::write(at.join("new.txt"), b"x")));
        assert!(denied(std::fs::create_dir(at.join("d"))));
        assert!(denied(std::fs::rename(at.join("a"), at.join("z"))));
        let cross = std::fs::rename(
            at.join("a").join("hello.txt"),
            at.join("b").join("moved.txt"),
        );
        assert_eq!(
            cross.unwrap_err().raw_os_error(),
            Some(windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE as i32)
        );

        pad.detach(sa, Duration::from_secs(10)).unwrap();
        assert!(
            a_done.load(Ordering::SeqCst),
            "a detached project is destroyed"
        );
        eventually("the detached folder leaves the listing", || {
            names_in(&at) == ["b"]
        });
        eventually("the detached project's files are gone", || {
            std::fs::metadata(at.join("a").join("hello.txt")).is_err()
        });
        assert_eq!(
            std::fs::read(at.join("b").join("hello.txt")).unwrap(),
            HELLO
        );
        assert!(!b_done.load(Ordering::SeqCst));

        bg.unmount().unwrap();
        assert!(!at.exists());
        assert!(
            b_done.load(Ordering::SeqCst),
            "a project still attached is destroyed at unmount"
        );
        assert_eq!(a_owed.load(Ordering::SeqCst), 0);
        assert_eq!(
            b_owed.load(Ordering::SeqCst),
            0,
            "every lookup listed through the padded root is forgotten"
        );
    }

    #[test]
    fn a_closed_padded_volume_takes_no_more_projects() {
        if probe().is_err() {
            eprintln!("winfsp is not installed; skipping");
            return;
        }
        let at = std::env::temp_dir().join(format!("proj-fsp-pad-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir(&at);
        let (bg, pad) = mount_padded(&at, false).unwrap();
        let (slot, _, _) = pad.attach("a", Box::new(tiny().0)).unwrap();
        bg.unmount().unwrap();
        let (late, _, late_done) = tiny();
        assert!(pad.attach("late", Box::new(late)).is_err());
        assert!(
            late_done.load(Ordering::SeqCst),
            "a refused project is destroyed"
        );
        pad.detach(slot, Duration::ZERO).unwrap();
    }
}
