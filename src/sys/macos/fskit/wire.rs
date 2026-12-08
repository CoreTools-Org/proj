// the frames and typed bodies of the native fskit transport, laid out as in the shared spec; every integer is little-endian

use crate::sys::macos::fuse3::{FileAttr, FileType};
use std::{
    fmt,
    io::{self, Read},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const MAX_FRAME: u32 = 64 << 20;
pub const REQ_HEAD: usize = 14;
pub const ATTR_LEN: usize = 107;

pub mod op {
    pub const INIT: u16 = 1;
    pub const LOOKUP: u16 = 2;
    pub const FORGET: u16 = 3;
    pub const GETATTR: u16 = 4;
    pub const SETATTR: u16 = 5;
    pub const READLINK: u16 = 6;
    pub const MKDIR: u16 = 7;
    pub const UNLINK: u16 = 8;
    pub const RMDIR: u16 = 9;
    pub const SYMLINK: u16 = 10;
    pub const RENAME: u16 = 11;
    pub const LINK: u16 = 12;
    pub const OPEN: u16 = 13;
    pub const READ: u16 = 14;
    pub const WRITE: u16 = 15;
    pub const FLUSH: u16 = 16;
    pub const RELEASE: u16 = 17;
    pub const FSYNC: u16 = 18;
    pub const DIRLIST: u16 = 19;
    pub const DIRDONE: u16 = 20;
    pub const STATFS: u16 = 21;
    pub const CREATE: u16 = 22;
    pub const FALLOCATE: u16 = 23;
    pub const DESTROY: u16 = 24;
    pub const NOTIFIED: u16 = 25;
}

// unsolicited proj -> module frames: response-shaped, id 0, the errno field naming the kind, the body led by a sequence number the module acknowledges with NOTIFIED
pub mod notify {
    pub const ID: u32 = 0;
    pub const INVAL_INODE: i32 = 1;
    pub const INVAL_ENTRY: i32 = 2;
    pub const DELETE: i32 = 3;
}

pub mod valid {
    pub const MODE: u32 = 1;
    pub const UID: u32 = 2;
    pub const GID: u32 = 4;
    pub const SIZE: u32 = 8;
    pub const CRTIME: u32 = 64;
    pub const FLAGS: u32 = 128;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtoError {
    Short,
    Trailing,
    FrameSize(u32),
    Kind(u8),
    Time,
    Op(u16),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::Short => f.write_str("a frame body ended early"),
            ProtoError::Trailing => f.write_str("a frame body has trailing bytes"),
            ProtoError::FrameSize(n) => write!(f, "a frame length of {n} is out of range"),
            ProtoError::Kind(k) => write!(f, "{k} is not a known kind"),
            ProtoError::Time => f.write_str("a time has more than a billion nanoseconds"),
            ProtoError::Op(o) => write!(f, "{o} is not a known operation"),
        }
    }
}

impl std::error::Error for ProtoError {}

impl From<ProtoError> for io::Error {
    fn from(e: ProtoError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

// times saturate here instead of at i64's ends so later arithmetic cannot overflow
const TIME_BOUND: i64 = 1 << 60;

fn bounded_secs(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(TIME_BOUND).min(TIME_BOUND)
}

pub fn split_time(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (bounded_secs(d.as_secs()), d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = bounded_secs(d.as_secs());
            match d.subsec_nanos() {
                0 => (-secs, 0),
                n => (-secs - 1, 1_000_000_000 - n),
            }
        }
    }
}

pub fn join_time(sec: i64, nsec: u32) -> SystemTime {
    let nsec = nsec.min(999_999_999);
    let sec = sec.clamp(-TIME_BOUND, TIME_BOUND);
    if sec >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(sec.unsigned_abs(), nsec))
            .unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(sec.unsigned_abs()))
            .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nsec))))
            .unwrap_or(UNIX_EPOCH)
    }
}

fn checked_time(sec: i64, nsec: u32) -> Result<SystemTime, ProtoError> {
    if nsec >= 1_000_000_000 {
        return Err(ProtoError::Time);
    }
    Ok(join_time(sec, nsec))
}

pub fn kind_code(kind: FileType) -> u8 {
    match kind {
        FileType::RegularFile => 1,
        FileType::Directory => 2,
        FileType::Symlink => 3,
        FileType::NamedPipe => 4,
        FileType::CharDevice => 5,
        FileType::BlockDevice => 6,
        FileType::Socket => 7,
    }
}

pub fn kind_of(code: u8) -> Result<FileType, ProtoError> {
    match code {
        1 => Ok(FileType::RegularFile),
        2 => Ok(FileType::Directory),
        3 => Ok(FileType::Symlink),
        4 => Ok(FileType::NamedPipe),
        5 => Ok(FileType::CharDevice),
        6 => Ok(FileType::BlockDevice),
        7 => Ok(FileType::Socket),
        k => Err(ProtoError::Kind(k)),
    }
}

pub fn ttl_ms(ttl: &Duration) -> u64 {
    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)
}

pub struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.buf.len() < n {
            return Err(ProtoError::Short);
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtoError> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    pub fn u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u16(&mut self) -> Result<u16, ProtoError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32, ProtoError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn i32(&mut self) -> Result<i32, ProtoError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub fn u64(&mut self) -> Result<u64, ProtoError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub fn i64(&mut self) -> Result<i64, ProtoError> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], ProtoError> {
        let n = self.u32()?;
        self.take(usize::try_from(n).map_err(|_| ProtoError::Short)?)
    }

    pub fn raw_time(&mut self) -> Result<(i64, u32), ProtoError> {
        Ok((self.i64()?, self.u32()?))
    }

    pub fn time(&mut self) -> Result<SystemTime, ProtoError> {
        let (sec, nsec) = self.raw_time()?;
        checked_time(sec, nsec)
    }

    pub fn finish(self) -> Result<(), ProtoError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(ProtoError::Trailing)
        }
    }
}

pub fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

