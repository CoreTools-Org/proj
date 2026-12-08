// one-shot reply handles; an unanswered handle answers eio when dropped, like fuser's

use super::{
    ffi::{self, DarwinAttr, Lib, RawReq},
    marshal::{darwin_attr, entry_param, kind_bits, open_info, statfs_of},
    types::{Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo},
};
use crate::sys::macos::fskit::{
    Responder,
    wire::{self, DirEntry, DirPage, DirSink},
};
use std::{
    ffi::{CString, OsStr, c_int},
    io,
    os::{fd::AsFd, unix::ffi::OsStrExt},
    ptr::NonNull,
    time::Duration,
};

const DIR_BUF_MAX: usize = 16 << 20;

// a request is either libfuse's, answered through the library, or a native session's, answered as an encoded response
#[derive(Debug)]
enum Req {
    Lib(Option<NonNull<std::ffi::c_void>>),
    Native(Option<Responder>),
}

// safety: a libfuse3 request stays valid until it is replied to and may be replied to from any thread; the native variant is plain Send data.
unsafe impl Send for Req {}

impl Req {
    fn new(raw: RawReq) -> Req {
        Req::Lib(NonNull::new(raw))
    }

    fn native(res: Responder) -> Req {
        Req::Native(Some(res))
    }

    fn raw(&self) -> RawReq {
        match self {
            Req::Lib(p) => p.map_or(std::ptr::null_mut(), NonNull::as_ptr),
            Req::Native(_) => std::ptr::null_mut(),
        }
    }

    // runs the reply once, through libfuse or as the encoded body; later calls and the drop find the request already taken
    fn finish(
        &mut self,
        native: impl FnOnce() -> Vec<u8>,
        lib: impl FnOnce(&Lib, RawReq) -> c_int,
    ) {
        match self {
            Req::Lib(slot) => {
                if let Some(r) = slot.take() {
                    lib(ffi::active(), r.as_ptr());
                }
            }
            Req::Native(slot) => {
                if let Some(res) = slot.take() {
                    res.ok(native());
                }
            }
        }
    }

    fn page(&mut self, page: DirPage) {
        if let Req::Native(slot) = self
            && let Some(res) = slot.take()
        {
            res.dir(page);
        }
    }

    fn error(&mut self, err: Errno) {
        match self {
            Req::Lib(slot) => {
                if let Some(r) = slot.take() {
                    // safety: r is the live request just taken and this is its only reply.
                    unsafe { (ffi::active().reply_err)(r.as_ptr(), err.code()) };
                }
            }
            Req::Native(slot) => {
                if let Some(res) = slot.take() {
                    res.err(err.code());
                }
            }
        }
    }
}

impl Drop for Req {
    fn drop(&mut self) {
        self.error(Errno::EIO);
    }
}

// uninhabited: kernel passthrough is not offered through macfuse, so no backing id can exist
#[derive(Debug)]
pub enum BackingId {}

fn no_passthrough() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "kernel passthrough is not available through macFUSE",
    )
}

fn open_body(fh: FileHandle, flags: FopenFlags) -> Vec<u8> {
    let mut b = Vec::with_capacity(12);
    wire::put_u64(&mut b, fh.0);
    wire::put_u32(&mut b, flags.bits());
    b
}

#[derive(Debug)]
pub struct ReplyEmpty {
    req: Req,
}

impl ReplyEmpty {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    pub fn ok(mut self) {
        // safety: r is the live request taken by finish; an error code of zero is success.
        self.req
            .finish(Vec::new, |l, r| unsafe { (l.reply_err)(r, 0) });
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyData {
    req: Req,
    link: bool,
}

impl ReplyData {
    pub(super) fn new(raw: RawReq) -> Self {
        Self {
            req: Req::new(raw),
            link: false,
        }
    }

    pub(super) fn link(raw: RawReq) -> Self {
        Self {
            req: Req::new(raw),
            link: true,
        }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
            link: false,
        }
    }

