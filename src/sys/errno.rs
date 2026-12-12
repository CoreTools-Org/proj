// posix error numbers for code that speaks them on every platform; windows lacks a few, numbered past the msvc runtime's

#[cfg(unix)]
pub use libc::{EDQUOT, ENOTBLK, ESHUTDOWN, ESTALE};

#[cfg(target_os = "macos")]
pub use libc::{EFTYPE, ENOATTR};

#[cfg(windows)]
pub const ENOTBLK: i32 = 200;
#[cfg(windows)]
pub const ESTALE: i32 = 201;
#[cfg(windows)]
pub const EDQUOT: i32 = 202;
#[cfg(windows)]
pub const ESHUTDOWN: i32 = 203;
#[cfg(windows)]
pub const EFTYPE: i32 = 204;
#[cfg(windows)]
pub const ENOATTR: i32 = 205;

// the posix error an io error stands for, eio when it names none
pub fn of_io(e: &std::io::Error) -> i32 {
    #[cfg(unix)]
    {
        e.raw_os_error().unwrap_or(libc::EIO)
    }
    #[cfg(windows)]
    {
        crate::sys::fs::Errno::from_io_error(e).map_or(libc::EIO, |n| n.raw_os_error())
    }
}
