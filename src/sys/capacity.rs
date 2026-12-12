// free disk space and the current user's identity tag, as the platform reports them
use std::{io, path::Path};

// bytes an unprivileged writer can still use on the filesystem holding path
pub fn avail_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        let st = rustix::fs::statvfs(path)?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut avail = 0u64;
        // safety: w is nul-terminated and avail is valid for writes.
        if unsafe {
            GetDiskFreeSpaceExW(
                w.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(avail)
    }
}

// as avail_bytes, for the filesystem an open directory sits on
pub fn avail_bytes_fd(fd: crate::sys::fd::BorrowedFd<'_>) -> io::Result<u64> {
    #[cfg(unix)]
    {
        let st = rustix::fs::fstatvfs(fd)?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }
    #[cfg(windows)]
    {
        avail_bytes(&crate::sys::windows::fs::final_path(fd)?)
    }
}

// physical memory available to new allocations without paging, and the total installed
#[cfg(windows)]
pub fn memory() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // safety: the struct starts zeroed with its length set, as the call requires.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // safety: m is valid for writes.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some((m.ullAvailPhys, m.ullTotalPhys))
}

// stable per-user text for names shared across users, such as a directory in the system temp dir
pub fn user_tag() -> String {
    #[cfg(unix)]
    {
        rustix::process::getuid().as_raw().to_string()
    }
    // the sid is long and the temp dir is already per user, so a short digest of it is enough
    #[cfg(windows)]
    {
        let sid = crate::sys::private::user_sid_string().unwrap_or_default();
        crate::crypto::trust::hex(&blake3::hash(sid.as_bytes()).as_bytes()[..6])
    }
}

// (total, free, available to this user) bytes of the volume an open handle sits on
#[cfg(windows)]
pub fn space_fd(fd: crate::sys::fd::BorrowedFd<'_>) -> io::Result<(u64, u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path = crate::sys::windows::fs::final_path(fd)?;
    let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // safety: w is nul-terminated and the three outputs are valid for writes.
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((total, free, avail))
}

// the posix user and group of this process; windows has neither, so files show as owned by id 0
pub fn user_ids() -> (u32, u32) {
    #[cfg(unix)]
    {
        (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        )
    }
    #[cfg(windows)]
    {
        (0, 0)
    }
}
