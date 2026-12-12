// value types shared with the guest; names and shapes follow the fuser 0.19 crate, errnos the msvc numbering libc uses
use std::{
    fmt, io,
    num::NonZeroI32,
    ops::{BitAnd, BitOr, BitOrAssign, Not},
    time::SystemTime,
};

macro_rules! flag_type {
    ($name:ident($ty:ty) { $($c:ident = $v:expr;)* }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name($ty);

        impl $name {
            $(pub const $c: $name = $name($v);)*

            pub const fn empty() -> Self {
                Self(0)
            }

            pub const fn bits(self) -> $ty {
                self.0
            }

            pub const fn from_bits_retain(bits: $ty) -> Self {
                Self(bits)
            }

            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }

            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }

            pub const fn union(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }

            pub const fn intersection(self, other: Self) -> Self {
                Self(self.0 & other.0)
            }
        }

        impl BitOr for $name {
            type Output = Self;
            fn bitor(self, other: Self) -> Self {
                self.union(other)
            }
        }

        impl BitOrAssign for $name {
            fn bitor_assign(&mut self, other: Self) {
                self.0 |= other.0;
            }
        }

        impl BitAnd for $name {
            type Output = Self;
            fn bitand(self, other: Self) -> Self {
                self.intersection(other)
            }
        }

        impl Not for $name {
            type Output = Self;
            fn not(self) -> Self {
                Self(!self.0)
            }
        }
    };
}

// winfsp has no kernel capability negotiation; the guest asks for none and is offered none
flag_type!(InitFlags(u64) {
    FUSE_ASYNC_READ = 1 << 0;
    FUSE_ATOMIC_O_TRUNC = 1 << 3;
    FUSE_DO_READDIRPLUS = 1 << 13;
    FUSE_READDIRPLUS_AUTO = 1 << 14;
    FUSE_WRITEBACK_CACHE = 1 << 16;
    FUSE_PARALLEL_DIROPS = 1 << 18;
    FUSE_CACHE_SYMLINKS = 1 << 23;
    FUSE_EXPLICIT_INVAL_DATA = 1 << 25;
    FUSE_PASSTHROUGH = 1 << 37;
});

flag_type!(FopenFlags(u32) {
    FOPEN_DIRECT_IO = 1 << 0;
    FOPEN_KEEP_CACHE = 1 << 1;
    FOPEN_NONSEEKABLE = 1 << 2;
    FOPEN_CACHE_DIR = 1 << 3;
    FOPEN_STREAM = 1 << 4;
    FOPEN_NOFLUSH = 1 << 5;
    FOPEN_PARALLEL_DIRECT_WRITES = 1 << 6;
    FOPEN_PASSTHROUGH = 1 << 7;
});

flag_type!(WriteFlags(u32) {
    FUSE_WRITE_CACHE = 1 << 0;
    FUSE_WRITE_LOCKOWNER = 1 << 1;
    FUSE_WRITE_KILL_SUIDGID = 1 << 2;
});

flag_type!(CopyFileRangeFlags(u64) {});

flag_type!(BsdFileFlags(u32) {});

flag_type!(RenameFlags(u32) {
    RENAME_NOREPLACE = 1 << 0;
    RENAME_EXCHANGE = 1 << 1;
    RENAME_WHITEOUT = 1 << 2;
});

impl fmt::Display for RenameFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.bits(), f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Errno(NonZeroI32);

macro_rules! errnos {
    ($($n:ident),* $(,)?) => {
        $(pub const $n: Errno = Errno(match NonZeroI32::new(libc::$n) {
            Some(v) => v,
            None => panic!("zero errno"),
        });)*
    };
}

const fn own(v: i32) -> Errno {
    Errno(match NonZeroI32::new(v) {
        Some(v) => v,
        None => panic!("zero errno"),
    })
}

