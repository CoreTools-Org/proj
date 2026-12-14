// a padded volume mounted at a base directory, whose root shows one folder per attached project
#[cfg(windows)]
use super::cache::lock;
#[cfg(windows)]
use crate::sys::windows::fsp::{self, BackgroundSession, Filesystem, Notifier, PadHandle};
use std::{io, path::Path};
#[cfg(windows)]
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

// winfsp creates the mount point itself, so an empty directory there goes first; the parent must exist
fn clear(at: &Path) -> io::Result<()> {
    if let Some((_, why, fix)) = crate::doctor::mount_point_problem(at) {
        let fix = fix.map(|f| format!(" (fix: {f})")).unwrap_or_default();
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("base {} {why}{fix}", at.display()),
        ));
    }
    if at.exists() {
        std::fs::remove_dir(at)?;
    }
    if let Some(parent) = at.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

// winfsp removes the mount point at unmount; the empty directory is put back when the caller wants it kept
fn restore(at: &Path, recreate: bool) -> io::Result<()> {
    if recreate && !at.exists() {
        std::fs::create_dir_all(at)?;
    }
    Ok(())
}

#[cfg(windows)]
pub struct Base {
    at: PathBuf,
    // where the volume's root shows: a drive's root is `X:\`, because `X:` alone means the drive's current directory
    shown: PathBuf,
    recreate: bool,
    bg: Mutex<Option<BackgroundSession>>,
    pad: PadHandle,
}

#[cfg(windows)]
impl Base {
    pub fn open(at: &Path, allow_other: bool, recreate: bool) -> io::Result<Arc<Base>> {
        clear(at)?;
        match fsp::mount_padded(at, allow_other) {
            Ok((bg, pad)) => Ok(Arc::new(Base {
                at: at.to_path_buf(),
                shown: super::padded::root_of(at),
                recreate,
                bg: Mutex::new(Some(bg)),
                pad,
            })),
            Err(e) => {
                let _ = restore(at, recreate);
                Err(e)
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.shown
    }

    // the project's folder is named for it, unique on this base under case folding
    pub fn attach(
        &self,
        project: &str,
        fs: Box<dyn Filesystem>,
    ) -> io::Result<(u64, String, Notifier)> {
        self.pad.attach(project, fs)
    }

    pub fn detach(&self, slot: u64, wait: Duration) -> io::Result<()> {
        self.pad.detach(slot, wait)
    }

    // unmounting destroys every project still attached
    pub fn close(&self) -> io::Result<()> {
        let Some(bg) = lock(&self.bg).take() else {
            return Ok(());
        };
        bg.unmount()
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.at.display())))?;
        restore(&self.at, self.recreate)
    }
}

#[cfg(windows)]
impl Drop for Base {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU32, Ordering},
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("proj-base-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_empty_base_directory_is_cleared_and_put_back() {
        let s = Scratch::new();
        let at = s.0.join("base");
        std::fs::create_dir(&at).unwrap();
        clear(&at).unwrap();
        assert!(!at.exists());
        restore(&at, true).unwrap();
        assert!(at.is_dir());
        assert_eq!(std::fs::read_dir(&at).unwrap().count(), 0);
    }

    #[test]
    fn a_missing_base_gets_its_parents_and_stays_absent_unless_recreated() {
        let s = Scratch::new();
        let at = s.0.join("deep").join("base");
        clear(&at).unwrap();
        assert!(at.parent().unwrap().is_dir());
        assert!(!at.exists());
        restore(&at, false).unwrap();
        assert!(!at.exists());
    }

    #[test]
    fn a_base_holding_files_or_naming_a_file_is_refused_and_left_alone() {
        let s = Scratch::new();
        let full = s.0.join("full");
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("keep.txt"), b"keep").unwrap();
        let e = clear(&full).unwrap_err();
        assert!(e.to_string().contains("is not empty"), "{e}");
        assert_eq!(std::fs::read(full.join("keep.txt")).unwrap(), b"keep");
        let file = s.0.join("file");
        std::fs::write(&file, b"x").unwrap();
        let e = clear(&file).unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
        assert!(file.is_file());
    }

    #[test]
    fn restore_leaves_an_existing_directory_as_it_is() {
        let s = Scratch::new();
        let at = s.0.join("base");
        std::fs::create_dir(&at).unwrap();
        std::fs::write(at.join("kept"), b"k").unwrap();
        restore(&at, true).unwrap();
        assert!(at.join("kept").is_file());
    }
}
