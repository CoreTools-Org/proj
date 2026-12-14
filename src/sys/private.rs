// files and directories only the current user can reach: mode 0600/0700 on unix, a protected owner-only dacl on windows
use std::{
    fs::{self, File},
    io,
    path::Path,
};

fn refuse(kind: io::ErrorKind, msg: String) -> io::Error {
    io::Error::new(kind, msg)
}

#[cfg(unix)]
mod imp {
    use super::{File, Path, fs, io, refuse};
    use std::fs::{DirBuilder, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    fn uid() -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn loose(mode: u32) -> bool {
        mode & 0o077 != 0
    }

    pub fn check(m: &fs::Metadata, p: &Path, fix: &str) -> io::Result<()> {
        if m.uid() != uid() {
            return Err(refuse(
                io::ErrorKind::PermissionDenied,
                format!("{} is not owned by the current user", p.display()),
            ));
        }
        if loose(m.mode()) {
            return Err(refuse(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is accessible by other users (mode {:o}); run chmod {fix} on it",
                    p.display(),
                    m.mode() & 0o777
                ),
            ));
        }
        Ok(())
    }

    pub fn check_dir_access(dir: &Path, m: &fs::Metadata) -> io::Result<()> {
        check(m, dir, "700")
    }

    pub fn check_file_access(f: &File, p: &Path) -> io::Result<()> {
        check(&f.metadata()?, p, "600")
    }

    pub fn create_dir(dir: &Path) -> io::Result<()> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }

    pub fn create_new_dir(dir: &Path) -> io::Result<()> {
        DirBuilder::new().mode(0o700).create(dir)
    }

    pub fn open_nofollow(p: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(p)
    }

    pub fn create_file(p: &Path) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(p)
    }
}