pub fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn put_bytes(out: &mut Vec<u8>, data: &[u8]) {
    put_u32(out, u32::try_from(data.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(data);
}

pub fn put_time(out: &mut Vec<u8>, t: SystemTime) {
    let (sec, nsec) = split_time(t);
    out.extend_from_slice(&sec.to_le_bytes());
    put_u32(out, nsec);
}

pub fn put_attr(out: &mut Vec<u8>, a: &FileAttr, ttl: &Duration) {
    put_u64(out, a.ino.0);
    put_u64(out, a.size);
    put_u64(out, a.blocks);
    for t in [a.atime, a.mtime, a.ctime, a.crtime] {
        put_time(out, t);
    }
    put_u8(out, kind_code(a.kind));
    put_u16(out, a.perm & 0o7777);
    put_u32(out, a.nlink);
    put_u32(out, a.uid);
    put_u32(out, a.gid);
    put_u32(out, a.rdev);
    put_u32(out, a.flags);
    put_u32(out, a.blksize);
    put_u64(out, ttl_ms(ttl));
}

pub fn put_entry(out: &mut Vec<u8>, a: &FileAttr, ttl: &Duration, generation: u64) {
    put_attr(out, a, ttl);
    put_u64(out, generation);
    put_u64(out, ttl_ms(ttl));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub next: u64,
    pub kind: FileType,
    pub name: Vec<u8>,
    pub attr: Option<(FileAttr, Duration)>,
}

impl DirEntry {
    pub fn encoded_len(&self) -> usize {
        8 + 8 + 1 + 4 + self.name.len() + 1 + self.attr.map_or(0, |_| ATTR_LEN)
    }

    pub fn is_dots(&self) -> bool {
        self.name == b"." || self.name == b".."
    }
}

pub fn put_dir_entry(out: &mut Vec<u8>, e: &DirEntry) {
    put_u64(out, e.ino);
    put_u64(out, e.next);
    put_u8(out, kind_code(e.kind));
    put_bytes(out, &e.name);
    match &e.attr {
        Some((attr, ttl)) => {
            put_u8(out, 1);
            put_attr(out, attr, ttl);
        }
        None => put_u8(out, 0),
    }
}

pub fn put_dirlist(out: &mut Vec<u8>, cursor: u64, eof: bool, entries: &[DirEntry]) {
    put_u64(out, cursor);
    put_u8(out, u8::from(eof));
    put_u32(out, u32::try_from(entries.len()).unwrap_or(u32::MAX));
    for e in entries {
        put_dir_entry(out, e);
    }
}

// what one readdir or readdirplus call produced, and whether the filesystem stopped because its buffer was full
#[derive(Debug)]
pub struct DirPage {
    pub entries: Vec<DirEntry>,
    pub full: bool,
}

// the buffer a readdir reply fills; the first entry always fits so a page makes progress
#[derive(Debug)]
pub struct DirSink {
    entries: Vec<DirEntry>,
    used: usize,
    cap: usize,
    full: bool,
}

impl DirSink {
    pub fn new(cap: usize) -> Self {
        DirSink {
            entries: Vec::new(),
            used: 0,
            cap,
            full: false,
        }
    }

    pub fn remaining(&self) -> usize {
        self.cap.saturating_sub(self.used)
    }

    // true when the entry did not fit and was not kept
    pub fn push(&mut self, e: DirEntry) -> bool {
        let n = e.encoded_len();
        if self.full || (!self.entries.is_empty() && self.used + n > self.cap) {
            self.full = true;
            return true;
        }
        self.used += n;
        self.entries.push(e);
        false
    }

    pub fn finish(self) -> DirPage {
        DirPage {
            entries: self.entries,
            full: self.full,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stamp {
    Unset,
    At(SystemTime),
    Now,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetAttrCall {
    pub ino: u64,
    pub fh: u64,
    pub valid: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: Stamp,
    pub mtime: Stamp,
    pub crtime: SystemTime,
    pub flags: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Init,
    Lookup {
        parent: u64,
        name: Vec<u8>,
    },
    Forget {
        ino: u64,
        nlookup: u64,
    },
    Getattr {
        ino: u64,
        fh: u64,
    },
    Setattr(SetAttrCall),
    Readlink {
        ino: u64,
    },
    Mkdir {
        parent: u64,
        name: Vec<u8>,
        mode: u32,
        umask: u32,
    },
    Unlink {
        parent: u64,
        name: Vec<u8>,
    },
    Rmdir {
        parent: u64,
        name: Vec<u8>,
    },
    Symlink {
        parent: u64,
        name: Vec<u8>,
        target: Vec<u8>,
    },
    Rename {
        parent: u64,
        name: Vec<u8>,
        newparent: u64,
        newname: Vec<u8>,
        flags: u32,
    },
    Link {
        ino: u64,
        newparent: u64,
        newname: Vec<u8>,
    },
    Open {
        ino: u64,
        flags: i32,
    },
    Read {
        ino: u64,
        fh: u64,
        offset: u64,
        size: u32,
    },
    Write {
        ino: u64,
        fh: u64,
        offset: u64,
        data: Vec<u8>,
    },
    Flush {
        ino: u64,
        fh: u64,
    },
    Release {
        ino: u64,
        fh: u64,
        flags: i32,
    },
    Fsync {
        ino: u64,
        fh: u64,
        datasync: bool,
    },
    Dirlist {
        ino: u64,
        cursor: u64,
        offset: u64,
        plus: bool,
    },
    Dirdone {
        ino: u64,
        cursor: u64,
    },
    Statfs {
        ino: u64,
    },
    Create {
        parent: u64,
        name: Vec<u8>,
        mode: u32,
        umask: u32,
        flags: i32,
    },
    Fallocate {
        ino: u64,
        fh: u64,
        offset: u64,
        length: u64,
        mode: i32,
    },
    Destroy,
    Notified {
        seq: u32,
        errno: i32,
    },
}

// the time is only meaningful, and only checked, for a given time
fn stamp(r: &mut Reader<'_>) -> Result<Stamp, ProtoError> {
    let kind = r.u8()?;
    let (sec, nsec) = r.raw_time()?;
    match kind {
        0 => Ok(Stamp::Unset),
        1 => Ok(Stamp::At(checked_time(sec, nsec)?)),
        2 => Ok(Stamp::Now),
        k => Err(ProtoError::Kind(k)),
    }
}

impl Call {
    pub fn decode(op: u16, body: &[u8]) -> Result<Call, ProtoError> {
        let mut r = Reader::new(body);
        let call = match op {
            op::INIT => Call::Init,
            op::LOOKUP => Call::Lookup {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
            },
            op::FORGET => Call::Forget {
                ino: r.u64()?,
                nlookup: r.u64()?,
            },
            op::GETATTR => Call::Getattr {
                ino: r.u64()?,
                fh: r.u64()?,
            },
            op::SETATTR => Call::Setattr(SetAttrCall {
                ino: r.u64()?,
                fh: r.u64()?,
                valid: r.u32()?,
                mode: r.u32()?,
                uid: r.u32()?,
                gid: r.u32()?,
                size: r.u64()?,
                atime: stamp(&mut r)?,
                mtime: stamp(&mut r)?,
                crtime: r.time()?,
                flags: r.u32()?,
            }),
            op::READLINK => Call::Readlink { ino: r.u64()? },
            op::MKDIR => Call::Mkdir {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
                mode: r.u32()?,
                umask: r.u32()?,
            },
            op::UNLINK => Call::Unlink {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
            },
            op::RMDIR => Call::Rmdir {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
            },
            op::SYMLINK => Call::Symlink {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
                target: r.bytes()?.to_vec(),
            },
            op::RENAME => Call::Rename {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
                newparent: r.u64()?,
                newname: r.bytes()?.to_vec(),
                flags: r.u32()?,
            },
            op::LINK => Call::Link {
                ino: r.u64()?,
                newparent: r.u64()?,
                newname: r.bytes()?.to_vec(),
            },
            op::OPEN => Call::Open {
                ino: r.u64()?,
                flags: r.i32()?,
            },
            op::READ => Call::Read {
                ino: r.u64()?,
                fh: r.u64()?,
                offset: r.u64()?,
                size: r.u32()?,
            },
            op::WRITE => Call::Write {
                ino: r.u64()?,
                fh: r.u64()?,
                offset: r.u64()?,
                data: r.bytes()?.to_vec(),
            },
            op::FLUSH => Call::Flush {
                ino: r.u64()?,
                fh: r.u64()?,
            },
            op::RELEASE => Call::Release {
                ino: r.u64()?,
                fh: r.u64()?,
                flags: r.i32()?,
            },
            op::FSYNC => Call::Fsync {
                ino: r.u64()?,
                fh: r.u64()?,
                datasync: r.u8()? != 0,
            },
            op::DIRLIST => Call::Dirlist {
                ino: r.u64()?,
                cursor: r.u64()?,
                offset: r.u64()?,
                plus: r.u8()? != 0,
            },
            op::DIRDONE => Call::Dirdone {
                ino: r.u64()?,
                cursor: r.u64()?,
            },
            op::STATFS => Call::Statfs { ino: r.u64()? },
            op::CREATE => Call::Create {
                parent: r.u64()?,
                name: r.bytes()?.to_vec(),
                mode: r.u32()?,
                umask: r.u32()?,
                flags: r.i32()?,
            },
            op::FALLOCATE => Call::Fallocate {
                ino: r.u64()?,
                fh: r.u64()?,
                offset: r.u64()?,
                length: r.u64()?,
                mode: r.i32()?,
            },
            op::DESTROY => Call::Destroy,
            op::NOTIFIED => Call::Notified {
                seq: r.u32()?,
                errno: r.i32()?,
            },
            other => return Err(ProtoError::Op(other)),
        };
        r.finish()?;
        Ok(call)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub id: u32,
    pub op: u16,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug)]
pub struct RawRequest {
    pub head: Header,
    pub body: Vec<u8>,
}

// false at a clean end of stream before the first byte; an end part way through is an error
fn fill<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

// None at a clean end of stream; a framing error is an error and the connection must be dropped, while a body that does not decode is left to the caller
pub fn read_request<R: Read>(r: &mut R) -> io::Result<Option<RawRequest>> {
    let mut len = [0u8; 4];
    if !fill(r, &mut len)? {
        return Ok(None);
    }
    let len = u32::from_le_bytes(len);
    if len > MAX_FRAME || (len as usize) < REQ_HEAD {
        return Err(ProtoError::FrameSize(len).into());
    }
    let mut frame = Vec::new();
    r.by_ref().take(u64::from(len)).read_to_end(&mut frame)?;
    if frame.len() != len as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let body = frame.split_off(REQ_HEAD);
    let mut h = Reader::new(&frame);
    let head = Header {
        id: h.u32()?,
        op: h.u16()?,
        uid: h.u32()?,
        gid: h.u32()?,
    };
    Ok(Some(RawRequest { head, body }))
}

pub fn response_frame(id: u32, errno: i32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + body.len());
    put_u32(&mut out, u32::try_from(8 + body.len()).unwrap_or(u32::MAX));
    put_u32(&mut out, id);
    put_i32(&mut out, errno);
    out.extend_from_slice(body);
    out
}

pub fn inval_inode_frame(seq: u32, ino: u64, offset: i64, len: i64) -> Vec<u8> {
    let mut b = Vec::with_capacity(28);
    put_u32(&mut b, seq);
    put_u64(&mut b, ino);
    put_i64(&mut b, offset);
    put_i64(&mut b, len);
    response_frame(notify::ID, notify::INVAL_INODE, &b)
}

pub fn inval_entry_frame(seq: u32, parent: u64, name: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + name.len());
    put_u32(&mut b, seq);
    put_u64(&mut b, parent);
    put_bytes(&mut b, name);
    response_frame(notify::ID, notify::INVAL_ENTRY, &b)
}

pub fn delete_frame(seq: u32, parent: u64, child: u64, name: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(24 + name.len());
    put_u32(&mut b, seq);
    put_u64(&mut b, parent);
    put_u64(&mut b, child);
    put_bytes(&mut b, name);
    response_frame(notify::ID, notify::DELETE, &b)
}

#[cfg(test)]
pub mod testkit {
    use super::*;
    use crate::sys::macos::fuse3::INodeNo;

    pub fn put_call(call: &Call) -> (u16, Vec<u8>) {
        let mut b = Vec::new();
        let op = match call {
            Call::Init => op::INIT,
            Call::Lookup { parent, name } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                op::LOOKUP
            }
            Call::Forget { ino, nlookup } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *nlookup);
                op::FORGET
            }
            Call::Getattr { ino, fh } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                op::GETATTR
            }
            Call::Setattr(s) => {
                put_u64(&mut b, s.ino);
                put_u64(&mut b, s.fh);
                put_u32(&mut b, s.valid);
                put_u32(&mut b, s.mode);
                put_u32(&mut b, s.uid);
                put_u32(&mut b, s.gid);
                put_u64(&mut b, s.size);
                for st in [s.atime, s.mtime] {
                    let (code, t) = match st {
                        Stamp::Unset => (0, UNIX_EPOCH),
                        Stamp::At(t) => (1, t),
                        Stamp::Now => (2, UNIX_EPOCH),
                    };
                    put_u8(&mut b, code);
                    put_time(&mut b, t);
                }
                put_time(&mut b, s.crtime);
                put_u32(&mut b, s.flags);
                op::SETATTR
            }
            Call::Readlink { ino } => {
                put_u64(&mut b, *ino);
                op::READLINK
            }
            Call::Mkdir {
                parent,
                name,
                mode,
                umask,
            } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                put_u32(&mut b, *mode);
                put_u32(&mut b, *umask);
                op::MKDIR
            }
            Call::Unlink { parent, name } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                op::UNLINK
            }
            Call::Rmdir { parent, name } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                op::RMDIR
            }
            Call::Symlink {
                parent,
                name,
                target,
            } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                put_bytes(&mut b, target);
                op::SYMLINK
            }
            Call::Rename {
                parent,
                name,
                newparent,
                newname,
                flags,
            } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                put_u64(&mut b, *newparent);
                put_bytes(&mut b, newname);
                put_u32(&mut b, *flags);
                op::RENAME
            }
            Call::Link {
                ino,
                newparent,
                newname,
            } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *newparent);
                put_bytes(&mut b, newname);
                op::LINK
            }
            Call::Open { ino, flags } => {
                put_u64(&mut b, *ino);
                put_i32(&mut b, *flags);
                op::OPEN
            }
            Call::Read {
                ino,
                fh,
                offset,
                size,
            } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                put_u64(&mut b, *offset);
                put_u32(&mut b, *size);
                op::READ
            }
            Call::Write {
                ino,
                fh,
                offset,
                data,
            } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                put_u64(&mut b, *offset);
                put_bytes(&mut b, data);
                op::WRITE
            }
            Call::Flush { ino, fh } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                op::FLUSH
            }
            Call::Release { ino, fh, flags } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                put_i32(&mut b, *flags);
                op::RELEASE
            }
            Call::Fsync { ino, fh, datasync } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                put_u8(&mut b, u8::from(*datasync));
                op::FSYNC
            }
            Call::Dirlist {
                ino,
                cursor,
                offset,
                plus,
            } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *cursor);
                put_u64(&mut b, *offset);
                put_u8(&mut b, u8::from(*plus));
                op::DIRLIST
            }
            Call::Dirdone { ino, cursor } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *cursor);
                op::DIRDONE
            }
            Call::Statfs { ino } => {
                put_u64(&mut b, *ino);
                op::STATFS
            }
            Call::Create {
                parent,
                name,
                mode,
                umask,
                flags,
            } => {
                put_u64(&mut b, *parent);
                put_bytes(&mut b, name);
                put_u32(&mut b, *mode);
                put_u32(&mut b, *umask);
                put_i32(&mut b, *flags);
                op::CREATE
            }
            Call::Fallocate {
                ino,
                fh,
                offset,
                length,
                mode,
            } => {
                put_u64(&mut b, *ino);
                put_u64(&mut b, *fh);
                put_u64(&mut b, *offset);
                put_u64(&mut b, *length);
                put_i32(&mut b, *mode);
                op::FALLOCATE
            }
            Call::Destroy => op::DESTROY,
            Call::Notified { seq, errno } => {
                put_u32(&mut b, *seq);
                put_i32(&mut b, *errno);
                op::NOTIFIED
            }
        };
        (op, b)
    }

    pub fn request_frame(id: u32, uid: u32, gid: u32, op: u16, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_u32(&mut out, u32::try_from(REQ_HEAD + body.len()).unwrap());
        put_u32(&mut out, id);
        put_u16(&mut out, op);
        put_u32(&mut out, uid);
        put_u32(&mut out, gid);
        out.extend_from_slice(body);
        out
    }

    pub fn call_frame(id: u32, uid: u32, gid: u32, call: &Call) -> Vec<u8> {
        let (op, body) = put_call(call);
        request_frame(id, uid, gid, op, &body)
    }

    // (id, errno, body) of the next response, or None at a clean end of stream
    pub fn read_response<R: Read>(r: &mut R) -> io::Result<Option<(u32, i32, Vec<u8>)>> {
        let mut len = [0u8; 4];
        if !fill(r, &mut len)? {
            return Ok(None);
        }
        let len = u32::from_le_bytes(len) as usize;
        assert!(len >= 8, "a response frame is at least its id and errno");
        let mut rest = vec![0u8; len];
        r.read_exact(&mut rest)?;
        let mut h = Reader::new(&rest);
        let id = h.u32().unwrap();
        let errno = h.i32().unwrap();
        Ok(Some((id, errno, rest[8..].to_vec())))
    }

    pub fn read_attr(r: &mut Reader<'_>) -> Result<(FileAttr, u64), ProtoError> {
        let ino = INodeNo(r.u64()?);
        let size = r.u64()?;
        let blocks = r.u64()?;
        let atime = r.time()?;
        let mtime = r.time()?;
        let ctime = r.time()?;
        let crtime = r.time()?;
        let kind = kind_of(r.u8()?)?;
        let perm = r.u16()?;
        let nlink = r.u32()?;
        let uid = r.u32()?;
        let gid = r.u32()?;
        let rdev = r.u32()?;
        let flags = r.u32()?;
        let blksize = r.u32()?;
        let ttl = r.u64()?;
        Ok((
            FileAttr {
                ino,
                size,
                blocks,
                atime,
                mtime,
                ctime,
                crtime,
                kind,
                perm,
                nlink,
                uid,
                gid,
                rdev,
                blksize,
                flags,
            },
            ttl,
        ))
    }

    // (attr, attr ttl ms, generation, entry ttl ms)
    pub fn read_entry(r: &mut Reader<'_>) -> Result<(FileAttr, u64, u64, u64), ProtoError> {
        let (attr, attr_ttl) = read_attr(r)?;
        let generation = r.u64()?;
        let entry_ttl = r.u64()?;
        Ok((attr, attr_ttl, generation, entry_ttl))
    }

    pub fn read_dir_entry(r: &mut Reader<'_>) -> Result<DirEntry, ProtoError> {
        let ino = r.u64()?;
        let next = r.u64()?;
        let kind = kind_of(r.u8()?)?;
        let name = r.bytes()?.to_vec();
        let attr = match r.u8()? {
            0 => None,
            _ => {
                let (a, ttl) = read_attr(r)?;
                Some((a, Duration::from_millis(ttl)))
            }
        };
        Ok(DirEntry {
            ino,
            next,
            kind,
            name,
            attr,
        })
    }

    pub fn read_dirlist(body: &[u8]) -> Result<(u64, bool, Vec<DirEntry>), ProtoError> {
        let mut r = Reader::new(body);
        let cursor = r.u64()?;
        let eof = r.u8()? != 0;
        let count = r.u32()?;
        let mut entries = Vec::new();
        for _ in 0..count {
            entries.push(read_dir_entry(&mut r)?);
        }
        r.finish()?;
        Ok((cursor, eof, entries))
    }

    pub fn sample_attr() -> FileAttr {
        FileAttr {
            ino: INodeNo(0x0102_0304_0506_0708),
            size: 0x10,
            blocks: 2,
            atime: join_time(100, 1),
            mtime: join_time(200, 2),
            ctime: join_time(300, 3),
            crtime: join_time(400, 4),
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: 501,
            gid: 20,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    // the hand-computed 107 bytes of sample_attr with a one second lifetime
    pub fn sample_attr_bytes() -> Vec<u8> {
        [
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01][..],
            &[0x10, 0, 0, 0, 0, 0, 0, 0],
            &[0x02, 0, 0, 0, 0, 0, 0, 0],
            &[0x64, 0, 0, 0, 0, 0, 0, 0, 0x01, 0, 0, 0],
            &[0xC8, 0, 0, 0, 0, 0, 0, 0, 0x02, 0, 0, 0],
            &[0x2C, 0x01, 0, 0, 0, 0, 0, 0, 0x03, 0, 0, 0],
            &[0x90, 0x01, 0, 0, 0, 0, 0, 0, 0x04, 0, 0, 0],
            &[0x01],
            &[0xA4, 0x01],
            &[0x01, 0, 0, 0],
            &[0xF5, 0x01, 0, 0],
            &[0x14, 0, 0, 0],
            &[0, 0, 0, 0],
            &[0, 0, 0, 0],
            &[0x00, 0x10, 0, 0],
            &[0xE8, 0x03, 0, 0, 0, 0, 0, 0],
        ]
        .concat()
    }
}

