// checked wrappers over the nt file calls; every handle is synchronous, so explicit offsets are honoured
use super::errno::Errno;
use crate::sys::fd::{BorrowedFd, OwnedFd};
use std::{
    mem::{MaybeUninit, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_INFORMATION_CLASS, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
            NtFlushBuffersFileEx, NtFsControlFile, NtQueryDirectoryFile, NtQueryInformationFile,
            NtReadFile, NtSetEaFile, NtSetInformationFile, NtWriteFile,
        },
    },
    Win32::{
        Foundation::{
            HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, STATUS_BUFFER_OVERFLOW, STATUS_END_OF_FILE,
            STATUS_NO_MORE_FILES, STATUS_PENDING, UNICODE_STRING,
        },
        Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE},
        System::IO::IO_STATUS_BLOCK,
    },
};

pub(crate) const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub(crate) fn ok(s: NTSTATUS) -> Result<(), Errno> {
    if s >= 0 {
        Ok(())
    } else {
        Err(Errno::from_status(s))
    }
}

fn raw(fd: BorrowedFd<'_>) -> HANDLE {
    fd.as_raw_handle() as HANDLE
}

fn iosb() -> IO_STATUS_BLOCK {
    // safety: the all-zero io status block is its documented initial state.
    unsafe { std::mem::zeroed() }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16()
        .map(|c| {
            if c == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                c
            }
        })
        .collect()
}

pub(crate) struct Create {
    pub access: u32,
    pub attrs: u32,
    pub share: u32,
    pub disposition: u32,
    pub options: u32,
}

// opens `name` beneath `root`, or reopens `root` itself when `name` is empty
pub(crate) fn create(root: BorrowedFd<'_>, name: &[u16], c: &Create) -> Result<OwnedFd, Errno> {
    let bytes = u16::try_from(name.len() * 2).map_err(|_| Errno::NAMETOOLONG)?;
    let us = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_ptr().cast_mut(),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: raw(root),
        ObjectName: &us,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    };
    let mut h: HANDLE = null_mut();
    let mut io = iosb();
    // safety: every pointer is valid for the call and `name` outlives it.
    let s = unsafe {
        NtCreateFile(
            &mut h,
            c.access,
            &oa,
            &mut io,
            null(),
            c.attrs,
            c.share,
            c.disposition,
            c.options | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    ok(s)?;
    // safety: a successful NtCreateFile returns a fresh handle owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_handle(h as _) })
}

pub(crate) fn query<T: Copy>(
    fd: BorrowedFd<'_>,
    class: FILE_INFORMATION_CLASS,
) -> Result<T, Errno> {
    let mut v = MaybeUninit::<T>::zeroed();
    let mut io = iosb();
    // safety: v is writable for size_of::<T>() bytes.
    let s = unsafe {
        NtQueryInformationFile(
            raw(fd),
            &mut io,
            v.as_mut_ptr().cast(),
            size_of::<T>() as u32,
            class,
        )
    };
    ok(s)?;
    // safety: the call filled the plain-data struct, and zeroed padding is a valid T.
    Ok(unsafe { v.assume_init() })
}

pub(crate) fn set_bytes(
    fd: BorrowedFd<'_>,
    class: FILE_INFORMATION_CLASS,
    data: &[u8],
) -> Result<(), Errno> {
    let mut io = iosb();
    // safety: data is readable for its whole length.
    let s = unsafe {
        NtSetInformationFile(
            raw(fd),
            &mut io,
            data.as_ptr().cast(),
            data.len() as u32,
            class,
        )
    };
    ok(s)
}

pub(crate) fn set<T: Copy>(
    fd: BorrowedFd<'_>,
    class: FILE_INFORMATION_CLASS,
    v: &T,
) -> Result<(), Errno> {
    // safety: T is plain data, readable as size_of::<T>() bytes.
    let bytes = unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) };
    set_bytes(fd, class, bytes)
}

