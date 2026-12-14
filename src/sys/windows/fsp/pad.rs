// a volume whose root shows one folder per attached project, each served by its own inode-based filesystem
use super::{
    reply::{
        Answer, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
        ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, channel,
    },
    session::{Filesystem, Notifier},
    types::{
        BsdFileFlags, CopyFileRangeFlags, Errno, FileAttr, FileHandle, FileType, FopenFlags,
        Generation, INodeNo, KernelConfig, LockOwner, OpenFlags, Owner, RenameFlags, Request,
        TimeOrNow, WriteFlags,
    },
};
use crate::sys::pad_table::{self, Pair, Route, Table};
use crossbeam_channel::Sender;
use std::{
    ffi::OsStr,
    io,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime},
};

type Inner = Arc<dyn Filesystem>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ask(call: impl FnOnce(Sender<Answer>)) -> Answer {
    let (tx, rx) = channel();
    call(tx);
    rx.recv().unwrap_or(Answer::Err(Errno::EIO))
}

fn renum(slot: u64, mut a: FileAttr) -> FileAttr {
    a.ino = INodeNo(pad_table::outer(slot, a.ino.0));
    a
}

fn entry(slot: u64, ans: Answer, reply: ReplyEntry) {
    match ans {
        Answer::Entry(a) => reply.entry(&Duration::ZERO, &renum(slot, a), Generation(0)),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

fn attr(slot: u64, ans: Answer, reply: ReplyAttr) {
    match ans {
        Answer::Attr(a) => reply.attr(&Duration::ZERO, &renum(slot, a)),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

fn empty(ans: Answer, reply: ReplyEmpty) {
    match ans {
        Answer::Empty => reply.ok(),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

fn data(ans: Answer, reply: ReplyData) {
    match ans {
        Answer::Data(d) => reply.data(&d),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

fn open(ans: Answer, reply: ReplyOpen) {
    match ans {
        Answer::Open(fh) => reply.opened(fh, FopenFlags::empty()),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

fn written(ans: Answer, reply: ReplyWrite) {
    match ans {
        Answer::Write(n) => reply.written(n),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

fn statfs(ans: Answer, reply: ReplyStatfs) {
    match ans {
        Answer::Statfs {
            blocks,
            bfree,
            bavail,
            bsize,
        } => reply.statfs(blocks, bfree, bavail, 0, 0, bsize, 255, bsize),
        Answer::Err(e) => reply.error(e),
        _ => reply.error(Errno::EIO),
    }
}

// what an inode names: the padded root, or a project's own inode with the filesystem serving it
enum At {
    Root,
    Slot(u64, INodeNo, Inner),
}

// two inodes of one project, with its slot
type Both = (u64, INodeNo, INodeNo, Inner);

pub(super) struct Shared {
    table: Mutex<Table<Inner>>,
    // detached projects a call still held when their wait ran out; destroyed by a later detach or with the volume
    stale: Mutex<Vec<(u64, String, Inner)>>,
    created: SystemTime,
    max_write: AtomicU32,
    closed: AtomicBool,
}

// a project that will never be called again is told it is done
fn retire(mut fs: Inner) {
    if let Some(f) = Arc::get_mut(&mut fs) {
        f.destroy();
    }
}

pub struct Pad {
    shared: Arc<Shared>,
}

impl Pad {
    pub(super) fn new() -> Pad {
        Pad {
            shared: Arc::new(Shared {
                table: Mutex::new(Table::default()),
                stale: Mutex::new(Vec::new()),
                created: SystemTime::now(),
                max_write: AtomicU32::new(0),
                closed: AtomicBool::new(false),
            }),
        }
    }

    pub(super) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    fn slot(&self, slot: u64) -> Option<Inner> {
        lock(&self.shared.table).get(slot).cloned()
    }

    fn at(&self, ino: INodeNo) -> Result<At, Errno> {
        match pad_table::route(ino.0) {
            Route::Root => Ok(At::Root),
            Route::Slot(s, i) => self
                .slot(s)
                .map(|fs| At::Slot(s, INodeNo(i), fs))
                .ok_or(Errno::ENOENT),
            Route::Invalid => Err(Errno::ENOENT),
        }
    }

    // on_root answers when either inode is the padded root
    fn same(&self, a: INodeNo, b: INodeNo, on_root: Errno) -> Result<Both, Errno> {
        match pad_table::pair(a.0, b.0) {
            Pair::Same(s, x, y) => self
                .slot(s)
                .map(|fs| (s, INodeNo(x), INodeNo(y), fs))
                .ok_or(Errno::ENOENT),
            Pair::Root => Err(on_root),
            Pair::Cross => Err(Errno::EXDEV),
            Pair::Invalid => Err(Errno::ENOENT),
        }
    }

    fn root_attr(&self) -> FileAttr {
        let t = self.shared.created;
        FileAttr {
            ino: INodeNo::ROOT,
            size: 0,
            blocks: 0,
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: FileType::Directory,
            perm: 0o555,
            nlink: 2,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    // a project's root as the padded root lists it; no lookup is taken, so its forgets are swallowed
    fn slot_root(&self, req: &Request, slot: u64, fs: &dyn Filesystem) -> Result<FileAttr, Errno> {
        match ask(|tx| fs.getattr(req, INodeNo::ROOT, None, ReplyAttr::native(tx))) {
            Answer::Attr(a) => Ok(renum(slot, a)),
            Answer::Err(e) => Err(e),
            _ => Err(Errno::EIO),
        }
    }

    fn root_page(&self, offset: u64) -> Vec<(u64, String, Inner)> {
        lock(&self.shared.table)
            .after(offset)
            .map(|(s, f, fs)| (s, f.to_owned(), fs.clone()))
            .collect()
    }
}

impl Filesystem for Pad {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        self.shared
            .max_write
            .store(config.max_write(), Ordering::Release);
        Ok(())
    }

    // the dispatcher has stopped, so no call holds a project any more
    fn destroy(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let live = lock(&self.shared.table).drain();
        let stale = std::mem::take(&mut *lock(&self.shared.stale));
        for (_, _, fs) in live.into_iter().chain(stale) {
            retire(fs);
        }
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => {
                let found = name.to_str().and_then(|n| {
                    let t = lock(&self.shared.table);
                    t.find(n).and_then(|s| t.get(s).map(|fs| (s, fs.clone())))
                });
                match found {
                    Some((s, fs)) => match self.slot_root(req, s, &*fs) {
                        Ok(a) => reply.entry(&Duration::ZERO, &a, Generation(0)),
                        Err(e) => reply.error(e),
                    },
                    None => reply.error(Errno::ENOENT),
                }
            }
            Ok(At::Slot(s, p, fs)) => entry(
                s,
                ask(|tx| fs.lookup(req, p, name, ReplyEntry::native(tx))),
                reply,
            ),
        }
    }

    fn forget(&self, req: &Request, ino: INodeNo, nlookup: u64) {
        if let Route::Slot(s, i) = pad_table::route(ino.0)
            && i != pad_table::ROOT
            && let Some(fs) = self.slot(s)
        {
            fs.forget(req, INodeNo(i), nlookup);
        }
    }

    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.attr(&Duration::ZERO, &self.root_attr()),
            Ok(At::Slot(s, i, fs)) => attr(
                s,
                ask(|tx| fs.getattr(req, i, fh, ReplyAttr::native(tx))),
                reply,
            ),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(s, i, fs)) => attr(
                s,
                ask(|tx| {
                    fs.setattr(
                        req,
                        i,
                        mode,
                        uid,
                        gid,
                        size,
                        atime,
                        mtime,
                        ctime,
                        fh,
                        crtime,
                        chgtime,
                        bkuptime,
                        flags,
                        kill_suid_gid,
                        ReplyAttr::native(tx),
                    )
                }),
                reply,
            ),
        }
    }

    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EINVAL),
            Ok(At::Slot(_, i, fs)) => {
                data(ask(|tx| fs.readlink(req, i, ReplyData::native(tx))), reply)
            }
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(s, p, fs)) => entry(
                s,
                ask(|tx| {
                    fs.mknod(
                        req,
                        p,
                        name,
                        mode,
                        umask,
                        rdev,
                        owner,
                        ReplyEntry::native(tx),
                    )
                }),
                reply,
            ),
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(s, p, fs)) => entry(
                s,
                ask(|tx| fs.mkdir(req, p, name, mode, umask, owner, ReplyEntry::native(tx))),
                reply,
            ),
        }
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(_, p, fs)) => empty(
                ask(|tx| fs.unlink(req, p, name, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(_, p, fs)) => empty(
                ask(|tx| fs.rmdir(req, p, name, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(s, p, fs)) => entry(
                s,
                ask(|tx| fs.symlink(req, p, link_name, target, owner, ReplyEntry::native(tx))),
                reply,
            ),
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        match self.same(parent, newparent, Errno::EACCES) {
            Err(e) => reply.error(e),
            Ok((_, p, np, fs)) => empty(
                ask(|tx| {
                    fs.rename(
                        req,
                        p,
                        name,
                        np,
                        newname,
                        flags,
                        owner,
                        ReplyEmpty::native(tx),
                    )
                }),
                reply,
            ),
        }
    }

    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        match self.same(ino, newparent, Errno::EACCES) {
            Err(e) => reply.error(e),
            Ok((s, i, np, fs)) => entry(
                s,
                ask(|tx| fs.link(req, i, np, newname, ReplyEntry::native(tx))),
                reply,
            ),
        }
    }

    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EISDIR),
            Ok(At::Slot(_, i, fs)) => open(
                ask(|tx| fs.open(req, i, flags, kill_suid_gid, ReplyOpen::native(tx))),
                reply,
            ),
        }
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EISDIR),
            Ok(At::Slot(_, i, fs)) => data(
                ask(|tx| {
                    fs.read(
                        req,
                        i,
                        fh,
                        offset,
                        size,
                        flags,
                        lock_owner,
                        ReplyData::native(tx),
                    )
                }),
                reply,
            ),
        }
    }

    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EISDIR),
            Ok(At::Slot(_, i, fs)) => written(
                ask(|tx| {
                    fs.write(
                        req,
                        i,
                        fh,
                        offset,
                        data,
                        write_flags,
                        flags,
                        lock_owner,
                        ReplyWrite::native(tx),
                    )
                }),
                reply,
            ),
        }
    }

    fn flush(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.ok(),
            Ok(At::Slot(_, i, fs)) => empty(
                ask(|tx| fs.flush(req, i, fh, lock_owner, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    // a project detached under an open handle has nothing left to release
    fn release(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        flush: bool,
        reply: ReplyEmpty,
    ) {
        match self.at(ino) {
            Err(_) | Ok(At::Root) => reply.ok(),
            Ok(At::Slot(_, i, fs)) => empty(
                ask(|tx| fs.release(req, i, fh, flags, lock_owner, flush, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    fn fsync(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.ok(),
            Ok(At::Slot(_, i, fs)) => empty(
                ask(|tx| fs.fsync(req, i, fh, datasync, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    fn opendir(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.opened(FileHandle(0), FopenFlags::empty()),
            Ok(At::Slot(_, i, fs)) => open(
                ask(|tx| fs.opendir(req, i, flags, ReplyOpen::native(tx))),
                reply,
            ),
        }
    }

    // the root's offsets are slot ids, which stay valid while projects attach and detach
    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => {
                for (s, folder, _) in self.root_page(offset) {
                    let ino = INodeNo(pad_table::outer(s, pad_table::ROOT));
                    if reply.add(ino, s, FileType::Directory, &folder) {
                        break;
                    }
                }
                reply.ok();
            }
            Ok(At::Slot(s, i, fs)) => {
                let cap = reply.remaining_capacity();
                match ask(|tx| fs.readdir(req, i, fh, offset, ReplyDirectory::native(tx, cap))) {
                    Answer::Dir(ents) => {
                        for e in ents {
                            let ino = INodeNo(pad_table::listed(s, i.0, &e.name, e.ino.0));
                            if reply.add(ino, e.next, e.kind, &e.name) {
                                break;
                            }
                        }
                        reply.ok();
                    }
                    Answer::Err(e) => reply.error(e),
                    _ => reply.error(Errno::EIO),
                }
            }
        }
    }

    // the inner page is sized to what the outer one takes, so every entry it counted a lookup for is delivered
    fn readdirplus(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => {
                for (s, folder, fs) in self.root_page(offset) {
                    let Ok(a) = self.slot_root(req, s, &*fs) else {
                        continue;
                    };
                    if reply.add(a.ino, s, &folder, &Duration::ZERO, &a, Generation(0)) {
                        break;
                    }
                }
                reply.ok();
            }
            Ok(At::Slot(s, i, fs)) => {
                let cap = reply.remaining_capacity();
                let ans = ask(|tx| {
                    fs.readdirplus(req, i, fh, offset, ReplyDirectoryPlus::native(tx, cap))
                });
                match ans {
                    Answer::Dir(ents) => {
                        for e in ents {
                            let Some(inner) = e.attr else {
                                continue;
                            };
                            let ino = pad_table::listed(s, i.0, &e.name, e.ino.0);
                            let a = if ino == pad_table::ROOT {
                                self.root_attr()
                            } else {
                                renum(s, inner)
                            };
                            if reply.add(
                                INodeNo(ino),
                                e.next,
                                &e.name,
                                &Duration::ZERO,
                                &a,
                                Generation(0),
                            ) {
                                break;
                            }
                        }
                        reply.ok();
                    }
                    Answer::Err(e) => reply.error(e),
                    _ => reply.error(Errno::EIO),
                }
            }
        }
    }

    fn releasedir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        match self.at(ino) {
            Err(_) | Ok(At::Root) => reply.ok(),
            Ok(At::Slot(_, i, fs)) => empty(
                ask(|tx| fs.releasedir(req, i, fh, flags, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    fn fsyncdir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.ok(),
            Ok(At::Slot(_, i, fs)) => empty(
                ask(|tx| fs.fsyncdir(req, i, fh, datasync, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    // the padded root reports the space of the first project still attached
    fn statfs(&self, req: &Request, ino: INodeNo, reply: ReplyStatfs) {
        let target = match self.at(ino) {
            Ok(At::Slot(_, _, fs)) => Some(fs),
            _ => lock(&self.shared.table).lowest().map(|(_, fs)| fs.clone()),
        };
        match target {
            Some(fs) => statfs(
                ask(|tx| fs.statfs(req, INodeNo::ROOT, ReplyStatfs::native(tx))),
                reply,
            ),
            None => reply.statfs(0, 0, 0, 0, 0, 512, 255, 0),
        }
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        match self.at(parent) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EACCES),
            Ok(At::Slot(s, p, fs)) => {
                let ans = ask(|tx| {
                    fs.create(
                        req,
                        p,
                        name,
                        mode,
                        umask,
                        flags,
                        kill_suid_gid,
                        owner,
                        ReplyCreate::native(tx),
                    )
                });
                match ans {
                    Answer::Create(a, fh) => reply.created(
                        &Duration::ZERO,
                        &renum(s, a),
                        Generation(0),
                        fh,
                        FopenFlags::empty(),
                    ),
                    Answer::Err(e) => reply.error(e),
                    _ => reply.error(Errno::EIO),
                }
            }
        }
    }

    fn fallocate(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        match self.at(ino) {
            Err(e) => reply.error(e),
            Ok(At::Root) => reply.error(Errno::EISDIR),
            Ok(At::Slot(_, i, fs)) => empty(
                ask(|tx| fs.fallocate(req, i, fh, offset, length, mode, ReplyEmpty::native(tx))),
                reply,
            ),
        }
    }

    fn copy_file_range(
        &self,
        req: &Request,
        ino_in: INodeNo,
        fh_in: FileHandle,
        offset_in: u64,
        ino_out: INodeNo,
        fh_out: FileHandle,
        offset_out: u64,
        len: u64,
        flags: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        match self.same(ino_in, ino_out, Errno::EISDIR) {
            Err(e) => reply.error(e),
            Ok((_, i, o, fs)) => written(
                ask(|tx| {
                    fs.copy_file_range(
                        req,
                        i,
                        fh_in,
                        offset_in,
                        o,
                        fh_out,
                        offset_out,
                        len,
                        flags,
                        ReplyWrite::native(tx),
                    )
                }),
                reply,
            ),
        }
    }
}

// attaches projects to a mounted padded volume and detaches them again
pub struct PadHandle {
    shared: Arc<Shared>,
    notifier: Notifier,
}

impl PadHandle {
    pub(super) fn new(shared: Arc<Shared>, notifier: Notifier) -> PadHandle {
        PadHandle { shared, notifier }
    }

    // the project gets a folder named for it and a notifier that speaks in its own inode numbers
    pub fn attach(
        &self,
        project: &str,
        mut fs: Box<dyn Filesystem>,
    ) -> io::Result<(u64, String, Notifier)> {
        let max_write = self.shared.max_write.load(Ordering::Acquire);
        let mut cfg = KernelConfig::native(max_write);
        fs.init(&Request::native(std::process::id()), &mut cfg)?;
        let fs: Inner = Arc::from(fs);
        if cfg.max_write() < max_write {
            retire(fs);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the project cannot take the volume's write size",
            ));
        }
        let attached = {
            let mut t = lock(&self.shared.table);
            if self.shared.closed.load(Ordering::Acquire) {
                Err(io::Error::from(io::ErrorKind::NotConnected))
            } else {
                t.attach(project, fs.clone())
            }
        };
        let (slot, folder) = match attached {
            Ok(v) => v,
            Err(e) => {
                retire(fs);
                return Err(e);
            }
        };
        let _ = self
            .notifier
            .inval_entry(INodeNo::ROOT, OsStr::new(&folder));
        Ok((slot, folder, self.notifier.scoped(slot)))
    }

    // new calls find the project gone at once; it is destroyed once the calls already in it return
    pub fn detach(&self, slot: u64, wait: Duration) -> io::Result<()> {
        let taken = lock(&self.shared.table).detach(slot).or_else(|| {
            let mut stale = lock(&self.shared.stale);
            let at = stale.iter().position(|(s, _, _)| *s == slot)?;
            let (_, folder, fs) = stale.swap_remove(at);
            Some((folder, fs))
        });
        let Some((folder, mut fs)) = taken else {
            return Ok(());
        };
        let settled = pad_table::settle(&mut fs, wait);
        let done = if settled {
            retire(fs);
            Ok(())
        } else {
            lock(&self.shared.stale).push((slot, folder.clone(), fs));
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{folder} is still busy, so it was not released"),
            ))
        };
        let _ = self
            .notifier
            .inval_entry(INodeNo::ROOT, OsStr::new(&folder));
        done
    }
}