#[cfg(test)]
mod tests {
    use super::{testkit::*, *};
    use crate::sys::macos::fuse3::INodeNo;
    use proptest::prelude::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn an_attr_is_107_hand_computed_bytes() {
        let mut out = Vec::new();
        put_attr(&mut out, &sample_attr(), &SECOND);
        assert_eq!(out.len(), ATTR_LEN);
        assert_eq!(out, sample_attr_bytes());
    }

    #[test]
    fn a_lookup_request_is_31_hand_computed_bytes() {
        let want: Vec<u8> = [
            &[0x1F, 0, 0, 0][..],
            &[0x07, 0, 0, 0],
            &[0x02, 0],
            &[0xF5, 0x01, 0, 0],
            &[0x14, 0, 0, 0],
            &[0x01, 0, 0, 0, 0, 0, 0, 0],
            &[0x05, 0, 0, 0],
            b"hello",
        ]
        .concat();
        let call = Call::Lookup {
            parent: 1,
            name: b"hello".to_vec(),
        };
        assert_eq!(call_frame(7, 501, 20, &call), want);
        let raw = read_request(&mut &want[..]).unwrap().unwrap();
        assert_eq!(
            raw.head,
            Header {
                id: 7,
                op: op::LOOKUP,
                uid: 501,
                gid: 20
            }
        );
        assert_eq!(Call::decode(raw.head.op, &raw.body).unwrap(), call);
    }

