// winfsp's path-and-handle callbacks answered by an inode-based filesystem: names are looked up, every lookup is forgotten again
use super::{
    ffi::{
        self, Api, Ctx, DirInfoHead, FileInfo, Fs, GetReparseByName, Interface, NotifyHead,
        VolumeInfo,
    },
    reply::{
        Answer, DirEnt, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectoryPlus, ReplyEmpty,
        ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, channel,
    },
    session::{Filesystem, Inval},
    types::{
        Errno, FileAttr, FileHandle, FileType, INodeNo, LockOwner, OpenFlags, Owner, RenameFlags,
        Request, TimeOrNow, WriteFlags, oflag,
    },
};
use crossbeam_channel::{Receiver, RecvTimeoutError};
use std::{
    collections::HashMap,
    ffi::{OsStr, c_void},
    io,
    path::Path,
    ptr::null_mut,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows_sys::{
    Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, SYMLINK_FLAG_RELATIVE},
    Win32::{
        Foundation::{
            HLOCAL, LocalFree, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW,
            STATUS_BUFFER_TOO_SMALL, STATUS_CANCELLED, STATUS_DEVICE_BUSY,
            STATUS_DEVICE_NOT_CONNECTED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
            STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY, STATUS_FILE_TOO_LARGE,
            STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR, STATUS_IO_TIMEOUT,
            STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_A_REPARSE_POINT,
            STATUS_NOT_SAME_DEVICE, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
            STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
            STATUS_REPARSE, STATUS_SHARING_VIOLATION, STATUS_SUCCESS,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR,
        },
        Storage::FileSystem::{
            FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_APPEND_DATA,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_NOTIFY_CHANGE_ATTRIBUTES,
            FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_WRITE_DATA,
            INVALID_FILE_ATTRIBUTES,
        },
        System::{IO::IO_STATUS_BLOCK, SystemServices::IO_REPARSE_TAG_SYMLINK},
    },
    core::PWSTR,
};

const EPOCH_DIFF: i64 = 116_444_736_000_000_000;
const DIR_PAGE: usize = 128;
const NOTIFY_WAIT: Duration = Duration::from_millis(200);
const NOTIFY_BEGIN_MS: u32 = 1_000;

pub fn nt_now() -> u64 {
    nt_of(SystemTime::now())
}

fn nt_of(t: SystemTime) -> u64 {
    let ns = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i64,
        Err(e) => -(e.duration().as_nanos() as i64),
    };
    (ns.div_euclid(100) + EPOCH_DIFF).max(0) as u64
}

