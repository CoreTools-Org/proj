// absolute paths as the rest of proj handles them: on windows, without the verbatim prefix wherever that names the same file
use std::{
    io,
    path::{Path, PathBuf},
};

pub fn canonicalize(p: impl AsRef<Path>) -> io::Result<PathBuf> {
    let c = std::fs::canonicalize(p)?;
    #[cfg(windows)]
    {
        Ok(plain(c))
    }
    #[cfg(unix)]
    {
        Ok(c)
    }
}

// std adds the verbatim prefix back itself for a path too long to pass without it
#[cfg(windows)]
pub fn plain(p: PathBuf) -> PathBuf {
    let Some(s) = p.to_str() else { return p };
    let (short, tail) = if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        (format!(r"\\{unc}"), unc.to_owned())
    } else if let Some(rest) = s.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
        && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
    {
        (rest.to_owned(), rest.get(3..).unwrap_or("").to_owned())
    } else {
        return p;
    };
    let bad = tail
        .split('\\')
        .filter(|c| !c.is_empty())
        .any(|c| !crate::sys::windows::fs::creatable(c));
    if bad { p } else { PathBuf::from(short) }
}

// a path read from a file git or proj wrote; on windows those are utf-8 text
pub fn from_bytes(b: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    {
        Some(Path::new(
            <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b),
        ))
    }
    #[cfg(windows)]
    {
        std::str::from_utf8(b).ok().map(Path::new)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn verbatim_prefix_is_dropped_only_where_the_path_survives_without_it() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\Users\a\proj")),
            PathBuf::from(r"C:\Users\a\proj")
        );
        assert_eq!(plain(PathBuf::from(r"\\?\C:\")), PathBuf::from(r"C:\"));
        assert_eq!(
            plain(PathBuf::from(r"\\?\UNC\srv\share\x")),
            PathBuf::from(r"\\srv\share\x")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\a\nul")),
            PathBuf::from(r"\\?\C:\a\nul")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\a\b.")),
            PathBuf::from(r"\\?\C:\a\b.")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\Volume{x}\a")),
            PathBuf::from(r"\\?\Volume{x}\a")
        );
    }
}

// an open for reading that a fifo or device in the file's place cannot stall
pub fn open_read_nonblock(p: &Path) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK);
    // a directory opens too, as on unix, so the caller's own file-type check decides
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut o,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
    );
    o.open(p)
}

// `name` in dir as the shell would run it: an executable file, on windows also with each PATHEXT extension
pub fn executable_in(dir: &Path, name: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::metadata(&p)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .then_some(p)
    }
    #[cfg(windows)]
    {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        exts.split(';')
            .filter(|e| !e.is_empty())
            .map(|e| dir.join(format!("{name}{}", e.to_ascii_lowercase())))
            .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()))
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
pub enum Known {
    Profile,
    RoamingAppData,
    LocalAppData,
    Downloads,
}

// a shell known folder: the same answer from powershell, cmd, git bash and a service, whatever HOME says
#[cfg(windows)]
pub fn known_folder(which: Known) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_Profile, FOLDERID_RoamingAppData,
            KF_FLAG_DEFAULT, SHGetKnownFolderPath,
        },
    };
    let id = match which {
        Known::Profile => &FOLDERID_Profile,
        Known::RoamingAppData => &FOLDERID_RoamingAppData,
        Known::LocalAppData => &FOLDERID_LocalAppData,
        Known::Downloads => &FOLDERID_Downloads,
    };
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // safety: id is a known folder guid and raw receives a string the shell allocates.
    let hr =
        unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut raw) };
    let path = (hr >= 0 && !raw.is_null()).then(|| {
        // safety: on success raw is a nul-terminated utf-16 string.
        let len = unsafe { (0..).take_while(|&i| *raw.add(i) != 0).count() };
        // safety: raw holds len units before its terminator.
        let units = unsafe { std::slice::from_raw_parts(raw, len) };
        PathBuf::from(std::ffi::OsString::from_wide(units))
    });
    // safety: the shell allocated raw with the com allocator, and it is freed once, null included.
    unsafe { CoTaskMemFree(raw.cast()) };
    path.filter(|p| p.is_absolute())
}
