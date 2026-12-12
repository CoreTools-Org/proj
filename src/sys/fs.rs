// the directory-relative file api the engine is written against: rustix on unix, nt handles on windows

#[cfg(unix)]
pub use rustix::{
    fs::{
        AtFlags, FlockOperation, Mode, OFlags, RenameFlags, Timespec, Timestamps, UTIME_NOW,
        UTIME_OMIT, fchmod, fdatasync, flock, fsync, ftruncate, futimens, mkdirat, open, openat,
        readlinkat, renameat, renameat_with, symlinkat, unlinkat, utimensat,
    },
    io::{Errno, dup, fcntl_dupfd_cloexec, pread, pwrite},
};

#[cfg(windows)]
pub use super::windows::fs::{
    AtFlags, Errno, FlockOperation, Mode, OFlags, RenameFlags, Timespec, Timestamps, UTIME_NOW,
    UTIME_OMIT, dup, fchmod, fcntl_dupfd_cloexec, fdatasync, flock, fsync, ftruncate, futimens,
    mkdirat, open, openat, pread, pwrite, readlinkat, renameat, renameat_with, symlinkat, unlinkat,
    utimensat,
};