fn sys_of(nt: u64) -> SystemTime {
    let ns = (nt as i64 - EPOCH_DIFF).saturating_mul(100);
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

pub fn status_of(e: Errno) -> NTSTATUS {
    match e {
        Errno::ENOENT => STATUS_OBJECT_NAME_NOT_FOUND,
        Errno::EEXIST => STATUS_OBJECT_NAME_COLLISION,
        Errno::ENOTDIR => STATUS_NOT_A_DIRECTORY,
        Errno::EISDIR => STATUS_FILE_IS_A_DIRECTORY,
        Errno::ENOTEMPTY => STATUS_DIRECTORY_NOT_EMPTY,
        Errno::EACCES | Errno::EPERM => STATUS_ACCESS_DENIED,
        Errno::ENOSPC | Errno::EDQUOT => STATUS_DISK_FULL,
        Errno::EROFS => STATUS_MEDIA_WRITE_PROTECTED,
        Errno::EINVAL => STATUS_INVALID_PARAMETER,
        Errno::ENAMETOOLONG => STATUS_OBJECT_NAME_INVALID,
        Errno::EBUSY | Errno::EAGAIN => STATUS_DEVICE_BUSY,
        Errno::ETXTBSY => STATUS_SHARING_VIOLATION,
        Errno::EXDEV => STATUS_NOT_SAME_DEVICE,
        Errno::ENOSYS | Errno::ENOTSUP | Errno::EOPNOTSUPP => STATUS_NOT_SUPPORTED,
        Errno::EFBIG => STATUS_FILE_TOO_LARGE,
        Errno::ETIMEDOUT => STATUS_IO_TIMEOUT,
        Errno::EINTR | Errno::ECANCELED => STATUS_CANCELLED,
        Errno::ENOTCONN | Errno::ESHUTDOWN => STATUS_DEVICE_NOT_CONNECTED,
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

pub fn io_of(s: NTSTATUS, what: &str) -> io::Error {
    io::Error::other(format!("{what}: NTSTATUS {:#010x}", s as u32))
}

fn wstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // safety: winfsp passes nul-terminated names that live for the callback.
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    // safety: len u16s were just counted inside the string.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

fn comps(path: &str) -> Vec<&str> {
    path.split('\\').filter(|c| !c.is_empty()).collect()
}

fn attrs_of(a: &FileAttr) -> u32 {
    match a.kind {
        FileType::Directory => FILE_ATTRIBUTE_DIRECTORY,
        FileType::Symlink => FILE_ATTRIBUTE_REPARSE_POINT,
        _ if a.perm & 0o200 == 0 => FILE_ATTRIBUTE_READONLY,
        _ => FILE_ATTRIBUTE_NORMAL,
    }
}

fn info_of(a: &FileAttr) -> FileInfo {
    FileInfo {
        file_attributes: attrs_of(a),
        reparse_tag: if a.kind == FileType::Symlink {
            IO_REPARSE_TAG_SYMLINK
        } else {
            0
        },
        allocation_size: a.size.div_ceil(4096) * 4096,
        file_size: a.size,
        creation_time: nt_of(a.crtime.min(a.ctime)),
        last_access_time: nt_of(a.atime),
        last_write_time: nt_of(a.mtime),
        change_time: nt_of(a.ctime),
        index_number: a.ino.0,
        hard_links: 0,
        ea_size: 0,
    }
}

// a symlink as a relative ntfs symlink reparse buffer, the form windows tools understand
fn symlink_data(target: &str) -> Vec<u8> {
    let path: Vec<u16> = target
        .encode_utf16()
        .map(|c| {
            if c == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                c
            }
        })
        .collect();
    let plen = path.len() * 2;
    let absolute = target.starts_with('/');
    let mut d = Vec::with_capacity(20 + 2 * plen);
    d.extend_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    d.extend_from_slice(&((12 + 2 * plen) as u16).to_le_bytes());
    d.extend_from_slice(&0u16.to_le_bytes());
    for v in [0, plen, plen, plen] {
        d.extend_from_slice(&(v as u16).to_le_bytes());
    }
    d.extend_from_slice(&(if absolute { 0 } else { SYMLINK_FLAG_RELATIVE }).to_le_bytes());
    for _ in 0..2 {
        d.extend(path.iter().flat_map(|c| c.to_le_bytes()));
    }
    d
}

fn put(data: &[u8], buf: *mut c_void, psize: *mut usize) -> NTSTATUS {
    // safety: psize is the caller's size slot, valid for the call.
    let cap = unsafe { *psize };
    // safety: as above.
    unsafe { *psize = data.len() };
    if buf.is_null() {
        return STATUS_SUCCESS;
    }
    if data.len() > cap {
        return STATUS_BUFFER_TOO_SMALL;
    }
    // safety: buf holds cap >= data.len() writable bytes.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), buf.cast::<u8>(), data.len()) };
    STATUS_SUCCESS
}

// fh is the guest's open handle; none once released or for a symlink, which is never opened in the guest
struct HandleState {
    ino: INodeNo,
    kind: FileType,
    fh: Option<FileHandle>,
}

// a windows file context: one open of one node, holding one lookup on it until close
struct Handle {
    state: Mutex<HandleState>,
    flags: OpenFlags,
}

impl Handle {
    fn ino(&self) -> INodeNo {
        lock(&self.state).ino
    }

    fn kind(&self) -> FileType {
        lock(&self.state).kind
    }

    fn fh(&self) -> FileHandle {
        lock(&self.state).fh.unwrap_or(FileHandle(0))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Server {
    fs: Box<dyn Filesystem>,
    api: &'static Api,
    raw: AtomicPtr<Fs>,
    names: Mutex<HashMap<u64, (u64, String)>>,
    sd: Vec<u8>,
    max_write: u32,
    stopped: AtomicBool,
    // held while a notification uses the volume, so stop cannot delete it underneath
    gate: Mutex<()>,
    destroyed: bool,
}

// safety: the filesystem is Send + Sync and the raw volume pointer is only passed to winfsp's thread-safe api.
unsafe impl Send for Server {}
// safety: as above.
unsafe impl Sync for Server {}

fn req() -> Request {
    Request::native(0)
}

fn wait(rx: &Receiver<Answer>) -> Answer {
    rx.recv().unwrap_or(Answer::Err(Errno::EIO))
}

// the user and the system have full access; another user too when the mount allows others
fn security(allow_other: bool) -> io::Result<Vec<u8>> {
    let me = crate::sys::private::user_sid_string()?;
    let others = if allow_other { "(A;;FA;;;WD)" } else { "" };
    let sddl: Vec<u16> = format!("O:{me}G:{me}D:P(A;;FA;;;{me})(A;;FA;;;SY)(A;;FA;;;BA){others}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    let mut len = 0u32;
    // safety: sddl is nul-terminated; sd receives a self-relative descriptor freed below.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // safety: sd is a valid self-relative descriptor of len bytes.
    let out = unsafe { std::slice::from_raw_parts(sd.cast::<u8>(), len as usize).to_vec() };
    // safety: sd was allocated by the conversion and is freed once.
    unsafe { LocalFree(sd as HLOCAL) };
    Ok(out)
}

impl Server {
    pub fn new(fs: Box<dyn Filesystem>, max_write: u32, allow_other: bool) -> io::Result<Server> {
        Ok(Server {
            fs,
            api: ffi::api()?,
            raw: AtomicPtr::new(null_mut()),
            names: Mutex::new(HashMap::new()),
            sd: security(allow_other)?,
            max_write,
            stopped: AtomicBool::new(false),
            gate: Mutex::new(()),
            destroyed: false,
        })
    }

    // tells the filesystem it is done; only once the dispatcher is gone and no callback or notification can run
    pub fn destroy(&mut self) {
        if !self.destroyed {
            self.destroyed = true;
            self.fs.destroy();
        }
    }

    pub fn attach(self, raw: *mut Fs) -> Arc<Server> {
        self.raw.store(raw, Ordering::Release);
        let s = Arc::new(self);
        // safety: the volume is not dispatching yet; the server outlives it because stop runs before the last drop.
        unsafe { ffi::set_user_context(raw, Arc::as_ptr(&s).cast_mut().cast()) };
        s
    }

    pub fn mount_sd(&self) -> PSECURITY_DESCRIPTOR {
        null_mut()
    }

    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        // taking the gate waits out a notification already using the volume
        let raw = {
            let _gate = lock(&self.gate);
            self.raw.swap(null_mut(), Ordering::AcqRel)
        };
        if raw.is_null() {
            return;
        }
        // safety: raw is the live volume; stopping the dispatcher waits for every callback to return before it is deleted.
        unsafe {
            (self.api.stop_dispatcher)(raw);
            (self.api.delete)(raw);
        }
    }

    fn lookup(&self, parent: INodeNo, name: &str) -> Result<FileAttr, Errno> {
        let (tx, rx) = channel();
        self.fs
            .lookup(&req(), parent, OsStr::new(name), ReplyEntry::native(tx));
        match wait(&rx) {
            Answer::Entry(a) => {
                lock(&self.names).insert(a.ino.0, (parent.0, name.to_owned()));
                Ok(a)
            }
            Answer::Err(e) => Err(e),
            _ => Err(Errno::EIO),
        }
    }

    fn forget(&self, ino: INodeNo) {
        if ino != INodeNo::ROOT {
            self.fs.forget(&req(), ino, 1);
        }
    }

    fn getattr(&self, ino: INodeNo, fh: Option<FileHandle>) -> Result<FileAttr, Errno> {
        let (tx, rx) = channel();
        self.fs.getattr(&req(), ino, fh, ReplyAttr::native(tx));
        match wait(&rx) {
            Answer::Attr(a) => Ok(a),
            Answer::Err(e) => Err(e),
            _ => Err(Errno::EIO),
        }
    }

    // walks every component; each lookup is held in `held` for the caller to forget or keep
    fn walk(&self, parts: &[&str], held: &mut Held<'_>) -> Result<(INodeNo, FileAttr), Walked> {
        let mut at = INodeNo::ROOT;
        let mut attr = self.getattr(at, None).map_err(Walked::Err)?;
        for (i, c) in parts.iter().enumerate() {
            if attr.kind == FileType::Symlink {
                return Err(Walked::Reparse);
            }
            if attr.kind != FileType::Directory {
                return Err(Walked::Err(Errno::ENOTDIR));
            }
            attr = match self.lookup(at, c) {
                Ok(a) => a,
                Err(Errno::ENOENT) if i + 1 < parts.len() => return Err(Walked::NoPath),
                Err(e) => return Err(Walked::Err(e)),
            };
            at = attr.ino;
            held.0.push(at);
        }
        Ok((at, attr))
    }

    fn readlink(&self, ino: INodeNo) -> Result<String, Errno> {
        let (tx, rx) = channel();
        self.fs.readlink(&req(), ino, ReplyData::native(tx));
        match wait(&rx) {
            Answer::Data(d) => String::from_utf8(d).map_err(|_| Errno::EINVAL),
            Answer::Err(e) => Err(e),
            _ => Err(Errno::EIO),
        }
    }

    fn empty(&self, rx: &Receiver<Answer>) -> Result<(), Errno> {
        match wait(rx) {
            Answer::Empty => Ok(()),
            Answer::Err(e) => Err(e),
            _ => Err(Errno::EIO),
        }
    }

    fn path_of(&self, ino: INodeNo) -> Option<String> {
        let names = lock(&self.names);
        let mut parts = Vec::new();
        let mut at = ino.0;
        while at != INodeNo::ROOT.0 {
            let (parent, name) = names.get(&at)?;
            parts.push(name.clone());
            at = *parent;
            if parts.len() > 4096 {
                return None;
            }
        }
        parts.reverse();
        Some(format!("\\{}", parts.join("\\")))
    }

    pub(super) fn notify_loop(&self, rx: &Receiver<Inval>) {
        loop {
            let first = match rx.recv_timeout(NOTIFY_WAIT) {
                Ok(i) => i,
                Err(RecvTimeoutError::Timeout) if !self.stopped.load(Ordering::Acquire) => continue,
                Err(_) => return,
            };
            let mut batch = vec![first];
            batch.extend(rx.try_iter());
            let mut notes: Vec<(u32, u32, String)> = Vec::new();
            for inv in batch {
                match inv {
                    Inval::Inode(ino) => {
                        if let Some(p) = self.path_of(ino) {
                            let filter = FILE_NOTIFY_CHANGE_LAST_WRITE
                                | FILE_NOTIFY_CHANGE_SIZE
                                | FILE_NOTIFY_CHANGE_ATTRIBUTES;
                            notes.push((filter, FILE_ACTION_MODIFIED, p));
                        }
                    }
                    Inval::Entry(parent, name) => {
                        let Some(dir) = self.path_of(parent) else {
                            continue;
                        };
                        let action = match self.lookup(parent, &name) {
                            Ok(a) => {
                                self.forget(a.ino);
                                FILE_ACTION_ADDED
                            }
                            Err(_) => FILE_ACTION_REMOVED,
                        };
                        let sep = if dir == "\\" { "" } else { "\\" };
                        notes.push((
                            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                            action,
                            format!("{dir}{sep}{name}"),
                        ));
                    }
                }
            }
            self.notify(&notes);
        }
    }

    fn notify(&self, notes: &[(u32, u32, String)]) {
        if notes.is_empty() {
            return;
        }
        let _gate = lock(&self.gate);
        let raw = self.raw.load(Ordering::Acquire);
        if raw.is_null() {
            return;
        }
        let mut buf: Vec<u8> = Vec::new();
        for (filter, action, path) in notes {
            let w: Vec<u16> = path.encode_utf16().collect();
            let size = std::mem::size_of::<NotifyHead>() + w.len() * 2;
            let start = buf.len();
            buf.resize(start + size.next_multiple_of(8), 0);
            let head = NotifyHead {
                size: size as u16,
                filter: *filter,
                action: *action,
            };
            // safety: the region holds size bytes; the header is written unaligned and the name follows it.
            unsafe {
                buf.as_mut_ptr()
                    .add(start)
                    .cast::<NotifyHead>()
                    .write_unaligned(head);
                std::ptr::copy_nonoverlapping(
                    w.as_ptr().cast::<u8>(),
                    buf.as_mut_ptr()
                        .add(start + std::mem::size_of::<NotifyHead>()),
                    w.len() * 2,
                );
            }
        }
        // safety: raw is the live volume, kept alive by the gate; begin/end bracket the notification as winfsp requires.
        unsafe {
            if (self.api.notify_begin)(raw, NOTIFY_BEGIN_MS) < 0 {
                return;
            }
            (self.api.notify)(raw, buf.as_mut_ptr().cast(), buf.len());
            (self.api.notify_end)(raw);
        }
    }
}

enum Walked {
    Err(Errno),
    NoPath,
    Reparse,
}

impl Walked {
    fn status(self) -> NTSTATUS {
        match self {
            Walked::Err(e) => status_of(e),
            Walked::NoPath => STATUS_OBJECT_PATH_NOT_FOUND,
            Walked::Reparse => STATUS_REPARSE,
        }
    }

    // a path that turned into a symlink after the security lookup must not answer a reparse success without a file context
    fn open_status(self) -> NTSTATUS {
        match self {
            Walked::Reparse => STATUS_OBJECT_PATH_NOT_FOUND,
            w => w.status(),
        }
    }
}

// the lookups a walk took, forgotten when it ends unless one is kept by an open
struct Held<'a>(Vec<INodeNo>, &'a Server);

impl Held<'_> {
    fn keep_last(&mut self) {
        self.0.pop();
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        for ino in self.0.drain(..) {
            self.1.forget(ino);
        }
    }
}

unsafe fn server<'a>(fs: *mut Fs) -> &'a Server {
    // safety: the user context is the attached server, alive while the dispatcher runs.
    unsafe { &*ffi::user_context(fs).cast::<Server>() }
}

unsafe fn handle<'a>(ctx: Ctx) -> &'a Handle {
    // safety: the file context is a handle boxed by create or open and freed only by close.
    unsafe { &*ctx.cast::<Handle>() }
}

fn fill(info: *mut FileInfo, a: &FileAttr) {
    if !info.is_null() {
        // safety: winfsp passes a writable file info.
        unsafe { *info = info_of(a) };
    }
}

fn split_last(path: &str) -> Option<(Vec<&str>, &str)> {
    let mut parts = comps(path);
    let last = parts.pop()?;
    Some((parts, last))
}

unsafe extern "system" fn get_volume_info(fs: *mut Fs, vi: *mut VolumeInfo) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    let (tx, rx) = channel();
    s.fs.statfs(&req(), INodeNo::ROOT, ReplyStatfs::native(tx));
    let (total, free) = match wait(&rx) {
        Answer::Statfs {
            blocks,
            bavail,
            bsize,
            ..
        } => (blocks * u64::from(bsize), bavail * u64::from(bsize)),
        _ => (0, 0),
    };
    let label: Vec<u16> = "proj".encode_utf16().collect();
    // safety: vi is winfsp's writable volume info.
    let vi = unsafe { &mut *vi };
    vi.total_size = total;
    vi.free_size = free;
    vi.volume_label_length = (label.len() * 2) as u16;
    vi.volume_label[..label.len()].copy_from_slice(&label);
    STATUS_SUCCESS
}

unsafe extern "system" fn get_reparse_by_name(
    fs: *mut Fs,
    _ctx: *mut c_void,
    name: PWSTR,
    _is_dir: u8,
    buf: *mut c_void,
    psize: *mut usize,
) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    let path = wstr(name);
    let mut held = Held(Vec::new(), s);
    let (ino, attr) = match s.walk(&comps(&path), &mut held) {
        Ok(v) => v,
        Err(w) => return w.status(),
    };
    if attr.kind != FileType::Symlink {
        return STATUS_NOT_A_REPARSE_POINT;
    }
    match s.readlink(ino) {
        Ok(t) if !psize.is_null() => put(&symlink_data(&t), buf, psize),
        Ok(_) => STATUS_SUCCESS,
        Err(e) => status_of(e),
    }
}

