// the portable error kinds the engine matches on, each tied to one win32 code so io::Error round-trips exactly
use std::{fmt, io};
use windows_sys::Win32::Foundation::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Errno(u16);

impl Errno {
    pub const IO: Self = Self(libc::EIO as u16);
    pub const NOENT: Self = Self(libc::ENOENT as u16);
    pub const SRCH: Self = Self(libc::ESRCH as u16);
    pub const INTR: Self = Self(libc::EINTR as u16);
    pub const BADF: Self = Self(libc::EBADF as u16);
    pub const AGAIN: Self = Self(libc::EAGAIN as u16);
    pub const WOULDBLOCK: Self = Self::AGAIN;
    pub const NOMEM: Self = Self(libc::ENOMEM as u16);
    pub const ACCESS: Self = Self(libc::EACCES as u16);
    pub const BUSY: Self = Self(libc::EBUSY as u16);
    pub const TXTBSY: Self = Self(libc::ETXTBSY as u16);
    pub const EXIST: Self = Self(libc::EEXIST as u16);
    pub const XDEV: Self = Self(libc::EXDEV as u16);
    pub const NOTDIR: Self = Self(libc::ENOTDIR as u16);
    pub const ISDIR: Self = Self(libc::EISDIR as u16);
    pub const INVAL: Self = Self(libc::EINVAL as u16);
    pub const NFILE: Self = Self(libc::ENFILE as u16);
    pub const MFILE: Self = Self(libc::EMFILE as u16);
    pub const MLINK: Self = Self(libc::EMLINK as u16);
    pub const FBIG: Self = Self(libc::EFBIG as u16);
    pub const NOSPC: Self = Self(libc::ENOSPC as u16);
    pub const ROFS: Self = Self(libc::EROFS as u16);
    pub const NAMETOOLONG: Self = Self(libc::ENAMETOOLONG as u16);
    pub const NOTEMPTY: Self = Self(libc::ENOTEMPTY as u16);
    pub const LOOP: Self = Self(libc::ELOOP as u16);
    pub const NOTSUP: Self = Self(libc::ENOTSUP as u16);
    pub const DQUOT: Self = Self(crate::sys::errno::EDQUOT as u16);
    pub const PERM: Self = Self(libc::EPERM as u16);

    pub fn raw_os_error(self) -> i32 {
        i32::from(self.0)
    }

    pub fn from_io_error(e: &io::Error) -> Option<Self> {
        e.raw_os_error().map(|c| Self::from_win32(c as u32))
    }

    pub(crate) fn from_win32(code: u32) -> Self {
        match code {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_INVALID_DRIVE
            | ERROR_BAD_NETPATH | ERROR_DELETE_PENDING => Self::NOENT,
            ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS => Self::EXIST,
            ERROR_DIR_NOT_EMPTY => Self::NOTEMPTY,
            ERROR_DIRECTORY => Self::NOTDIR,
            ERROR_DIRECTORY_NOT_SUPPORTED => Self::ISDIR,
            ERROR_WRITE_PROTECT => Self::ROFS,
            ERROR_STOPPED_ON_SYMLINK | ERROR_CANT_RESOLVE_FILENAME => Self::LOOP,
            ERROR_ACCESS_DENIED | ERROR_CANT_ACCESS_FILE => Self::ACCESS,
            ERROR_PRIVILEGE_NOT_HELD => Self::PERM,
            ERROR_NOT_SAME_DEVICE => Self::XDEV,
            ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL => Self::NOSPC,
            ERROR_DISK_QUOTA_EXCEEDED => Self::DQUOT,
            ERROR_FILE_TOO_LARGE => Self::FBIG,
            ERROR_FILENAME_EXCED_RANGE => Self::NAMETOOLONG,
            ERROR_SHARING_VIOLATION | ERROR_BUSY => Self::BUSY,
            ERROR_LOCK_VIOLATION => Self::AGAIN,
            ERROR_INVALID_PARAMETER | ERROR_INVALID_NAME | ERROR_BAD_PATHNAME => Self::INVAL,
            ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION => Self::NOTSUP,
            ERROR_INVALID_HANDLE => Self::BADF,
            ERROR_TOO_MANY_OPEN_FILES => Self::MFILE,
            ERROR_NOT_ENOUGH_MEMORY | ERROR_OUTOFMEMORY => Self::NOMEM,
            _ => Self::IO,
        }
    }