impl Errno {
    errnos!(
        EPERM,
        ENOENT,
        ESRCH,
        EINTR,
        EIO,
        ENXIO,
        E2BIG,
        ENOEXEC,
        EBADF,
        ECHILD,
        EAGAIN,
        ENOMEM,
        EACCES,
        EFAULT,
        EBUSY,
        EEXIST,
        EXDEV,
        ENODEV,
        ENOTDIR,
        EISDIR,
        EINVAL,
        ENFILE,
        EMFILE,
        ENOTTY,
        ETXTBSY,
        EFBIG,
        ENOSPC,
        ESPIPE,
        EROFS,
        EMLINK,
        EPIPE,
        EDOM,
        ERANGE,
        EDEADLK,
        ENAMETOOLONG,
        ENOLCK,
        ENOSYS,
        ENOTEMPTY,
        ELOOP,
        ENOTSUP,
        EOPNOTSUPP,
        ETIMEDOUT,
        ENOTCONN,
        ECANCELED,
        EOVERFLOW,
        EILSEQ,
        EPROTO,
        ENODATA,
    );
    // names the msvc runtime lacks, numbered past everything it defines
    pub const ENOTBLK: Errno = own(crate::sys::errno::ENOTBLK);
    pub const ESTALE: Errno = own(crate::sys::errno::ESTALE);
    pub const EDQUOT: Errno = own(crate::sys::errno::EDQUOT);
    pub const ESHUTDOWN: Errno = own(crate::sys::errno::ESHUTDOWN);
    pub const EFTYPE: Errno = own(crate::sys::errno::EFTYPE);
    pub const ENOATTR: Errno = own(crate::sys::errno::ENOATTR);

    pub const NO_XATTR: Errno = Self::ENODATA;

    // a value that is not a positive errno becomes eio
    pub fn from_i32(err: i32) -> Errno {
        NonZeroI32::new(err)
            .filter(|e| e.get() > 0)
            .map(Errno)
            .unwrap_or(Errno::EIO)
    }

    pub fn code(self) -> i32 {
        self.0.get()
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "errno {}", self.code())
    }
}

// a windows error is first read as the portable kind it names
impl From<io::Error> for Errno {
    fn from(err: io::Error) -> Self {
        use crate::sys::fs::Errno as Kind;
        match Kind::from_io_error(&err) {
            Some(Kind::NOENT) => Errno::ENOENT,
            Some(Kind::EXIST) => Errno::EEXIST,
            Some(Kind::NOTEMPTY) => Errno::ENOTEMPTY,
            Some(Kind::NOTDIR) => Errno::ENOTDIR,
            Some(Kind::ISDIR) => Errno::EISDIR,
            Some(Kind::ROFS) => Errno::EROFS,
            Some(Kind::LOOP) => Errno::ELOOP,
            Some(Kind::ACCESS) => Errno::EACCES,
            Some(Kind::PERM) => Errno::EPERM,
            Some(Kind::XDEV) => Errno::EXDEV,
            Some(Kind::NOSPC) => Errno::ENOSPC,
            Some(Kind::DQUOT) => Errno::EDQUOT,
            Some(Kind::FBIG) => Errno::EFBIG,
            Some(Kind::NAMETOOLONG) => Errno::ENAMETOOLONG,
            Some(Kind::BUSY) => Errno::EBUSY,
            Some(Kind::AGAIN) => Errno::EAGAIN,
            Some(Kind::INVAL) => Errno::EINVAL,
            Some(Kind::NOTSUP) => Errno::ENOTSUP,
            Some(Kind::BADF) => Errno::EBADF,
            Some(Kind::MFILE) => Errno::EMFILE,
            Some(Kind::NOMEM) => Errno::ENOMEM,
            _ => match err.kind() {
                io::ErrorKind::NotFound => Errno::ENOENT,
                io::ErrorKind::PermissionDenied => Errno::EACCES,
                io::ErrorKind::AlreadyExists => Errno::EEXIST,
                io::ErrorKind::InvalidInput => Errno::EINVAL,
                io::ErrorKind::TimedOut => Errno::ETIMEDOUT,
                io::ErrorKind::Interrupted => Errno::EINTR,
                _ => Errno::EIO,
            },
        }
    }
}