#[cfg(windows)]
mod imp {
    use super::{File, Path, fs, io, refuse};
    use std::{
        os::windows::{
            ffi::OsStrExt,
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle},
        },
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
            GetAclInformation, GetTokenInformation, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY,
            TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid,
            WinLocalSystemSid,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
        System::{
            SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    struct Local(*mut core::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // safety: the pointer was allocated by the system with LocalAlloc and is freed once.
                unsafe { LocalFree(self.0 as HLOCAL) };
            }
        }
    }

    fn last() -> io::Error {
        io::Error::last_os_error()
    }

    fn user_sid() -> io::Result<Vec<u8>> {
        let mut tok: HANDLE = null_mut();
        // safety: the pseudo handle names this process and tok is valid for writes.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
            return Err(last());
        }
        let mut buf = vec![0u64; 64];
        let mut n = 0u32;
        // safety: buf is writable for its length and tok is a live token handle.
        let ok = unsafe {
            GetTokenInformation(
                tok,
                TokenUser,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut n,
            )
        };
        // safety: tok is owned here.
        unsafe { CloseHandle(tok) };
        if ok == 0 {
            return Err(last());
        }
        // safety: the call filled a TOKEN_USER whose sid points into buf.
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        Ok(sid_bytes(sid))
    }

    fn sid_bytes(sid: PSID) -> Vec<u8> {
        // safety: a valid sid is 8 bytes of header plus four bytes per sub-authority, counted at offset 1.
        unsafe {
            let n = *sid.cast::<u8>().add(1) as usize;
            std::slice::from_raw_parts(sid.cast::<u8>(), 8 + 4 * n).to_vec()
        }
    }

    fn well_known(t: WELL_KNOWN_SID_TYPE) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut n = buf.len() as u32;
        // safety: buf is writable for n bytes.
        if unsafe { CreateWellKnownSid(t, null_mut(), buf.as_mut_ptr().cast(), &mut n) } == 0 {
            return Err(last());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }

    fn same(a: PSID, b: &[u8]) -> bool {
        // safety: both are valid sids for the call.
        unsafe { EqualSid(a, b.as_ptr() as PSID) != 0 }
    }

    fn sid_string(sid: &[u8]) -> io::Result<String> {
        let mut s: *mut u16 = null_mut();
        // safety: sid is valid and s receives a LocalAlloc'd string freed by the guard.
        if unsafe { ConvertSidToStringSidW(sid.as_ptr() as PSID, &mut s) } == 0 {
            return Err(last());
        }
        let _g = Local(s.cast());
        // safety: the returned string is nul-terminated.
        let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
        // safety: len u16s were just counted inside the string.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(s, len)
        }))
    }

    pub fn user_sid_string() -> io::Result<String> {
        sid_string(&user_sid()?)
    }

    fn admin_member() -> bool {
        let Ok(admins) = well_known(WinBuiltinAdministratorsSid) else {
            return false;
        };
        let mut member = 0;
        // safety: a null token checks the calling thread's effective token.
        unsafe {
            CheckTokenMembership(null_mut(), admins.as_ptr() as PSID, &mut member) != 0
                && member != 0
        }
    }

    fn check(h: HANDLE, p: &Path) -> io::Result<()> {
        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // safety: h is open for the call and the outputs point into sd, freed by the guard.
        let r = unsafe {
            GetSecurityInfo(
                h,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r as i32));
        }
        let _g = Local(sd);
        let me = user_sid()?;
        let system = well_known(WinLocalSystemSid)?;
        let admins = well_known(WinBuiltinAdministratorsSid)?;
        // an elevated token makes the administrators group the owner of what it creates
        if !same(owner, &me) && !(same(owner, &admins) && admin_member()) {
            return Err(refuse(
                io::ErrorKind::PermissionDenied,
                format!("{} is not owned by the current user", p.display()),
            ));
        }
        let open = || {
            refuse(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is accessible by other users; limit its permissions to your account (icacls \"{}\" /inheritance:r /grant:r %USERNAME%:F)",
                    p.display(),
                    p.display()
                ),
            )
        };
        if dacl.is_null() {
            return Err(open());
        }
        // safety: dacl is a valid acl inside sd.
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // safety: as above; info is valid for writes.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(last());
        }
        for i in 0..info.AceCount {
            let mut ace: *mut core::ffi::c_void = null_mut();
            // safety: i is below the ace count of a valid acl.
            if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
                return Err(last());
            }
            // safety: every ace starts with its header.
            let head = unsafe { &*ace.cast::<ACE_HEADER>() };
            let ty = head.AceType as u32;
            // callback, object and other allow forms can grant others in ways this check cannot read
            if ty != ACCESS_ALLOWED_ACE_TYPE && ty != ACCESS_DENIED_ACE_TYPE {
                return Err(open());
            }
            if ty == ACCESS_DENIED_ACE_TYPE || head.AceFlags as u32 & INHERIT_ONLY_ACE != 0 {
                continue;
            }
            // safety: an access-allowed ace's sid starts at SidStart.
            let sid = unsafe { (&raw const (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart) as PSID };
            if !same(sid, &me) && !same(sid, &system) && !same(sid, &admins) {
                return Err(open());
            }
        }
        Ok(())
    }

    // the user and the system account only, not inherited from the parent
    fn private_sd(container: bool) -> io::Result<Local> {
        let me = sid_string(&user_sid()?)?;
        let inh = if container { "OICI" } else { "" };
        let sddl: Vec<u16> = format!("D:P(A;{inh};FA;;;{me})(A;{inh};FA;;;SY)")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // safety: sddl is nul-terminated and sd receives a LocalAlloc'd descriptor freed by the guard.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        } == 0
        {
            return Err(last());
        }
        Ok(Local(sd))
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    fn attrs(sd: &Local) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        }
    }

    // the owner check alone, for a directory that is about to become a mount point
    pub fn owned_by_me(p: &Path) -> bool {
        let Ok(f) = fs::OpenOptions::new()
            .access_mode(windows_sys::Win32::Storage::FileSystem::READ_CONTROL)
            .custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS
                    | FILE_FLAG_OPEN_REPARSE_POINT,
            )
            .open(p)
        else {
            return false;
        };
        let mut owner: PSID = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // safety: the handle is open and the outputs point into sd, freed by the guard.
        let r = unsafe {
            GetSecurityInfo(
                f.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            )
        };
        if r != 0 {
            return false;
        }
        let _g = Local(sd);
        user_sid().is_ok_and(|me| same(owner, &me))
            || well_known(WinBuiltinAdministratorsSid)
                .is_ok_and(|a| same(owner, &a) && admin_member())
    }

    pub fn check_dir_access(dir: &Path, _m: &fs::Metadata) -> io::Result<()> {
        let f = fs::OpenOptions::new()
            .access_mode(windows_sys::Win32::Storage::FileSystem::READ_CONTROL)
            .custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS
                    | FILE_FLAG_OPEN_REPARSE_POINT,
            )
            .open(dir)?;
        check(f.as_raw_handle() as HANDLE, dir)
    }

    pub fn check_file_access(f: &File, p: &Path) -> io::Result<()> {
        check(f.as_raw_handle() as HANDLE, p)
    }

    pub fn create_dir(dir: &Path) -> io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_dir(parent)?;
        }
        let sd = private_sd(true)?;
        let sa = attrs(&sd);
        // safety: the path is nul-terminated and sa points at a live descriptor.
        if unsafe { CreateDirectoryW(wide(dir).as_ptr(), &sa) } == 0 {
            let e = last();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn create_new_dir(dir: &Path) -> io::Result<()> {
        let sd = private_sd(true)?;
        let sa = attrs(&sd);
        // safety: the path is nul-terminated and sa points at a live descriptor.
        if unsafe { CreateDirectoryW(wide(dir).as_ptr(), &sa) } == 0 {
            return Err(last());
        }
        Ok(())
    }

    pub fn open_nofollow(p: &Path) -> io::Result<File> {
        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)?;
        use std::os::windows::fs::MetadataExt;
        if f.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::from_raw_os_error(
                windows_sys::Win32::Foundation::ERROR_STOPPED_ON_SYMLINK as i32,
            ));
        }
        Ok(f)
    }

    pub fn create_file(p: &Path) -> io::Result<File> {
        let sd = private_sd(false)?;
        let sa = attrs(&sd);
        // safety: the path is nul-terminated and sa points at a live descriptor.
        let h = unsafe {
            CreateFileW(
                wide(p).as_ptr(),
                GENERIC_WRITE,
                // shared like any std handle: another writer may open, lock or rename it meanwhile, as on unix
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(last());
        }
        // safety: h is a fresh file handle owned by nobody else.
        Ok(unsafe { File::from_raw_handle(h as _) })
    }
}