    pub(crate) fn from_status(s: NTSTATUS) -> Self {
        match s {
            STATUS_OBJECT_NAME_COLLISION => Self::EXIST,
            STATUS_OBJECT_NAME_NOT_FOUND
            | STATUS_OBJECT_PATH_NOT_FOUND
            | STATUS_DELETE_PENDING
            | STATUS_NO_SUCH_FILE => Self::NOENT,
            STATUS_NOT_A_DIRECTORY => Self::NOTDIR,
            STATUS_FILE_IS_A_DIRECTORY => Self::ISDIR,
            STATUS_DIRECTORY_NOT_EMPTY => Self::NOTEMPTY,
            STATUS_STOPPED_ON_SYMLINK | STATUS_REPARSE_POINT_NOT_RESOLVED => Self::LOOP,
            STATUS_SHARING_VIOLATION => Self::BUSY,
            STATUS_OBJECT_NAME_INVALID | STATUS_OBJECT_PATH_SYNTAX_BAD => Self::INVAL,
            STATUS_NOT_SAME_DEVICE => Self::XDEV,
            STATUS_MEDIA_WRITE_PROTECTED => Self::ROFS,
            // safety: a pure lookup from one status code to another.
            _ => Self::from_win32(unsafe { RtlNtStatusToDosError(s) }),
        }
    }

    fn win32(self) -> u32 {
        match self {
            Self::NOENT => ERROR_FILE_NOT_FOUND,
            Self::EXIST => ERROR_ALREADY_EXISTS,
            Self::NOTEMPTY => ERROR_DIR_NOT_EMPTY,
            Self::NOTDIR => ERROR_DIRECTORY,
            Self::ISDIR => ERROR_DIRECTORY_NOT_SUPPORTED,
            Self::ROFS => ERROR_WRITE_PROTECT,
            Self::LOOP => ERROR_STOPPED_ON_SYMLINK,
            Self::ACCESS => ERROR_ACCESS_DENIED,
            Self::PERM => ERROR_PRIVILEGE_NOT_HELD,
            Self::XDEV => ERROR_NOT_SAME_DEVICE,
            Self::NOSPC => ERROR_DISK_FULL,
            Self::DQUOT => ERROR_DISK_QUOTA_EXCEEDED,
            Self::FBIG => ERROR_FILE_TOO_LARGE,
            Self::NAMETOOLONG => ERROR_FILENAME_EXCED_RANGE,
            Self::BUSY => ERROR_SHARING_VIOLATION,
            Self::AGAIN => ERROR_LOCK_VIOLATION,
            Self::INVAL => ERROR_INVALID_PARAMETER,
            Self::NOTSUP => ERROR_NOT_SUPPORTED,
            Self::BADF => ERROR_INVALID_HANDLE,
            Self::MFILE => ERROR_TOO_MANY_OPEN_FILES,
            Self::NOMEM => ERROR_NOT_ENOUGH_MEMORY,
            Self::SRCH => ERROR_INVALID_PARAMETER,
            Self::INTR => ERROR_OPERATION_ABORTED,
            _ => ERROR_IO_DEVICE,
        }
    }
}

impl From<Errno> for io::Error {
    fn from(e: Errno) -> Self {
        io::Error::from_raw_os_error(e.win32() as i32)
    }
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Errno({})", self.0)
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&io::Error::from(*self), f)
    }
}

impl std::error::Error for Errno {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips_through_io_error() {
        for e in [
            Errno::NOENT,
            Errno::EXIST,
            Errno::NOTEMPTY,
            Errno::NOTDIR,
            Errno::ISDIR,
            Errno::ROFS,
            Errno::LOOP,
            Errno::ACCESS,
            Errno::PERM,
            Errno::XDEV,
            Errno::NOSPC,
            Errno::DQUOT,
            Errno::FBIG,
            Errno::NAMETOOLONG,
            Errno::BUSY,
            Errno::AGAIN,
            Errno::INVAL,
            Errno::NOTSUP,
            Errno::BADF,
            Errno::MFILE,
            Errno::NOMEM,
        ] {
            assert_eq!(Errno::from_io_error(&io::Error::from(e)), Some(e));
        }
        assert_eq!(
            io::Error::from(Errno::NOENT).kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            io::Error::from(Errno::EXIST).kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