impl From<Errno> for i32 {
    fn from(e: Errno) -> Self {
        e.code()
    }
}

macro_rules! id_type {
    ($($name:ident: $($extra:ident),*;)*) => {
        $(
            #[derive(Clone, Copy, Debug, Eq, PartialEq, $($extra),*)]
            pub struct $name(pub u64);

            impl From<$name> for u64 {
                fn from(v: $name) -> u64 {
                    v.0
                }
            }

            impl fmt::Display for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    fmt::Display::fmt(&self.0, f)
                }
            }
        )*
    };
}

id_type! {
    INodeNo: PartialOrd, Ord, Hash;
    FileHandle: PartialOrd, Ord, Hash;
    Generation: PartialOrd, Ord, Hash;
    LockOwner: PartialOrd, Ord, Hash;
}

impl INodeNo {
    pub const ROOT: INodeNo = INodeNo(1);
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FileType {
    NamedPipe,
    CharDevice,
    BlockDevice,
    Directory,
    RegularFile,
    Symlink,
    Socket,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileAttr {
    pub ino: INodeNo,
    pub size: u64,
    pub blocks: u64,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub crtime: SystemTime,
    pub kind: FileType,
    pub perm: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TimeOrNow {
    SpecificTime(SystemTime),
    Now,
}

// the posix access modes the guest reasons in; a windows open is described with them
pub mod oflag {
    pub const O_RDONLY: i32 = 0;
    pub const O_WRONLY: i32 = 1;
    pub const O_RDWR: i32 = 2;
    pub const O_ACCMODE: i32 = 3;
    pub const O_CREAT: i32 = 0o100;
    pub const O_EXCL: i32 = 0o200;
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(i32)]
#[allow(non_camel_case_types)]
pub enum OpenAccMode {
    O_RDONLY = oflag::O_RDONLY,
    O_WRONLY = oflag::O_WRONLY,
    O_RDWR = oflag::O_RDWR,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct OpenFlags(pub i32);

impl fmt::LowerHex for OpenFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

impl OpenFlags {
    pub fn acc_mode(self) -> OpenAccMode {
        match self.0 & oflag::O_ACCMODE {
            oflag::O_WRONLY => OpenAccMode::O_WRONLY,
            oflag::O_RDWR => OpenAccMode::O_RDWR,
            _ => OpenAccMode::O_RDONLY,
        }
    }
}

// the caller of an operation; windows identifies it by process only
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pid: u32,
}

impl Request {
    pub fn native(pid: u32) -> Request {
        Request { pid }
    }

    pub fn uid(&self) -> Option<u32> {
        None
    }

    pub fn gid(&self) -> Option<u32> {
        None
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn umask(&self) -> u32 {
        0o022
    }
}

#[derive(Debug)]
pub struct KernelConfig {
    max_write: u32,
}

impl KernelConfig {
    pub fn native(max_write: u32) -> KernelConfig {
        KernelConfig { max_write }
    }

    pub fn max_write(&self) -> u32 {
        self.max_write
    }

    pub fn capabilities(&self) -> InitFlags {
        InitFlags::empty()
    }

    // winfsp offers no fuse capability, so any request beyond none is refused whole
    pub fn add_capabilities(&mut self, capabilities_to_add: InitFlags) -> Result<(), InitFlags> {
        if capabilities_to_add.is_empty() {
            Ok(())
        } else {
            Err(capabilities_to_add)
        }
    }

    pub fn set_max_stack_depth(&mut self, value: u32) -> Result<u32, u32> {
        Err(value)
    }

    pub fn set_max_write(&mut self, value: u32) -> Result<u32, u32> {
        let old = self.max_write;
        self.max_write = value;
        Ok(old)
    }

    pub fn set_max_readahead(&mut self, value: u32) -> Result<u32, u32> {
        Err(value)
    }

    pub fn set_max_background(&mut self, value: u16) -> Result<u16, u16> {
        Err(value)
    }
}