const BY_NAME: GetReparseByName = get_reparse_by_name;

unsafe extern "system" fn get_security_by_name(
    fs: *mut Fs,
    name: PWSTR,
    pattrs: *mut u32,
    sd: PSECURITY_DESCRIPTOR,
    psize: *mut usize,
) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    let path = wstr(name);
    let mut held = Held(Vec::new(), s);
    match s.walk(&comps(&path), &mut held) {
        Ok((_, attr)) => {
            if !pattrs.is_null() {
                // safety: pattrs is winfsp's writable attribute slot.
                unsafe { *pattrs = attrs_of(&attr) };
            }
            if psize.is_null() {
                return STATUS_SUCCESS;
            }
            match put(&s.sd, sd, psize) {
                STATUS_BUFFER_TOO_SMALL => STATUS_BUFFER_OVERFLOW,
                st => st,
            }
        }
        Err(Walked::Reparse) => {
            drop(held);
            let mut index = 0u32;
            // safety: the callback and name are valid for the call; index receives the reparse point's position.
            let found =
                unsafe { (s.api.find_reparse_point)(fs, BY_NAME, null_mut(), name, &mut index) };
            if found != 0 {
                if !pattrs.is_null() {
                    // safety: as above.
                    unsafe { *pattrs = index };
                }
                STATUS_REPARSE
            } else {
                STATUS_OBJECT_PATH_NOT_FOUND
            }
        }
        Err(w) => w.status(),
    }
}