    pub fn data(mut self, data: &[u8]) {
        let link = self.link;
        self.req.finish(
            || {
                let mut b = Vec::with_capacity(4 + data.len());
                wire::put_bytes(&mut b, data);
                b
            },
            |l, r| {
                if link {
                    match CString::new(data) {
                        // safety: r is the live request taken by finish and target is nul-terminated.
                        Ok(target) => unsafe { (l.reply_readlink)(r, target.as_ptr()) },
                        // safety: r is the live request taken by finish.
                        Err(_) => unsafe { (l.reply_err)(r, libc::EIO) },
                    }
                } else {
                    // safety: r is the live request taken by finish and data is a readable slice that libfuse copies.
                    unsafe { (l.reply_buf)(r, data.as_ptr().cast(), data.len()) }
                }
            },
        );
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyEntry {
    req: Req,
}

impl ReplyEntry {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    pub fn entry(mut self, ttl: &Duration, attr: &FileAttr, generation: Generation) {
        self.req.finish(
            || {
                let mut b = Vec::with_capacity(wire::ATTR_LEN + 16);
                wire::put_entry(&mut b, attr, ttl, generation.0);
                b
            },
            |l, r| {
                let e = entry_param(ttl, attr, generation);
                // safety: r is the live request taken by finish and e outlives the call, which copies it.
                unsafe { (l.reply_entry)(r, &e) }
            },
        );
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyAttr {
    req: Req,
}

impl ReplyAttr {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    pub fn attr(mut self, ttl: &Duration, attr: &FileAttr) {
        self.req.finish(
            || {
                let mut b = Vec::with_capacity(wire::ATTR_LEN);
                wire::put_attr(&mut b, attr, ttl);
                b
            },
            |l, r| {
                let a: DarwinAttr = darwin_attr(attr);
                // safety: r is the live request taken by finish and a outlives the call, which copies it.
                unsafe { (l.reply_attr)(r, &a, ttl.as_secs_f64()) }
            },
        );
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyOpen {
    req: Req,
}

impl ReplyOpen {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    pub fn opened(mut self, fh: FileHandle, flags: FopenFlags) {
        self.req.finish(
            || open_body(fh, flags),
            |l, r| {
                let fi = open_info(fh, flags);
                // safety: r is the live request taken by finish and fi outlives the call, which copies it.
                unsafe { (l.reply_open)(r, &fi) }
            },
        );
    }

    pub fn open_backing(&self, _fd: impl AsFd) -> io::Result<BackingId> {
        Err(no_passthrough())
    }

    pub fn opened_passthrough(self, _fh: FileHandle, _flags: FopenFlags, backing_id: &BackingId) {
        match *backing_id {}
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyWrite {
    req: Req,
}

impl ReplyWrite {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    pub fn written(mut self, size: u32) {
        self.req.finish(
            || size.to_le_bytes().to_vec(),
            // safety: r is the live request taken by finish; the count is plain data.
            |l, r| unsafe { (l.reply_write)(r, size as usize) },
        );
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyStatfs {
    req: Req,
}

impl ReplyStatfs {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    // darwin's statfs has no name length field, so only a native session carries it
    #[allow(clippy::too_many_arguments)]
    pub fn statfs(
        mut self,
        blocks: u64,
        bfree: u64,
        bavail: u64,
        files: u64,
        ffree: u64,
        bsize: u32,
        namelen: u32,
        frsize: u32,
    ) {
        self.req.finish(
            || {
                let mut b = Vec::with_capacity(52);
                for v in [blocks, bfree, bavail, files, ffree] {
                    wire::put_u64(&mut b, v);
                }
                for v in [bsize, namelen, frsize] {
                    wire::put_u32(&mut b, v);
                }
                b
            },
            |l, r| {
                let st = statfs_of(blocks, bfree, bavail, files, ffree, bsize, frsize);
                // safety: r is the live request taken by finish and st outlives the call, which copies it.
                unsafe { (l.reply_statfs)(r, &st) }
            },
        );
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyCreate {
    req: Req,
}

impl ReplyCreate {
    pub(super) fn new(raw: RawReq) -> Self {
        Self { req: Req::new(raw) }
    }

    pub fn native(res: Responder) -> Self {
        Self {
            req: Req::native(res),
        }
    }

    pub fn created(
        mut self,
        ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
        fh: FileHandle,
        flags: FopenFlags,
    ) {
        self.req.finish(
            || {
                let mut b = Vec::with_capacity(wire::ATTR_LEN + 28);
                wire::put_entry(&mut b, attr, ttl, generation.0);
                b.extend_from_slice(&open_body(fh, flags));
                b
            },
            |l, r| {
                let e = entry_param(ttl, attr, generation);
                let fi = open_info(fh, flags);
                // safety: r is the live request taken by finish; e and fi outlive the call, which copies them.
                unsafe { (l.reply_create)(r, &e, &fi) }
            },
        );
    }

    pub fn open_backing(&self, _fd: impl AsFd) -> io::Result<BackingId> {
        Err(no_passthrough())
    }

    pub fn created_passthrough(
        self,
        _ttl: &Duration,
        _attr: &FileAttr,
        _generation: Generation,
        _fh: FileHandle,
        _flags: FopenFlags,
        backing_id: &BackingId,
    ) {
        match *backing_id {}
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

fn dir_buffer(size: usize) -> Vec<u8> {
    vec![0; size.min(DIR_BUF_MAX)]
}

#[derive(Debug)]
pub struct ReplyDirectory {
    req: Req,
    buf: Vec<u8>,
    used: usize,
    native: Option<DirSink>,
}

impl ReplyDirectory {
    pub(super) fn new(raw: RawReq, size: usize) -> Self {
        Self {
            req: Req::new(raw),
            buf: dir_buffer(size),
            used: 0,
            native: None,
        }
    }

    // a native listing collects entries instead of packing libfuse's byte format; cap bounds their encoded size
    pub fn native(res: Responder, cap: usize) -> Self {
        Self {
            req: Req::native(res),
            buf: Vec::new(),
            used: 0,
            native: Some(DirSink::new(cap.min(DIR_BUF_MAX))),
        }
    }

    pub fn remaining_capacity(&self) -> usize {
        match &self.native {
            Some(sink) => sink.remaining(),
            None => self.buf.len() - self.used,
        }
    }

    #[must_use]
    pub fn add<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        kind: FileType,
        name: T,
    ) -> bool {
        if let Some(sink) = &mut self.native {
            return sink.push(DirEntry {
                ino: ino.0,
                next: offset,
                kind,
                name: name.as_ref().as_bytes().to_vec(),
                attr: None,
            });
        }
        let Ok(name) = CString::new(name.as_ref().as_bytes()) else {
            return false;
        };
        let attr = DarwinAttr {
            ino: ino.0,
            mode: kind_bits(kind),
            ..DarwinAttr::default()
        };
        let room = self.buf.len() - self.used;
        let raw = self.req.raw();
        let tail = &mut self.buf[self.used..];
        // safety: raw is the live request, tail is room writable bytes, and an entry that does not fit is not written.
        let need = unsafe {
            (ffi::active().add_direntry)(
                raw,
                tail.as_mut_ptr().cast(),
                room,
                name.as_ptr(),
                &attr,
                offset as i64,
            )
        };
        if need > room {
            return true;
        }
        self.used += need;
        false
    }

    pub fn ok(mut self) {
        if let Some(sink) = self.native.take() {
            self.req.page(sink.finish());
            return;
        }
        let Self { req, buf, used, .. } = &mut self;
        // safety: r is the live request taken by finish and the first used bytes of buf are initialised.
        req.finish(Vec::new, |l, r| unsafe {
            (l.reply_buf)(r, buf.as_ptr().cast(), *used)
        });
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[derive(Debug)]
pub struct ReplyDirectoryPlus {
    req: Req,
    buf: Vec<u8>,
    used: usize,
    native: Option<DirSink>,
}

impl ReplyDirectoryPlus {
    pub(super) fn new(raw: RawReq, size: usize) -> Self {
        Self {
            req: Req::new(raw),
            buf: dir_buffer(size),
            used: 0,
            native: None,
        }
    }

    pub fn native(res: Responder, cap: usize) -> Self {
        Self {
            req: Req::native(res),
            buf: Vec::new(),
            used: 0,
            native: Some(DirSink::new(cap.min(DIR_BUF_MAX))),
        }
    }

    pub fn remaining_capacity(&self) -> usize {
        match &self.native {
            Some(sink) => sink.remaining(),
            None => self.buf.len() - self.used,
        }
    }

    pub fn add<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        name: T,
        ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
    ) -> bool {
        if let Some(sink) = &mut self.native {
            return sink.push(DirEntry {
                ino: ino.0,
                next: offset,
                kind: attr.kind,
                name: name.as_ref().as_bytes().to_vec(),
                attr: Some((*attr, *ttl)),
            });
        }
        let Ok(name) = CString::new(name.as_ref().as_bytes()) else {
            return false;
        };
        let mut e = entry_param(ttl, attr, generation);
        e.ino = ino.0;
        let room = self.buf.len() - self.used;
        let raw = self.req.raw();
        let tail = &mut self.buf[self.used..];
        // safety: raw is the live request, tail is room writable bytes, and an entry that does not fit is not written.
        let need = unsafe {
            (ffi::active().add_direntry_plus)(
                raw,
                tail.as_mut_ptr().cast(),
                room,
                name.as_ptr(),
                &e,
                offset as i64,
            )
        };
        if need > room {
            return true;
        }
        self.used += need;
        false
    }

    pub fn ok(mut self) {
        if let Some(sink) = self.native.take() {
            self.req.page(sink.finish());
            return;
        }
        let Self { req, buf, used, .. } = &mut self;
        // safety: r is the live request taken by finish and the first used bytes of buf are initialised.
        req.finish(Vec::new, |l, r| unsafe {
            (l.reply_buf)(r, buf.as_ptr().cast(), *used)
        });
    }

    pub fn error(mut self, err: Errno) {
        self.req.error(err);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::macos::fskit::Outcome;
    use std::time::UNIX_EPOCH;

    fn attr() -> FileAttr {
        FileAttr {
            ino: INodeNo(5),
            size: 3,
            blocks: 1,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0o600,
            nlink: 1,
            uid: 1,
            gid: 2,
            rdev: 0,
            blksize: 512,
            flags: 0,
        }
    }

    fn body(out: Outcome) -> Vec<u8> {
        match out {
            Outcome::Body(b) => b,
            other => panic!("expected a body, got {other:?}"),
        }
    }

    #[test]
    fn directory_buffers_are_bounded() {
        assert_eq!(dir_buffer(4096).len(), 4096);
        assert_eq!(dir_buffer(usize::MAX).len(), DIR_BUF_MAX);
    }

    #[test]
    fn a_reply_without_a_request_is_inert() {
        let mut dir = ReplyDirectory::new(std::ptr::null_mut(), 128);
        assert_eq!(dir.remaining_capacity(), 128);
        dir.used = 100;
        assert_eq!(dir.remaining_capacity(), 28);
        drop(dir);
        ReplyEmpty::new(std::ptr::null_mut()).ok();
    }

    #[test]
    fn native_replies_encode_the_spec_bodies() {
        let ttl = Duration::from_millis(1500);
        let (res, rx) = Responder::slot();
        ReplyEmpty::native(res).ok();
        assert!(body(rx.recv().unwrap()).is_empty());

        let (res, rx) = Responder::slot();
        ReplyData::native(res).data(b"abc");
        assert_eq!(body(rx.recv().unwrap()), [3, 0, 0, 0, b'a', b'b', b'c']);

        let (res, rx) = Responder::slot();
        ReplyWrite::native(res).written(0x0102);
        assert_eq!(body(rx.recv().unwrap()), [2, 1, 0, 0]);

        let (res, rx) = Responder::slot();
        ReplyOpen::native(res).opened(FileHandle(9), FopenFlags::FOPEN_KEEP_CACHE);
        assert_eq!(
            body(rx.recv().unwrap()),
            [9, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0]
        );

        let (res, rx) = Responder::slot();
        ReplyAttr::native(res).attr(&ttl, &attr());
        let b = body(rx.recv().unwrap());
        assert_eq!(b.len(), wire::ATTR_LEN);
        assert_eq!(&b[b.len() - 8..], 1500u64.to_le_bytes());

        let (res, rx) = Responder::slot();
        ReplyEntry::native(res).entry(&ttl, &attr(), Generation(7));
        let b = body(rx.recv().unwrap());
        assert_eq!(b.len(), wire::ATTR_LEN + 16);
        assert_eq!(&b[wire::ATTR_LEN..wire::ATTR_LEN + 8], 7u64.to_le_bytes());
        assert_eq!(&b[wire::ATTR_LEN + 8..], 1500u64.to_le_bytes());

        let (res, rx) = Responder::slot();
        ReplyCreate::native(res).created(
            &ttl,
            &attr(),
            Generation(1),
            FileHandle(4),
            FopenFlags::empty(),
        );
        let b = body(rx.recv().unwrap());
        assert_eq!(b.len(), wire::ATTR_LEN + 16 + 12);
        assert_eq!(b[wire::ATTR_LEN + 16], 4);

        let (res, rx) = Responder::slot();
        ReplyStatfs::native(res).statfs(1, 2, 3, 4, 5, 6, 7, 8);
        let b = body(rx.recv().unwrap());
        assert_eq!(b.len(), 52);
        assert_eq!(&b[40..], [6, 0, 0, 0, 7, 0, 0, 0, 8, 0, 0, 0]);
    }

    #[test]
    fn a_native_reply_answers_once_and_eio_when_dropped() {
        let (res, rx) = Responder::slot();
        ReplyEntry::native(res).error(Errno::ENOENT);
        assert!(matches!(rx.recv().unwrap(), Outcome::Err(e) if e == libc::ENOENT));

        let (res, rx) = Responder::slot();
        drop(ReplyAttr::native(res));
        assert!(matches!(rx.recv().unwrap(), Outcome::Err(e) if e == libc::EIO));

        let (res, rx) = Responder::slot();
        let reply = ReplyWrite::native(res);
        reply.written(1);
        assert!(matches!(rx.recv().unwrap(), Outcome::Body(_)));
        assert!(rx.recv().is_err());
    }

    #[test]
    fn native_directories_collect_entries_until_full() {
        let (res, rx) = Responder::slot();
        let mut dir = ReplyDirectory::native(res, 64);
        assert_eq!(dir.remaining_capacity(), 64);
        assert!(!dir.add(INodeNo(2), 1, FileType::Directory, "a"));
        assert!(!dir.add(INodeNo(3), 2, FileType::RegularFile, "b"));
        assert!(dir.add(
            INodeNo(4),
            3,
            FileType::RegularFile,
            "this name is long enough to overflow"
        ));
        dir.ok();
        let Outcome::Dir(page) = rx.recv().unwrap() else {
            panic!("expected a page");
        };
        assert!(page.full);
        let names: Vec<&[u8]> = page.entries.iter().map(|e| e.name.as_slice()).collect();
        assert_eq!(names, [b"a".as_slice(), b"b"]);
        assert_eq!(page.entries[1].next, 2);
        assert!(page.entries.iter().all(|e| e.attr.is_none()));

        let (res, rx) = Responder::slot();
        let mut plus = ReplyDirectoryPlus::native(res, 4096);
        assert!(!plus.add(
            INodeNo(5),
            9,
            "f",
            &Duration::from_secs(1),
            &attr(),
            Generation(0)
        ));
        plus.ok();
        let Outcome::Dir(page) = rx.recv().unwrap() else {
            panic!("expected a page");
        };
        assert!(!page.full);
        assert_eq!(page.entries[0].kind, FileType::RegularFile);
        assert_eq!(
            page.entries[0].attr.map(|(a, t)| (a.size, t)),
            Some((3, Duration::from_secs(1)))
        );
    }
}