pub(crate) fn set_ea(fd: BorrowedFd<'_>, ea: &[u8]) -> Result<(), Errno> {
    let mut io = iosb();
    // safety: ea is a well-formed full ea list readable for its length.
    ok(unsafe { NtSetEaFile(raw(fd), &mut io, ea.as_ptr().cast(), ea.len() as u32) })
}

pub(crate) fn read_at(fd: BorrowedFd<'_>, buf: &mut [u8], off: u64) -> Result<usize, Errno> {
    let off = i64::try_from(off).map_err(|_| Errno::FBIG)?;
    let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    let mut io = iosb();
    // safety: buf is writable for len bytes; the handle is synchronous so the call completes before returning.
    let s = unsafe {
        NtReadFile(
            raw(fd),
            null_mut(),
            None,
            null(),
            &mut io,
            buf.as_mut_ptr().cast(),
            len,
            &off,
            null(),
        )
    };
    match s {
        STATUS_END_OF_FILE => Ok(0),
        s => {
            ok(s)?;
            Ok(io.Information)
        }
    }
}

pub(crate) fn write_at(fd: BorrowedFd<'_>, buf: &[u8], off: u64) -> Result<usize, Errno> {
    let off = i64::try_from(off).map_err(|_| Errno::FBIG)?;
    let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    let mut io = iosb();
    // safety: buf is readable for len bytes; the handle is synchronous so the call completes before returning.
    let s = unsafe {
        NtWriteFile(
            raw(fd),
            null_mut(),
            None,
            null(),
            &mut io,
            buf.as_ptr().cast(),
            len,
            &off,
            null(),
        )
    };
    ok(s)?;
    Ok(io.Information)
}

pub(crate) fn flush(fd: BorrowedFd<'_>, flags: u32) -> Result<(), Errno> {
    let mut io = iosb();
    // safety: no parameter block is passed and the handle is open.
    ok(unsafe { NtFlushBuffersFileEx(raw(fd), flags, null(), 0, &mut io) })
}

pub(crate) fn fsctl(
    fd: BorrowedFd<'_>,
    code: u32,
    input: &[u8],
    out: &mut [u8],
) -> Result<usize, Errno> {
    let mut io = iosb();
    // safety: both buffers are valid for their lengths for the whole synchronous call.
    let s = unsafe {
        NtFsControlFile(
            raw(fd),
            null_mut(),
            None,
            null(),
            &mut io,
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
        )
    };
    debug_assert_ne!(s, STATUS_PENDING);
    ok(s)?;
    Ok(io.Information)
}

// one batch of directory entries; false once the listing is exhausted
pub(crate) fn query_dir(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    class: FILE_INFORMATION_CLASS,
    restart: bool,
) -> Result<bool, Errno> {
    let mut io = iosb();
    // safety: buf is writable for its length for the whole synchronous call.
    let s = unsafe {
        NtQueryDirectoryFile(
            raw(fd),
            null_mut(),
            None,
            null(),
            &mut io,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            class,
            false,
            null(),
            restart,
        )
    };
    match s {
        STATUS_NO_MORE_FILES => Ok(false),
        s => ok(s).map(|()| io.Information > 0),
    }
}

// a variable-length information class, grown until the whole answer fits
pub(crate) fn query_var(
    fd: BorrowedFd<'_>,
    class: FILE_INFORMATION_CLASS,
    mut cap: usize,
) -> Result<Vec<u64>, Errno> {
    loop {
        let mut buf = vec![0u64; cap.div_ceil(8)];
        let mut io = iosb();
        // safety: buf is writable for cap bytes.
        let s = unsafe {
            NtQueryInformationFile(
                raw(fd),
                &mut io,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                class,
            )
        };
        if s == STATUS_BUFFER_OVERFLOW
            || s == windows_sys::Win32::Foundation::STATUS_BUFFER_TOO_SMALL
        {
            cap = cap
                .checked_mul(2)
                .filter(|c| *c <= 1 << 24)
                .ok_or(Errno::NOMEM)?;
            continue;
        }
        ok(s)?;
        return Ok(buf);
    }
}