pub fn check_dir(dir: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(dir)?;
    if !m.is_dir() {
        return Err(refuse(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        ));
    }
    imp::check_dir_access(dir, &m)
}

pub fn ensure_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => imp::create_dir(dir)?,
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    check_dir(dir)
}

pub fn open(p: &Path) -> io::Result<File> {
    let f = imp::open_nofollow(p)?;
    if !f.metadata()?.is_file() {
        return Err(refuse(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", p.display()),
        ));
    }
    imp::check_file_access(&f, p)?;
    Ok(f)
}

// owned by the current user, not following a final link
pub fn is_mine(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(p).is_ok_and(|m| m.uid() == rustix::process::getuid().as_raw())
    }
    #[cfg(windows)]
    {
        imp::owned_by_me(p)
    }
}

pub fn create(p: &Path) -> io::Result<File> {
    imp::create_file(p)
}

pub fn create_dir(dir: &Path) -> io::Result<()> {
    imp::create_dir(dir)
}

// one new directory that must not exist yet
pub fn create_new_dir(dir: &Path) -> io::Result<()> {
    imp::create_new_dir(dir)
}

#[cfg(windows)]
pub use imp::{owned_by_me, user_sid_string};

// whether only the current user (and the system) can reach p: the mode bits on unix, the dacl on windows
#[cfg(test)]
pub fn is_private(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(p).is_ok_and(|m| m.mode() & 0o077 == 0)
    }
    #[cfg(windows)]
    {
        if fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
            check_dir(p).is_ok()
        } else {
            open(p).is_ok()
        }
    }
}
