// what a file carries besides its bytes, kept when a replacement is written through a temp: attributes, named streams, an explicit dacl
use super::{
    errno::Errno,
    fs::{attr_tag, reopen, set_attributes},
    nt::{self, Create, SHARE_ALL},
};
use crate::sys::fd::{AsFd, BorrowedFd};
use std::{io, os::windows::io::AsRawHandle, ptr::null_mut};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_OPEN, FILE_OVERWRITE_IF, FILE_STREAM_INFORMATION, FileStreamInformation,
    },
    Win32::{
        Foundation::{HANDLE, HLOCAL, LocalFree},
        Security::{
            ACL,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
            UNPROTECTED_DACL_SECURITY_INFORMATION,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
            FILE_ATTRIBUTE_SYSTEM, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
            FILE_WRITE_ATTRIBUTES, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
        },
    },
};

const KEPT: u32 =
    FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;

pub fn copy_meta(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> io::Result<()> {
    let w = reopen(
        to,
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | WRITE_DAC | READ_CONTROL | SYNCHRONIZE,
        0,
    )?;
    let (src, _) = attr_tag(from)?;
    let (dst, _) = attr_tag(w.as_fd())?;
    let want = (dst & !KEPT & !FILE_ATTRIBUTE_NORMAL) | (src & KEPT);
    if want != dst & !FILE_ATTRIBUTE_NORMAL {
        set_attributes(w.as_fd(), want)?;
    }
    copy_streams(from, to)?;
    copy_dacl(from, w.as_fd())
}

fn stream_names(fd: BorrowedFd<'_>) -> Result<Vec<Vec<u16>>, Errno> {
    let buf = nt::query_var(fd, FileStreamInformation, 4096)?;
    let bytes = buf.as_ptr().cast::<u8>();
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        // safety: at is an entry offset inside the filled buffer, entries are 8-aligned.
        let e = unsafe { &*bytes.add(at).cast::<FILE_STREAM_INFORMATION>() };
        if e.StreamNameLength == 0 {
            break;
        }
        let name_at = at + std::mem::offset_of!(FILE_STREAM_INFORMATION, StreamName);
        // safety: the kernel wrote StreamNameLength bytes of name after the header.
        let name = unsafe {
            std::slice::from_raw_parts(
                bytes.add(name_at).cast::<u16>(),
                e.StreamNameLength as usize / 2,
            )
        };
        if name != "::$DATA".encode_utf16().collect::<Vec<_>>().as_slice() {
            out.push(name.to_vec());
        }
        if e.NextEntryOffset == 0 {
            break;
        }
        at += e.NextEntryOffset as usize;
    }
    Ok(out)
}

fn copy_streams(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> io::Result<()> {
    for name in stream_names(from)? {
        let r = nt::create(
            from,
            &name,
            &Create {
                access: FILE_GENERIC_READ,
                attrs: 0,
                share: SHARE_ALL,
                disposition: FILE_OPEN,
                options: 0,
            },
        )?;
        let w = nt::create(
            to,
            &name,
            &Create {
                access: FILE_GENERIC_WRITE,
                attrs: 0,
                share: SHARE_ALL,
                disposition: FILE_OVERWRITE_IF,
                options: 0,
            },
        )?;
        crate::sys::fs_windows::copy_rw(r.as_fd(), w.as_fd())?;
    }
    Ok(())
}

struct Sd(PSECURITY_DESCRIPTOR);
impl Drop for Sd {
    fn drop(&mut self) {
        // safety: the descriptor was allocated by GetSecurityInfo and is freed once.
        unsafe { LocalFree(self.0 as HLOCAL) };
    }
}

// a dacl that is protected or carries its own entries travels; one only inherited is already what the new file got
fn copy_dacl(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> io::Result<()> {
    let mut dacl: *mut ACL = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // safety: from is open and the outputs point into sd, freed by the guard.
    let r = unsafe {
        GetSecurityInfo(
            from.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r as i32));
    }
    let _g = Sd(sd);
    let (mut ctl, mut rev) = (0u16, 0u32);
    // safety: sd is a valid descriptor.
    if unsafe { GetSecurityDescriptorControl(sd, &mut ctl, &mut rev) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let protected = ctl & SE_DACL_PROTECTED != 0;
    if !protected && !has_own_entries(dacl) {
        return Ok(());
    }
    let how = if protected {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    // safety: to is open with write-dac rights and dacl lives inside sd.
    let r = unsafe {
        SetSecurityInfo(
            to.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | how,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r as i32));
    }
    Ok(())
}

fn has_own_entries(dacl: *mut ACL) -> bool {
    use windows_sys::Win32::Security::{ACE_HEADER, GetAce, INHERITED_ACE};
    if dacl.is_null() {
        return false;
    }
    // safety: dacl is a valid acl and AceCount is its entry count.
    let n = unsafe { (*dacl).AceCount };
    (0..u32::from(n)).any(|i| {
        let mut ace = null_mut();
        // safety: i is below the ace count.
        unsafe {
            GetAce(dacl, i, &mut ace) != 0
                && u32::from((*ace.cast::<ACE_HEADER>()).AceFlags) & INHERITED_ACE == 0
        }
    })
}
