// a mounted winfsp volume serving a fuser-shaped filesystem, and the handle that invalidates what windows has cached
use super::{
    ffi::{self, Interface, VolumeParams, vp},
    reply::{
        ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
        ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    },
    serve::{self, Server},
    types::{
        BsdFileFlags, CopyFileRangeFlags, Errno, FileHandle, FopenFlags, INodeNo, KernelConfig,
        LockOwner, OpenFlags, Owner, RenameFlags, Request, TimeOrNow, WriteFlags,
    },
};
use crate::sys::pad_table;
use crossbeam_channel::{Sender, unbounded};
use std::{
    ffi::OsStr,
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
    thread::JoinHandle,
    time::SystemTime,
};

const DISPATCH_THREADS: u32 = 16;
const MAX_WRITE: u32 = 1 << 20;
// metadata windows may keep between notifications; every host change also invalidates it at once
const FILE_INFO_TIMEOUT_MS: u32 = 1_000;

#[allow(clippy::too_many_arguments)]
pub trait Filesystem: Send + Sync + 'static {
    fn init(&mut self, _req: &Request, _config: &mut KernelConfig) -> io::Result<()> {
        Ok(())
    }

    fn destroy(&mut self) {}

    fn lookup(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEntry) {
        reply.error(Errno::ENOSYS);
    }

    fn forget(&self, _req: &Request, _ino: INodeNo, _nlookup: u64) {}

    fn getattr(&self, _req: &Request, _ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        reply.error(Errno::ENOSYS);
    }

    fn setattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        _size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn readlink(&self, _req: &Request, _ino: INodeNo, reply: ReplyData) {
        reply.error(Errno::ENOSYS);
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn mkdir(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn unlink(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    fn rmdir(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EPERM);
    }

    fn rename(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _newparent: INodeNo,
        _newname: &OsStr,
        _flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EPERM);
    }

    fn open(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        reply: ReplyDirectory,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn readdirplus(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        reply: ReplyDirectoryPlus,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        reply.statfs(0, 0, 0, 0, 0, 512, 255, 0);
    }

    fn create(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _length: u64,
        _mode: i32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn copy_file_range(
        &self,
        _req: &Request,
        _ino_in: INodeNo,
        _fh_in: FileHandle,
        _offset_in: u64,
        _ino_out: INodeNo,
        _fh_out: FileHandle,
        _offset_out: u64,
        _len: u64,
        _flags: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        reply.error(Errno::ENOSYS);
    }
}

// what the guest asks windows to forget: an inode's contents and attributes, or one name in a directory
pub(super) enum Inval {
    Inode(INodeNo),
    Entry(INodeNo, String),
}

// slot names the padded project whose inode numbers the caller speaks in; 0 on a plain volume
#[derive(Clone)]
pub struct Notifier {
    tx: Sender<Inval>,
    slot: u64,
}

impl Notifier {
    pub(super) fn scoped(&self, slot: u64) -> Notifier {
        Notifier {
            tx: self.tx.clone(),
            slot,
        }
    }

    fn outer(&self, ino: INodeNo) -> INodeNo {
        if self.slot == 0 {
            ino
        } else {
            INodeNo(pad_table::outer(self.slot, ino.0))
        }
    }

    pub fn inval_inode(&self, ino: INodeNo, _offset: i64, _len: i64) -> io::Result<()> {
        self.tx
            .send(Inval::Inode(self.outer(ino)))
            .map_err(|_| io::Error::from(io::ErrorKind::NotConnected))
    }

    pub fn inval_entry(&self, parent: INodeNo, name: &OsStr) -> io::Result<()> {
        let name = name
            .to_str()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.tx
            .send(Inval::Entry(self.outer(parent), name.to_owned()))
            .map_err(|_| io::Error::from(io::ErrorKind::NotConnected))
    }
}

pub struct BackgroundSession {
    server: Arc<Server>,
    notifier: Notifier,
    notify_thread: Option<JoinHandle<()>>,
    mount_point: PathBuf,
}

// safety: the raw winfsp pointer inside the server is only used through winfsp's thread-safe api.
unsafe impl Send for BackgroundSession {}

impl BackgroundSession {
    pub fn notifier(&self) -> Notifier {
        self.notifier.clone()
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    // stops the dispatcher, which removes the mount point, then tells the filesystem it is done
    pub fn unmount(mut self) -> io::Result<()> {
        self.stop();
        Ok(())
    }

    fn stop(&mut self) {
        self.server.stop();
        if let Some(t) = self.notify_thread.take() {
            let _ = t.join();
        }
        finish(&mut self.server);
    }
}

// the dispatcher and the notify thread are gone, so the server is unshared and the filesystem can be told it is done
fn finish(server: &mut Arc<Server>) {
    if let Some(s) = Arc::get_mut(server) {
        s.destroy();
    }
}

impl Drop for BackgroundSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wide(s: &str, out: &mut [u16]) {
    for (d, c) in out.iter_mut().zip(s.encode_utf16()) {
        *d = c;
    }
}

fn params(serial: u32) -> VolumeParams {
    // safety: the all-zero parameter block is valid; every field winfsp reads is set below.
    let mut p: VolumeParams = unsafe { std::mem::zeroed() };
    p.version = std::mem::size_of::<VolumeParams>() as u16;
    p.sector_size = 4096;
    p.sectors_per_allocation_unit = 1;
    p.max_component_length = 255;
    p.volume_creation_time = serve::nt_now();
    p.volume_serial_number = serial;
    p.file_info_timeout = FILE_INFO_TIMEOUT_MS;
    // no reparse access check: symlinks on a posix tree need no privilege, and the volume's dacl already admits only its owner
    p.flags = vp::CASE_SENSITIVE_SEARCH
        | vp::CASE_PRESERVED_NAMES
        | vp::UNICODE_ON_DISK
        | vp::REPARSE_POINTS
        | vp::UM_FILE_CONTEXT_IS_USER_CONTEXT2
        | vp::DIRECTORY_MARKER_AS_NEXT_OFFSET
        | vp::SUPPORTS_POSIX_UNLINK_RENAME
        | vp::POST_DISPOSITION_WHEN_NECESSARY_ONLY;
    wide("proj", &mut p.file_system_name);
    p
}

// mounts on a path that must not exist yet (winfsp makes it a link to the volume) or on a drive letter such as "P:"
pub fn mount<F: Filesystem>(
    mut fs: F,
    at: &Path,
    allow_other: bool,
) -> io::Result<BackgroundSession> {
    let api = ffi::api()?;
    let mut cfg = KernelConfig::native(MAX_WRITE);
    fs.init(&Request::native(std::process::id()), &mut cfg)?;
    let mut serial = [0u8; 4];
    getrandom::fill(&mut serial).map_err(|_| io::Error::other("system random source failed"))?;
    let vp = params(u32::from_le_bytes(serial));
    let (tx, rx) = unbounded();
    let mut server = Server::new(Box::new(fs), cfg.max_write(), allow_other)?;
    let iface: &'static Interface = serve::interface();
    let dev: Vec<u16> = "WinFsp.Disk".encode_utf16().chain([0]).collect();
    let mut raw: *mut ffi::Fs = std::ptr::null_mut();
    // safety: every pointer is valid for the call; winfsp copies the parameters and keeps the static interface.
    let s = unsafe { (api.create)(dev.as_ptr().cast_mut(), &vp, iface, &mut raw) };
    if s < 0 {
        server.destroy();
        return Err(serve::io_of(s, "cannot create the winfsp volume"));
    }
    let mut server = server.attach(raw);
    let mp: Vec<u16> = at.as_os_str().encode_wide().chain([0]).collect();
    // safety: raw is the volume just created and mp a nul-terminated path; a null descriptor takes winfsp's default.
    let s = unsafe { (api.set_mount_point_ex)(raw, mp.as_ptr().cast_mut(), server.mount_sd()) };
    if s < 0 {
        server.stop();
        finish(&mut server);
        return Err(serve::io_of(
            s,
            &format!("cannot mount on {}", at.display()),
        ));
    }
    // safety: the volume is created and mounted; the dispatcher threads call back into the attached server.
    let s = unsafe { (api.start_dispatcher)(raw, DISPATCH_THREADS) };
    if s < 0 {
        server.stop();
        finish(&mut server);
        return Err(serve::io_of(s, "cannot start the winfsp dispatcher"));
    }
    let notify_server = server.clone();
    let notify_thread = match std::thread::Builder::new()
        .name("proj-fsp-notify".into())
        .spawn(move || notify_server.notify_loop(&rx))
    {
        Ok(t) => t,
        Err(e) => {
            server.stop();
            finish(&mut server);
            return Err(e);
        }
    };
    Ok(BackgroundSession {
        server,
        notifier: Notifier { tx, slot: 0 },
        notify_thread: Some(notify_thread),
        mount_point: at.to_path_buf(),
    })
}
