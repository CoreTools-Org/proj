use crate::sys::fd::AsFd;
use std::{
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::{
    Wdk::Storage::FileSystem::{FILE_CASE_SENSITIVE_INFORMATION, FileCaseSensitiveInformation},
    Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, GetDriveTypeW,
            GetVolumeInformationByHandleW, GetVolumePathNameW,
        },
        System::{
            SystemServices::FILE_CS_FLAG_CASE_SENSITIVE_DIR, WindowsProgramming::DRIVE_REMOTE,
        },
    },
};

// (filesystem type, on a local disk, case sensitive) of the volume holding path; case is a per-directory flag on ntfs
pub fn volume_of(path: &Path) -> io::Result<(String, bool, bool)> {
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut fs_name = [0u16; 64];
    // safety: the handle is open and fs_name is writable for its length.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle() as HANDLE,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let ty = String::from_utf16_lossy(
        &fs_name[..fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len())],
    );
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 1024];
    // safety: wide is nul-terminated and root is writable for its length.
    let local = if unsafe {
        GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32)
    } != 0
    {
        // safety: root now holds a nul-terminated volume path.
        unsafe { GetDriveTypeW(root.as_ptr()) != DRIVE_REMOTE }
    } else {
        true
    };
    let cs = super::nt::query::<FILE_CASE_SENSITIVE_INFORMATION>(
        f.as_fd(),
        FileCaseSensitiveInformation,
    )
    .is_ok_and(|c| c.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0);
    Ok((ty, local, cs))
}
