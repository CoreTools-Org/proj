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
