// proj's own binding to winfsp's native user-mode api, shaped like the part of fuser 0.19 that the guest uses

mod ffi;
mod reply;
mod serve;
mod session;
mod types;

pub use ffi::version;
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
}