fn opened(ino: INodeNo, kind: FileType, fh: FileHandle, flags: OpenFlags, pctx: *mut Ctx) {
    let h = Box::new(Handle {
        state: Mutex::new(HandleState {
            ino,
            kind,
            fh: (kind != FileType::Symlink).then_some(fh),
        }),
        flags,
    });
    // safety: pctx is winfsp's slot for the new file context.
    unsafe { *pctx = Box::into_raw(h).cast() };
}

fn open_node(
    s: &Server,
    ino: INodeNo,
    kind: FileType,
    write: bool,
) -> Result<(FileHandle, OpenFlags), Errno> {
    let flags = OpenFlags(if write {
        oflag::O_RDWR
    } else {
        oflag::O_RDONLY
    });
    let (tx, rx) = channel();
    match kind {
        FileType::Directory => s.fs.opendir(&req(), ino, flags, ReplyOpen::native(tx)),
        FileType::Symlink => return Ok((FileHandle(0), flags)),
        _ => s.fs.open(&req(), ino, flags, false, ReplyOpen::native(tx)),
    }
    match wait(&rx) {
        Answer::Open(fh) => Ok((fh, flags)),
        Answer::Err(e) => Err(e),
        _ => Err(Errno::EIO),
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn create(
    fs: *mut Fs,
    name: PWSTR,
    opts: u32,
    _access: u32,
    attrs: u32,
    _sd: PSECURITY_DESCRIPTOR,
    _alloc: u64,
    pctx: *mut Ctx,
    info: *mut FileInfo,
) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    let path = wstr(name);
    let Some((parent, last)) = split_last(&path) else {
        return STATUS_OBJECT_NAME_INVALID;
    };
    let mut held = Held(Vec::new(), s);
    let dir = match s.walk(&parent, &mut held) {
        Ok((ino, a)) if a.kind == FileType::Directory => ino,
        Ok(_) => return STATUS_NOT_A_DIRECTORY,
        Err(w) => return w.open_status(),
    };
    let owner = Owner { uid: 0, gid: 0 };
    let (tx, rx) = channel();
    if opts & FILE_DIRECTORY_FILE != 0 {
        s.fs.mkdir(
            &req(),
            dir,
            OsStr::new(last),
            0o755,
            0,
            owner,
            ReplyEntry::native(tx),
        );
        let a = match wait(&rx) {
            Answer::Entry(a) => a,
            Answer::Err(e) => return status_of(e),
            _ => return STATUS_IO_DEVICE_ERROR,
        };
        lock(&s.names).insert(a.ino.0, (dir.0, last.to_owned()));
        match open_node(s, a.ino, FileType::Directory, false) {
            Ok((fh, flags)) => opened(a.ino, FileType::Directory, fh, flags, pctx),
            Err(e) => {
                s.forget(a.ino);
                return status_of(e);
            }
        }
        fill(info, &a);
        return STATUS_SUCCESS;
    }
    let perm = if attrs & FILE_ATTRIBUTE_READONLY != 0 {
        0o444
    } else {
        0o644
    };
    let flags = oflag::O_RDWR | oflag::O_CREAT | oflag::O_EXCL;
    s.fs.create(
        &req(),
        dir,
        OsStr::new(last),
        0o100_000 | perm,
        0,
        flags,
        false,
        owner,
        ReplyCreate::native(tx),
    );
    match wait(&rx) {
        Answer::Create(a, fh) => {
            lock(&s.names).insert(a.ino.0, (dir.0, last.to_owned()));
            opened(a.ino, a.kind, fh, OpenFlags(oflag::O_RDWR), pctx);
            fill(info, &a);
            STATUS_SUCCESS
        }
        Answer::Err(e) => status_of(e),
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

unsafe extern "system" fn open(
    fs: *mut Fs,
    name: PWSTR,
    _opts: u32,
    access: u32,
    pctx: *mut Ctx,
    info: *mut FileInfo,
) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    let path = wstr(name);
    let mut held = Held(Vec::new(), s);
    let (ino, attr) = match s.walk(&comps(&path), &mut held) {
        Ok(v) => v,
        Err(w) => return w.open_status(),
    };
    let write = access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0;
    match open_node(s, ino, attr.kind, write) {
        Ok((fh, flags)) => {
            // the handle keeps the last lookup until close; the root was never looked up and is never forgotten
            held.keep_last();
            opened(ino, attr.kind, fh, flags, pctx);
            fill(info, &attr);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

fn setattr(
    s: &Server,
    ino: INodeNo,
    fh: Option<FileHandle>,
    mode: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeOrNow>,
    mtime: Option<TimeOrNow>,
) -> Result<FileAttr, Errno> {
    let (tx, rx) = channel();
    s.fs.setattr(
        &req(),
        ino,
        mode,
        None,
        None,
        size,
        atime,
        mtime,
        None,
        fh,
        None,
        None,
        None,
        None,
        false,
        ReplyAttr::native(tx),
    );
    match wait(&rx) {
        Answer::Attr(a) => Ok(a),
        Answer::Err(e) => Err(e),
        _ => Err(Errno::EIO),
    }
}

unsafe extern "system" fn overwrite(
    fs: *mut Fs,
    ctx: Ctx,
    _attrs: u32,
    _replace: u8,
    _alloc: u64,
    info: *mut FileInfo,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    match setattr(s, h.ino(), Some(h.fh()), None, Some(0), None, None) {
        Ok(a) => {
            fill(info, &a);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

// the last handle of a windows file object closing is close(2): written data is flushed, a pending delete happens
unsafe extern "system" fn cleanup(fs: *mut Fs, ctx: Ctx, name: PWSTR, flags: u32) {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let kind = h.kind();
    if matches!(kind, FileType::RegularFile) {
        let (tx, rx) = channel();
        s.fs.flush(
            &req(),
            h.ino(),
            h.fh(),
            LockOwner(0),
            ReplyEmpty::native(tx),
        );
        let _ = s.empty(&rx);
    }
    if flags & ffi::CLEANUP_DELETE == 0 || name.is_null() {
        return;
    }
    let path = wstr(name);
    let Some((parent, last)) = split_last(&path) else {
        return;
    };
    let mut held = Held(Vec::new(), s);
    let Ok((dir, _)) = s.walk(&parent, &mut held) else {
        return;
    };
    let (tx, rx) = channel();
    if kind == FileType::Directory {
        s.fs.rmdir(&req(), dir, OsStr::new(last), ReplyEmpty::native(tx));
    } else {
        s.fs.unlink(&req(), dir, OsStr::new(last), ReplyEmpty::native(tx));
    }
    if s.empty(&rx).is_ok() {
        lock(&s.names).remove(&h.ino().0);
    }
}

unsafe extern "system" fn close(fs: *mut Fs, ctx: Ctx) {
    // safety: fs is the dispatching volume; ctx was boxed by create or open and is closed exactly once.
    let (s, h) = unsafe { (server(fs), Box::from_raw(ctx.cast::<Handle>())) };
    let (ino, kind, fh) = {
        let st = lock(&h.state);
        (st.ino, st.kind, st.fh)
    };
    if let Some(fh) = fh {
        let (tx, rx) = channel();
        if kind == FileType::Directory {
            s.fs.releasedir(&req(), ino, fh, h.flags, ReplyEmpty::native(tx));
        } else {
            s.fs.release(
                &req(),
                ino,
                fh,
                h.flags,
                None,
                false,
                ReplyEmpty::native(tx),
            );
        }
        let _ = s.empty(&rx);
    }
    s.forget(ino);
}

unsafe extern "system" fn read(
    fs: *mut Fs,
    ctx: Ctx,
    buf: *mut c_void,
    off: u64,
    len: u32,
    ptrans: *mut u32,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let (tx, rx) = channel();
    s.fs.read(
        &req(),
        h.ino(),
        h.fh(),
        off,
        len,
        h.flags,
        None,
        ReplyData::native(tx),
    );
    match wait(&rx) {
        Answer::Data(d) => {
            let n = d.len().min(len as usize);
            // safety: buf holds len writable bytes and ptrans is winfsp's slot.
            unsafe {
                std::ptr::copy_nonoverlapping(d.as_ptr(), buf.cast::<u8>(), n);
                *ptrans = n as u32;
            }
            if n == 0 {
                STATUS_END_OF_FILE
            } else {
                STATUS_SUCCESS
            }
        }
        Answer::Err(e) => status_of(e),
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn write(
    fs: *mut Fs,
    ctx: Ctx,
    buf: *mut c_void,
    off: u64,
    len: u32,
    to_end: u8,
    constrained: u8,
    ptrans: *mut u32,
    info: *mut FileInfo,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let (ino, fh) = (h.ino(), h.fh());
    let (mut off, mut len) = (off, u64::from(len));
    if to_end != 0 || constrained != 0 {
        let a = match s.getattr(ino, Some(fh)) {
            Ok(a) => a,
            Err(e) => return status_of(e),
        };
        if to_end != 0 {
            off = a.size;
        }
        // paging io never extends a file
        if constrained != 0 {
            if off >= a.size {
                // safety: ptrans is winfsp's slot.
                unsafe { *ptrans = 0 };
                fill(info, &a);
                return STATUS_SUCCESS;
            }
            len = len.min(a.size - off);
        }
    }
    // safety: buf holds len readable bytes for the call.
    let data = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len as usize) };
    let mut done = 0usize;
    while done < data.len() {
        let chunk = &data[done..data.len().min(done + s.max_write as usize)];
        let (tx, rx) = channel();
        s.fs.write(
            &req(),
            ino,
            fh,
            off + done as u64,
            chunk,
            WriteFlags::empty(),
            h.flags,
            None,
            ReplyWrite::native(tx),
        );
        match wait(&rx) {
            Answer::Write(0) => break,
            Answer::Write(n) => done += n as usize,
            Answer::Err(e) if done == 0 => return status_of(e),
            _ => break,
        }
    }
    // safety: ptrans is winfsp's slot.
    unsafe { *ptrans = done as u32 };
    match s.getattr(ino, Some(fh)) {
        Ok(a) => {
            fill(info, &a);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

unsafe extern "system" fn flush(fs: *mut Fs, ctx: Ctx, info: *mut FileInfo) -> NTSTATUS {
    if ctx.is_null() {
        return STATUS_SUCCESS;
    }
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let (ino, fh) = (h.ino(), h.fh());
    if h.kind() == FileType::RegularFile {
        let (tx, rx) = channel();
        s.fs.fsync(&req(), ino, fh, false, ReplyEmpty::native(tx));
        if let Err(e) = s.empty(&rx) {
            return status_of(e);
        }
    }
    match s.getattr(ino, Some(fh)) {
        Ok(a) => {
            fill(info, &a);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

unsafe extern "system" fn get_file_info(fs: *mut Fs, ctx: Ctx, info: *mut FileInfo) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let (ino, fh) = {
        let st = lock(&h.state);
        (st.ino, st.fh)
    };
    match s.getattr(ino, fh) {
        Ok(a) => {
            fill(info, &a);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn set_basic_info(
    fs: *mut Fs,
    ctx: Ctx,
    attrs: u32,
    _creation: u64,
    access: u64,
    write: u64,
    _change: u64,
    info: *mut FileInfo,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let ino = h.ino();
    let cur = match s.getattr(ino, None) {
        Ok(a) => a,
        Err(e) => return status_of(e),
    };
    let mode = (attrs != INVALID_FILE_ATTRIBUTES && cur.kind == FileType::RegularFile).then(|| {
        let perm = u32::from(cur.perm);
        if attrs & FILE_ATTRIBUTE_READONLY != 0 {
            perm & !0o222
        } else {
            perm | 0o200
        }
    });
    let mode = mode.filter(|m| *m != u32::from(cur.perm));
    let at = (access != 0).then(|| TimeOrNow::SpecificTime(sys_of(access)));
    let mt = (write != 0).then(|| TimeOrNow::SpecificTime(sys_of(write)));
    if mode.is_none() && at.is_none() && mt.is_none() {
        fill(info, &cur);
        return STATUS_SUCCESS;
    }
    let fh = (h.kind() == FileType::RegularFile).then(|| h.fh());
    match setattr(s, ino, fh, mode, None, at, mt) {
        Ok(a) => {
            fill(info, &a);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

unsafe extern "system" fn set_file_size(
    fs: *mut Fs,
    ctx: Ctx,
    size: u64,
    alloc: u8,
    info: *mut FileInfo,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let (ino, fh) = (h.ino(), h.fh());
    let cur = match s.getattr(ino, Some(fh)) {
        Ok(a) => a,
        Err(e) => return status_of(e),
    };
    // an allocation size only truncates when it is below the file size, as on ntfs
    if alloc != 0 && size >= cur.size {
        fill(info, &cur);
        return STATUS_SUCCESS;
    }
    match setattr(s, ino, Some(fh), None, Some(size), None, None) {
        Ok(a) => {
            fill(info, &a);
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

unsafe extern "system" fn rename(
    fs: *mut Fs,
    ctx: Ctx,
    name: PWSTR,
    new_name: PWSTR,
    replace: u8,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let (from, to) = (wstr(name), wstr(new_name));
    let (Some((fp, fl)), Some((tp, tl))) = (split_last(&from), split_last(&to)) else {
        return STATUS_OBJECT_NAME_INVALID;
    };
    let mut held = Held(Vec::new(), s);
    let fdir = match s.walk(&fp, &mut held) {
        Ok((ino, _)) => ino,
        Err(w) => return w.status(),
    };
    let tdir = match s.walk(&tp, &mut held) {
        Ok((ino, _)) => ino,
        Err(w) => return w.status(),
    };
    if replace != 0 {
        // ntfs never replaces a directory by rename, while the posix rename would replace an empty one
        match s.lookup(tdir, tl) {
            Ok(t) => {
                s.forget(t.ino);
                if t.kind == FileType::Directory && t.ino != h.ino() {
                    return STATUS_ACCESS_DENIED;
                }
            }
            Err(Errno::ENOENT) => {}
            Err(e) => return status_of(e),
        }
    }
    let flags = if replace != 0 {
        RenameFlags::empty()
    } else {
        RenameFlags::RENAME_NOREPLACE
    };
    let (tx, rx) = channel();
    s.fs.rename(
        &req(),
        fdir,
        OsStr::new(fl),
        tdir,
        OsStr::new(tl),
        flags,
        None,
        ReplyEmpty::native(tx),
    );
    match s.empty(&rx) {
        Ok(()) => {
            lock(&s.names).insert(h.ino().0, (tdir.0, tl.to_owned()));
            STATUS_SUCCESS
        }
        Err(e) => status_of(e),
    }
}

unsafe extern "system" fn get_security(
    fs: *mut Fs,
    _ctx: Ctx,
    sd: PSECURITY_DESCRIPTOR,
    psize: *mut usize,
) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    if psize.is_null() {
        return STATUS_SUCCESS;
    }
    match put(&s.sd, sd, psize) {
        STATUS_BUFFER_TOO_SMALL => STATUS_BUFFER_OVERFLOW,
        st => st,
    }
}

fn page(s: &Server, ino: INodeNo, fh: FileHandle, offset: u64) -> Result<Vec<DirEnt>, Errno> {
    let (tx, rx) = channel();
    s.fs.readdirplus(
        &req(),
        ino,
        fh,
        offset,
        ReplyDirectoryPlus::native(tx, DIR_PAGE),
    );
    match wait(&rx) {
        Answer::Dir(d) => Ok(d),
        Answer::Err(e) => Err(e),
        _ => Err(Errno::EIO),
    }
}

fn dir_info(name: &str, info: FileInfo, next: u64) -> Vec<u64> {
    let w: Vec<u16> = name.encode_utf16().collect();
    let size = std::mem::size_of::<DirInfoHead>() + w.len() * 2;
    let mut buf = vec![0u64; size.div_ceil(8)];
    let head = DirInfoHead {
        size: size as u16,
        file_info: info,
        next_offset: next,
        padding: [0; 16],
    };
    // safety: buf is 8-aligned and holds the header followed by the name.
    unsafe {
        buf.as_mut_ptr().cast::<DirInfoHead>().write(head);
        std::ptr::copy_nonoverlapping(
            w.as_ptr().cast::<u8>(),
            buf.as_mut_ptr()
                .cast::<u8>()
                .add(std::mem::size_of::<DirInfoHead>()),
            w.len() * 2,
        );
    }
    buf
}

// the marker is the offset to resume from, so a listing continues from the guest's own readdir offsets
unsafe extern "system" fn read_directory(
    fs: *mut Fs,
    ctx: Ctx,
    _pattern: PWSTR,
    marker: PWSTR,
    buf: *mut c_void,
    len: u32,
    ptrans: *mut u32,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    let ino = h.ino();
    // safety: with DirectoryMarkerAsNextOffset the marker is a pointer to a u64 offset.
    let mut offset = if marker.is_null() {
        0
    } else {
        unsafe { marker.cast::<u64>().read_unaligned() }
    };
    loop {
        let ents = match page(s, ino, h.fh(), offset) {
            Ok(e) => e,
            Err(e) => return status_of(e),
        };
        if ents.is_empty() {
            // safety: a null entry marks the end of the listing in winfsp's buffer.
            unsafe { (s.api.add_dir_info)(null_mut(), buf, len, ptrans) };
            return STATUS_SUCCESS;
        }
        let next = deliver(
            &ents,
            |e| {
                let dots = is_dots(e);
                if !dots {
                    lock(&s.names).insert(e.ino.0, (ino.0, e.name.clone()));
                }
                if dots && ino == INodeNo::ROOT {
                    return false;
                }
                let info = e.attr.as_ref().map(info_of).unwrap_or_default();
                let mut d = dir_info(&e.name, info, e.next);
                // safety: d is a complete dir info; winfsp copies it into buf when it fits.
                unsafe { (s.api.add_dir_info)(d.as_mut_ptr().cast(), buf, len, ptrans) == 0 }
            },
            |ino| s.forget(ino),
        );
        match next {
            Some(n) => offset = n,
            None => return STATUS_SUCCESS,
        }
    }
}

fn is_dots(e: &DirEnt) -> bool {
    e.name == "." || e.name == ".."
}

// hands a page over entry by entry until the buffer is full and returns the offset to resume from, or none once full;
// readdirplus counted a lookup for every entry but the dot names, so every such entry is forgotten whether or not it fit
fn deliver(
    ents: &[DirEnt],
    mut visit: impl FnMut(&DirEnt) -> bool,
    mut forget: impl FnMut(INodeNo),
) -> Option<u64> {
    let mut offset = 0;
    for (i, e) in ents.iter().enumerate() {
        let full = visit(e);
        if !is_dots(e) {
            forget(e.ino);
        }
        if full {
            for rest in ents[i + 1..].iter().filter(|r| !is_dots(r)) {
                forget(rest.ino);
            }
            return None;
        }
        offset = e.next;
    }
    Some(offset)
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn resolve_reparse_points(
    fs: *mut Fs,
    name: PWSTR,
    index: u32,
    resolve_last: u8,
    iosb: *mut IO_STATUS_BLOCK,
    buf: *mut c_void,
    psize: *mut usize,
) -> NTSTATUS {
    // safety: fs is the dispatching volume.
    let s = unsafe { server(fs) };
    // safety: every pointer is winfsp's own for this call.
    unsafe {
        (s.api.resolve_reparse_points)(
            fs,
            BY_NAME,
            null_mut(),
            name,
            index,
            resolve_last,
            iosb,
            buf,
            psize,
        )
    }
}

unsafe extern "system" fn get_reparse_point(
    fs: *mut Fs,
    ctx: Ctx,
    _name: PWSTR,
    buf: *mut c_void,
    psize: *mut usize,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    if h.kind() != FileType::Symlink {
        return STATUS_NOT_A_REPARSE_POINT;
    }
    match s.readlink(h.ino()) {
        Ok(t) => put(&symlink_data(&t), buf, psize),
        Err(e) => status_of(e),
    }
}

// a relative ntfs symlink reparse buffer's target in posix spelling
fn target_of(data: &[u8]) -> Option<String> {
    let tag = u32::from_le_bytes(data.get(..4)?.try_into().ok()?);
    if tag != IO_REPARSE_TAG_SYMLINK {
        return None;
    }
    let u16_at =
        |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?) as usize);
    let (off, len) = (u16_at(8)?, u16_at(10)?);
    let flags = u32::from_le_bytes(data.get(16..20)?.try_into().ok()?);
    if flags & SYMLINK_FLAG_RELATIVE == 0 {
        return None;
    }
    let raw = data.get(20 + off..20 + off + len)?;
    let w: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    Some(String::from_utf16(&w).ok()?.replace('\\', "/"))
}

// windows makes a symlink by creating a file and then giving it reparse data; the guest gets a real symlink in its place
unsafe extern "system" fn set_reparse_point(
    fs: *mut Fs,
    ctx: Ctx,
    name: PWSTR,
    buf: *mut c_void,
    size: usize,
) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    // safety: buf holds size bytes of reparse data for the call.
    let data = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), size) };
    let Some(target) = target_of(data) else {
        return STATUS_ACCESS_DENIED;
    };
    let path = wstr(name);
    let Some((parent, last)) = split_last(&path) else {
        return STATUS_OBJECT_NAME_INVALID;
    };
    let mut held = Held(Vec::new(), s);
    let dir = match s.walk(&parent, &mut held) {
        Ok((ino, _)) => ino,
        Err(w) => return w.status(),
    };
    // the placeholder's guest handle is released first; the handle carries none afterwards
    let (placeholder, ino, fh) = {
        let mut st = lock(&h.state);
        (st.kind, st.ino, st.fh.take())
    };
    if let Some(fh) = fh {
        let (tx, rx) = channel();
        if placeholder == FileType::Directory {
            s.fs.releasedir(&req(), ino, fh, h.flags, ReplyEmpty::native(tx));
        } else {
            s.fs.release(
                &req(),
                ino,
                fh,
                h.flags,
                None,
                false,
                ReplyEmpty::native(tx),
            );
        }
        let _ = s.empty(&rx);
    }
    let (tx, rx) = channel();
    if placeholder == FileType::Directory {
        s.fs.rmdir(&req(), dir, OsStr::new(last), ReplyEmpty::native(tx));
    } else {
        s.fs.unlink(&req(), dir, OsStr::new(last), ReplyEmpty::native(tx));
    }
    if let Err(e) = s.empty(&rx) {
        return status_of(e);
    }
    let (tx, rx) = channel();
    s.fs.symlink(
        &req(),
        dir,
        OsStr::new(last),
        Path::new(&target),
        Owner { uid: 0, gid: 0 },
        ReplyEntry::native(tx),
    );
    match wait(&rx) {
        Answer::Entry(a) => {
            lock(&s.names).insert(a.ino.0, (dir.0, last.to_owned()));
            {
                let mut st = lock(&h.state);
                st.ino = a.ino;
                st.kind = FileType::Symlink;
            }
            s.forget(ino);
            STATUS_SUCCESS
        }
        Answer::Err(e) => status_of(e),
        _ => STATUS_IO_DEVICE_ERROR,
    }
}

// a directory may only be marked for deletion while it is empty
unsafe extern "system" fn set_delete(fs: *mut Fs, ctx: Ctx, _name: PWSTR, delete: u8) -> NTSTATUS {
    // safety: fs is the dispatching volume and ctx one of its open handles.
    let (s, h) = unsafe { (server(fs), handle(ctx)) };
    if delete == 0 || h.kind() != FileType::Directory {
        return STATUS_SUCCESS;
    }
    match page(s, h.ino(), h.fh(), 0) {
        Ok(ents) => {
            let mut busy = false;
            for e in &ents {
                if e.name != "." && e.name != ".." {
                    busy = true;
                    s.forget(e.ino);
                }
            }
            if busy {
                STATUS_DIRECTORY_NOT_EMPTY
            } else {
                STATUS_SUCCESS
            }
        }
        Err(e) => status_of(e),
    }
}

pub fn interface() -> &'static Interface {
    static IFACE: OnceLock<Interface> = OnceLock::new();
    IFACE.get_or_init(|| {
        // safety: an all-null interface is valid; winfsp answers every unset operation itself.
        let mut i: Interface = unsafe { std::mem::zeroed() };
        i.get_volume_info = Some(get_volume_info);
        i.get_security_by_name = Some(get_security_by_name);
        i.create = Some(create);
        i.open = Some(open);
        i.overwrite = Some(overwrite);
        i.cleanup = Some(cleanup);
        i.close = Some(close);
        i.read = Some(read);
        i.write = Some(write);
        i.flush = Some(flush);
        i.get_file_info = Some(get_file_info);
        i.set_basic_info = Some(set_basic_info);
        i.set_file_size = Some(set_file_size);
        i.rename = Some(rename);
        i.get_security = Some(get_security);
        i.read_directory = Some(read_directory);
        i.resolve_reparse_points = Some(resolve_reparse_points);
        i.get_reparse_point = Some(get_reparse_point);
        i.set_reparse_point = Some(set_reparse_point);
        i.set_delete = Some(set_delete);
        i
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlink_reparse_data_round_trips() {
        let d = symlink_data("../lib/x.rs");
        assert_eq!(target_of(&d).as_deref(), Some("../lib/x.rs"));
        assert!(target_of(&symlink_data("/abs")).is_none());
    }

    #[test]
    fn nt_times_round_trip_at_their_resolution() {
        let t = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_700);
        assert_eq!(sys_of(nt_of(t)), t);
    }

    fn ent(ino: u64, name: &str) -> DirEnt {
        DirEnt {
            ino: INodeNo(ino),
            next: ino + 1,
            kind: FileType::RegularFile,
            name: name.to_owned(),
            attr: None,
        }
    }

    #[test]
    fn a_full_buffer_still_forgets_every_entry_of_the_page() {
        let ents = [
            ent(1, "."),
            ent(2, ".."),
            ent(10, "a"),
            ent(11, "b"),
            ent(12, "c"),
        ];
        let mut seen = 0;
        let mut forgot = Vec::new();
        let next = deliver(
            &ents,
            |_| {
                seen += 1;
                seen == 4
            },
            |i| forgot.push(i.0),
        );
        assert_eq!(next, None);
        assert_eq!(seen, 4);
        assert_eq!(forgot, [10, 11, 12]);
    }

    #[test]
    fn a_delivered_page_resumes_after_its_last_entry_and_forgets_all_but_dots() {
        let ents = [ent(1, "."), ent(10, "a"), ent(11, "b")];
        let mut forgot = Vec::new();
        let next = deliver(&ents, |_| false, |i| forgot.push(i.0));
        assert_eq!(next, Some(12));
        assert_eq!(forgot, [10, 11]);
    }

    #[test]
    fn a_path_through_a_symlink_never_answers_reparse_to_open() {
        assert_eq!(Walked::Reparse.open_status(), STATUS_OBJECT_PATH_NOT_FOUND);
        assert_eq!(Walked::NoPath.open_status(), STATUS_OBJECT_PATH_NOT_FOUND);
        assert_eq!(Walked::Reparse.status(), STATUS_REPARSE);
    }

    #[test]
    fn interface_sets_the_operations_the_guest_answers() {
        let i = interface();
        assert!(i.read_directory.is_some() && i.set_delete.is_some() && i.set_security.is_none());
    }
}