    #[test]
    fn an_error_response_is_12_hand_computed_bytes() {
        let want: [u8; 12] = [8, 0, 0, 0, 7, 0, 0, 0, 2, 0, 0, 0];
        assert_eq!(response_frame(7, libc::ENOENT, &[]), want);
        let (id, errno, body) = read_response(&mut &want[..]).unwrap().unwrap();
        assert_eq!((id, errno, body.len()), (7, 2, 0));
    }

    #[test]
    fn an_inode_notification_is_40_hand_computed_bytes() {
        let want: Vec<u8> = [
            &[36, 0, 0, 0][..],
            &[0, 0, 0, 0],
            &[1, 0, 0, 0],
            &[5, 0, 0, 0],
            &[9, 0, 0, 0, 0, 0, 0, 0],
            &[0xFF; 8],
            &[0, 0x10, 0, 0, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(inval_inode_frame(5, 9, -1, 4096), want);
        let (id, kind, body) = read_response(&mut &want[..]).unwrap().unwrap();
        assert_eq!((id, kind), (notify::ID, notify::INVAL_INODE));
        let mut r = Reader::new(&body);
        assert_eq!(r.u32().unwrap(), 5);
        assert_eq!(
            (r.u64().unwrap(), r.i64().unwrap(), r.i64().unwrap()),
            (9, -1, 4096)
        );
        r.finish().unwrap();
    }

    #[test]
    fn entry_and_delete_notifications_carry_the_raw_name() {
        let want: Vec<u8> = [
            &[25, 0, 0, 0][..],
            &[0, 0, 0, 0],
            &[2, 0, 0, 0],
            &[3, 0, 0, 0],
            &[1, 0, 0, 0, 0, 0, 0, 0],
            &[1, 0, 0, 0],
            b"a",
        ]
        .concat();
        assert_eq!(inval_entry_frame(3, 1, b"a"), want);
        let frame = delete_frame(4, 1, 7, b"gone.txt");
        let (id, kind, body) = read_response(&mut &frame[..]).unwrap().unwrap();
        assert_eq!((id, kind), (notify::ID, notify::DELETE));
        let mut r = Reader::new(&body);
        assert_eq!(
            (r.u32().unwrap(), r.u64().unwrap(), r.u64().unwrap()),
            (4, 1, 7)
        );
        assert_eq!(r.bytes().unwrap(), b"gone.txt");
        r.finish().unwrap();
    }

    #[test]
    fn a_notified_acknowledgement_is_a_26_byte_request() {
        let want: Vec<u8> = [
            &[22, 0, 0, 0][..],
            &[0, 0, 0, 0],
            &[25, 0],
            &[0xF5, 0x01, 0, 0],
            &[0x14, 0, 0, 0],
            &[6, 0, 0, 0],
            &[2, 0, 0, 0],
        ]
        .concat();
        let call = Call::Notified { seq: 6, errno: 2 };
        assert_eq!(call_frame(0, 501, 20, &call), want);
        let raw = read_request(&mut &want[..]).unwrap().unwrap();
        assert_eq!(Call::decode(raw.head.op, &raw.body).unwrap(), call);
    }

    #[test]
    fn a_dirlist_response_carries_entries_with_and_without_attrs() {
        let plain = DirEntry {
            ino: 10,
            next: 1,
            kind: FileType::Directory,
            name: b"a".to_vec(),
            attr: None,
        };
        let rich = DirEntry {
            ino: 11,
            next: 2,
            kind: FileType::RegularFile,
            name: b"bc".to_vec(),
            attr: Some((sample_attr(), SECOND)),
        };
        let mut body = Vec::new();
        put_dirlist(&mut body, 5, true, &[plain.clone(), rich.clone()]);
        let want: Vec<u8> = [
            &[5, 0, 0, 0, 0, 0, 0, 0][..],
            &[1],
            &[2, 0, 0, 0],
            &[10, 0, 0, 0, 0, 0, 0, 0],
            &[1, 0, 0, 0, 0, 0, 0, 0],
            &[2],
            &[1, 0, 0, 0],
            b"a",
            &[0],
            &[11, 0, 0, 0, 0, 0, 0, 0],
            &[2, 0, 0, 0, 0, 0, 0, 0],
            &[1],
            &[2, 0, 0, 0],
            b"bc",
            &[1],
            &sample_attr_bytes(),
        ]
        .concat();
        assert_eq!(body, want);
        assert_eq!(body.len(), 13 + plain.encoded_len() + rich.encoded_len());
        let frame = response_frame(9, 0, &body);
        assert_eq!(&frame[..4], &[0xAF, 0, 0, 0]);
        assert_eq!(read_dirlist(&body).unwrap(), (5, true, vec![plain, rich]));
    }

    #[test]
    fn a_dir_sink_keeps_the_first_entry_and_then_reports_full() {
        let e = |n: &str| DirEntry {
            ino: 1,
            next: 1,
            kind: FileType::RegularFile,
            name: n.as_bytes().to_vec(),
            attr: None,
        };
        let one = e("x").encoded_len();
        let mut s = DirSink::new(one + one / 2);
        assert!(!s.push(e("x")));
        assert_eq!(s.remaining(), one / 2);
        assert!(s.push(e("y")));
        assert!(s.push(e("z")));
        let page = s.finish();
        assert!(page.full);
        assert_eq!(page.entries.len(), 1);
        let mut tiny = DirSink::new(0);
        assert!(!tiny.push(e("only")));
        assert!(tiny.push(e("two")));
    }

    #[test]
    fn short_trailing_and_oversized_bodies_are_protocol_errors() {
        assert_eq!(
            Call::decode(op::LOOKUP, &[1, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, b'a']),
            Err(ProtoError::Short)
        );
        assert_eq!(
            Call::decode(op::STATFS, &[1, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(ProtoError::Trailing)
        );
        assert_eq!(
            Call::decode(op::GETATTR, &[1, 2, 3]),
            Err(ProtoError::Short)
        );
        assert_eq!(Call::decode(0, &[]), Err(ProtoError::Op(0)));
        assert_eq!(Call::decode(99, &[]), Err(ProtoError::Op(99)));
        assert_eq!(Call::decode(op::INIT, &[0]), Err(ProtoError::Trailing));
        let huge = [vec![0u8; 8], u32::MAX.to_le_bytes().to_vec()].concat();
        assert_eq!(Call::decode(op::LOOKUP, &huge), Err(ProtoError::Short));
    }

    #[test]
    fn bad_kinds_and_times_are_refused() {
        let mut body = Vec::new();
        put_u64(&mut body, 1);
        put_u64(&mut body, 0);
        for _ in 0..4 {
            put_u32(&mut body, 0);
        }
        put_u64(&mut body, 0);
        put_u8(&mut body, 7);
        put_time(&mut body, UNIX_EPOCH);
        put_u8(&mut body, 0);
        put_time(&mut body, UNIX_EPOCH);
        put_time(&mut body, UNIX_EPOCH);
        put_u32(&mut body, 0);
        assert_eq!(Call::decode(op::SETATTR, &body), Err(ProtoError::Kind(7)));
        let mut t = Vec::new();
        put_u64(&mut t, 0);
        put_u32(&mut t, 1_000_000_000);
        assert_eq!(Reader::new(&t).time(), Err(ProtoError::Time));
        assert_eq!(kind_of(0), Err(ProtoError::Kind(0)));
        assert_eq!(kind_of(8), Err(ProtoError::Kind(8)));
    }

    fn setattr_body(atime: (u8, u32), mtime: (u8, u32)) -> Vec<u8> {
        let mut body = Vec::new();
        put_u64(&mut body, 1);
        put_u64(&mut body, 0);
        for _ in 0..4 {
            put_u32(&mut body, 0);
        }
        put_u64(&mut body, 0);
        for (kind, nsec) in [atime, mtime] {
            put_u8(&mut body, kind);
            put_i64(&mut body, 0);
            put_u32(&mut body, nsec);
        }
        put_time(&mut body, UNIX_EPOCH);
        put_u32(&mut body, 0);
        body
    }

    #[test]
    fn only_a_given_time_has_its_nanoseconds_checked() {
        let raw = 0xFFFF_FFFF;
        let body = setattr_body((2, raw), (0, raw));
        let Ok(Call::Setattr(s)) = Call::decode(op::SETATTR, &body) else {
            panic!("a now or unset time with any nanoseconds decodes");
        };
        assert_eq!((s.atime, s.mtime), (Stamp::Now, Stamp::Unset));
        let given = setattr_body((1, 1_000_000_000), (0, 0));
        assert_eq!(Call::decode(op::SETATTR, &given), Err(ProtoError::Time));
        let ok = setattr_body((1, 999_999_999), (0, 0));
        let Ok(Call::Setattr(s)) = Call::decode(op::SETATTR, &ok) else {
            panic!("a given time decodes");
        };
        assert_eq!(s.atime, Stamp::At(join_time(0, 999_999_999)));
    }

    #[test]
    fn a_frame_stream_is_read_whole_or_refused() {
        let ok = call_frame(1, 0, 0, &Call::Destroy);
        let mut two = ok.clone();
        two.extend_from_slice(&ok);
        let mut r = &two[..];
        assert!(read_request(&mut r).unwrap().is_some());
        assert!(read_request(&mut r).unwrap().is_some());
        assert!(read_request(&mut r).unwrap().is_none());
        for cut in 1..ok.len() {
            let e = read_request(&mut &ok[..cut]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "cut {cut}");
        }
        let small = [3, 0, 0, 0, 1, 2, 3];
        assert_eq!(
            read_request(&mut &small[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let big = (MAX_FRAME + 1).to_le_bytes();
        assert_eq!(
            read_request(&mut &big[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn times_before_the_epoch_round_trip() {
        for (sec, nsec) in [(-1, 999_999_999), (-5, 0), (0, 0), (7, 500)] {
            assert_eq!(split_time(join_time(sec, nsec)), (sec, nsec));
        }
        assert_eq!(
            split_time(join_time(i64::MAX, 0)).0,
            TIME_BOUND,
            "saturates instead of overflowing"
        );
    }

    fn arb_kind() -> impl Strategy<Value = FileType> {
        (1u8..=7).prop_map(|k| kind_of(k).unwrap())
    }

    fn arb_time() -> impl Strategy<Value = SystemTime> {
        (-4_000_000_000i64..4_000_000_000, 0u32..1_000_000_000).prop_map(|(s, n)| join_time(s, n))
    }

    fn arb_attr() -> impl Strategy<Value = FileAttr> {
        (
            (any::<u64>(), any::<u64>(), any::<u64>()),
            (arb_time(), arb_time(), arb_time(), arb_time()),
            (arb_kind(), 0u16..0o10000),
            (any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>()),
            (any::<u32>(), any::<u32>()),
        )
            .prop_map(
                |(
                    (ino, size, blocks),
                    (a, m, c, b),
                    (kind, perm),
                    (nlink, uid, gid, rdev),
                    (flags, blksize),
                )| {
                    FileAttr {
                        ino: INodeNo(ino),
                        size,
                        blocks,
                        atime: a,
                        mtime: m,
                        ctime: c,
                        crtime: b,
                        kind,
                        perm,
                        nlink,
                        uid,
                        gid,
                        rdev,
                        blksize,
                        flags,
                    }
                },
            )
    }

    fn arb_name() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(any::<u8>(), 0..40)
    }

    fn arb_stamp() -> impl Strategy<Value = Stamp> {
        prop_oneof![
            Just(Stamp::Unset),
            Just(Stamp::Now),
            arb_time().prop_map(Stamp::At)
        ]
    }

    fn arb_setattr() -> impl Strategy<Value = Call> {
        (
            (any::<u64>(), any::<u64>(), any::<u32>(), any::<u32>()),
            (any::<u32>(), any::<u32>(), any::<u64>()),
            (arb_stamp(), arb_stamp(), arb_time(), any::<u32>()),
        )
            .prop_map(
                |((ino, fh, valid, mode), (uid, gid, size), (atime, mtime, crtime, flags))| {
                    Call::Setattr(SetAttrCall {
                        ino,
                        fh,
                        valid,
                        mode,
                        uid,
                        gid,
                        size,
                        atime,
                        mtime,
                        crtime,
                        flags,
                    })
                },
            )
    }

    fn arb_call() -> impl Strategy<Value = Call> {
        let u = any::<u64>();
        prop_oneof![
            Just(Call::Init),
            Just(Call::Destroy),
            (any::<u32>(), any::<i32>()).prop_map(|(seq, errno)| Call::Notified { seq, errno }),
            (u, arb_name()).prop_map(|(parent, name)| Call::Lookup { parent, name }),
            (u, u).prop_map(|(ino, nlookup)| Call::Forget { ino, nlookup }),
            (u, u).prop_map(|(ino, fh)| Call::Getattr { ino, fh }),
            arb_setattr(),
            u.prop_map(|ino| Call::Readlink { ino }),
            (u, arb_name(), any::<u32>(), any::<u32>()).prop_map(|(parent, name, mode, umask)| {
                Call::Mkdir {
                    parent,
                    name,
                    mode,
                    umask,
                }
            }),
            (u, arb_name()).prop_map(|(parent, name)| Call::Unlink { parent, name }),
            (u, arb_name()).prop_map(|(parent, name)| Call::Rmdir { parent, name }),
            (u, arb_name(), arb_name()).prop_map(|(parent, name, target)| Call::Symlink {
                parent,
                name,
                target
            }),
            (u, arb_name(), u, arb_name(), any::<u32>()).prop_map(
                |(parent, name, newparent, newname, flags)| Call::Rename {
                    parent,
                    name,
                    newparent,
                    newname,
                    flags
                }
            ),
            (u, u, arb_name()).prop_map(|(ino, newparent, newname)| Call::Link {
                ino,
                newparent,
                newname
            }),
            (u, any::<i32>()).prop_map(|(ino, flags)| Call::Open { ino, flags }),
            (u, u, u, any::<u32>()).prop_map(|(ino, fh, offset, size)| Call::Read {
                ino,
                fh,
                offset,
                size
            }),
            (u, u, u, arb_name()).prop_map(|(ino, fh, offset, data)| {
                Call::Write {
                    ino,
                    fh,
                    offset,
                    data,
                }
            }),
            (u, u).prop_map(|(ino, fh)| Call::Flush { ino, fh }),
            (u, u, any::<i32>()).prop_map(|(ino, fh, flags)| Call::Release { ino, fh, flags }),
            (u, u, any::<bool>()).prop_map(|(ino, fh, datasync)| Call::Fsync { ino, fh, datasync }),
            (u, u, u, any::<bool>()).prop_map(|(ino, cursor, offset, plus)| Call::Dirlist {
                ino,
                cursor,
                offset,
                plus
            }),
            (u, u).prop_map(|(ino, cursor)| Call::Dirdone { ino, cursor }),
            u.prop_map(|ino| Call::Statfs { ino }),
            (u, arb_name(), any::<u32>(), any::<u32>(), any::<i32>()).prop_map(
                |(parent, name, mode, umask, flags)| Call::Create {
                    parent,
                    name,
                    mode,
                    umask,
                    flags
                }
            ),
            (u, u, u, u, any::<i32>()).prop_map(|(ino, fh, offset, length, mode)| {
                Call::Fallocate {
                    ino,
                    fh,
                    offset,
                    length,
                    mode,
                }
            }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn every_call_round_trips_through_a_frame(
            call in arb_call(),
            id in any::<u32>(),
            uid in any::<u32>(),
            gid in any::<u32>()
        ) {
            let frame = call_frame(id, uid, gid, &call);
            let raw = read_request(&mut &frame[..]).unwrap().unwrap();
            prop_assert_eq!(raw.head.id, id);
            prop_assert_eq!((raw.head.uid, raw.head.gid), (uid, gid));
            prop_assert_eq!(Call::decode(raw.head.op, &raw.body).unwrap(), call);
        }

        #[test]
        fn an_attr_round_trips_with_its_lifetime(attr in arb_attr(), ms in 0u64..10_000_000) {
            let mut out = Vec::new();
            put_attr(&mut out, &attr, &Duration::from_millis(ms));
            prop_assert_eq!(out.len(), ATTR_LEN);
            let mut r = Reader::new(&out);
            let (back, ttl) = read_attr(&mut r).unwrap();
            prop_assert_eq!(back, attr);
            prop_assert_eq!(ttl, ms);
            prop_assert!(r.finish().is_ok());
        }

        #[test]
        fn an_entry_round_trips(attr in arb_attr(), generation in any::<u64>(), ms in 0u64..10_000_000) {
            let mut out = Vec::new();
            put_entry(&mut out, &attr, &Duration::from_millis(ms), generation);
            let (back, attr_ttl, gen_back, entry_ttl) = read_entry(&mut Reader::new(&out)).unwrap();
            prop_assert_eq!((back, attr_ttl, gen_back, entry_ttl), (attr, ms, generation, ms));
        }

        #[test]
        fn arbitrary_bytes_never_panic_a_decoder(op in any::<u16>(), body in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = Call::decode(op, &body);
        }

        #[test]
        fn arbitrary_streams_never_panic_the_frame_reader(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
            let mut r = &bytes[..];
            while let Ok(Some(_)) = read_request(&mut r) {}
        }

        #[test]
        fn a_dirlist_round_trips(
            cursor in any::<u64>(),
            eof in any::<bool>(),
            rows in proptest::collection::vec(
                (any::<u64>(), any::<u64>(), arb_kind(), arb_name(), proptest::option::of(arb_attr())),
                0..6
            )
        ) {
            let entries: Vec<DirEntry> = rows
                .into_iter()
                .map(|(ino, next, kind, name, attr)| DirEntry {
                    ino,
                    next,
                    kind,
                    name,
                    attr: attr.map(|a| (a, Duration::from_millis(1500))),
                })
                .collect();
            let mut body = Vec::new();
            put_dirlist(&mut body, cursor, eof, &entries);
            prop_assert_eq!(
                body.len(),
                13 + entries.iter().map(DirEntry::encoded_len).sum::<usize>()
            );
            prop_assert_eq!(read_dirlist(&body).unwrap(), (cursor, eof, entries));
        }
    }
}
