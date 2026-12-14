// where a join's project shows: a volume of its own, or a folder of a padded volume mounted at a base directory
use crate::crypto::trust::hex;
use std::path::{Path, PathBuf};

const ID_HEX: usize = 12;
const VERBATIM: &str = r"\\?\";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    // the project is the mount: MOUNTPOINT, or ./<project> when None
    Own(Option<PathBuf>),
    // the project is a folder of a padded volume: the --into directory, or ./<project> when None
    Padded(Option<PathBuf>),
}

// padded volumes are the way windows mounts: tools there refuse a working directory that is itself a mount point
pub fn pads_by_default(os: &str) -> bool {
    os == "windows"
}

pub fn choose(mountpoint: Option<&Path>, into: Option<&Path>, os: &str) -> Result<Place, String> {
    match (mountpoint, into) {
        (Some(_), Some(_)) => Err(
            "pass either MOUNTPOINT (the project is the mount) or --into DIR (the project is a folder in DIR), not both"
                .into(),
        ),
        (None, Some(dir)) if dir.as_os_str().is_empty() => {
            Err("--into needs a directory or a drive letter such as X:".into())
        }
        (None, Some(dir)) if pads_by_default(os) => Ok(Place::Padded(Some(dir.to_path_buf()))),
        (None, Some(_)) => Err(format!(
            "--into mounts a padded volume, which {os} does not have: pass a MOUNTPOINT instead"
        )),
        (Some(at), None) => Ok(Place::Own(Some(at.to_path_buf()))),
        (None, None) if pads_by_default(os) => Ok(Place::Padded(None)),
        (None, None) => Ok(Place::Own(None)),
    }
}

// a bare drive letter such as "X:" mounts the volume as that drive
pub fn drive_of(p: &Path) -> Option<char> {
    let s = p.to_str()?;
    let mut c = s.chars();
    let l = c.next().filter(char::is_ascii_alphabetic)?;
    (c.next() == Some(':') && c.next().is_none()).then(|| l.to_ascii_uppercase())
}

// where the volume's root shows: "X:" alone means a drive's current directory, so a drive base is "X:\"
pub fn root_of(at: &Path) -> PathBuf {
    match drive_of(at) {
        Some(l) => PathBuf::from(format!("{l}:\\")),
        None => at.to_path_buf(),
    }
}

// a padded project's node cannot know its root before the project is mounted in its folder of the base
pub fn node_waits(on_base: bool, mounted: bool) -> bool {
    on_base && !mounted
}

// where a node's jobs and commands run: the mounted path when there is one, else the root it was given
pub fn node_root(given: &Path, mounted: Option<&Path>) -> PathBuf {
    mounted.unwrap_or(given).to_path_buf()
}

// one spelling of a base path for comparing and hashing: windows paths ignore case and separators
fn key(at: &Path) -> String {
    let s = at.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(VERBATIM).unwrap_or(&s);
    s.trim_end_matches('\\').to_lowercase()
}

pub fn same_base(a: &Path, b: &Path) -> bool {
    key(a) == key(b)
}

// names the control socket of the process that owns a base, however each terminal spelled the path
pub fn base_id(at: &Path) -> String {
    let h = blake3::hash(key(at).as_bytes());
    let mut s = hex(&h.as_bytes()[..ID_HEX / 2]);
    s.truncate(ID_HEX);
    s
}

// names the control socket of one project's session inside a base
pub fn session_id(at: &Path, tag: &str) -> String {
    let h = blake3::hash(format!("{}\0{tag}", key(at)).as_bytes());
    let mut s = hex(&h.as_bytes()[..ID_HEX / 2]);
    s.truncate(ID_HEX);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<&Path> {
        Some(Path::new(s))
    }

    #[test]
    fn only_windows_pads_by_default() {
        assert!(pads_by_default("windows"));
        assert!(!pads_by_default("linux"));
        assert!(!pads_by_default("macos"));
    }

    #[test]
    fn a_plain_join_is_padded_on_windows_and_a_mount_elsewhere() {
        assert_eq!(choose(None, None, "windows"), Ok(Place::Padded(None)));
        assert_eq!(choose(None, None, "linux"), Ok(Place::Own(None)));
        assert_eq!(choose(None, None, "macos"), Ok(Place::Own(None)));
    }

    #[test]
    fn a_path_argument_keeps_its_meaning_and_into_names_the_base() {
        for os in ["windows", "linux"] {
            assert_eq!(
                choose(p("proj1"), None, os),
                Ok(Place::Own(Some(PathBuf::from("proj1"))))
            );
        }
        assert_eq!(
            choose(None, p(r"C:\work\base"), "windows"),
            Ok(Place::Padded(Some(PathBuf::from(r"C:\work\base"))))
        );
        assert_eq!(
            choose(None, p("X:"), "windows"),
            Ok(Place::Padded(Some(PathBuf::from("X:"))))
        );
    }

    #[test]
    fn into_is_refused_where_there_is_no_padded_volume_and_next_to_a_mountpoint() {
        let e = choose(None, p("base"), "macos").unwrap_err();
        assert!(e.contains("macos") && e.contains("MOUNTPOINT"), "{e}");
        let e = choose(p("a"), p("b"), "windows").unwrap_err();
        assert!(e.contains("not both"), "{e}");
        let e = choose(None, p(""), "windows").unwrap_err();
        assert!(e.contains("--into"), "{e}");
    }

    #[test]
    fn a_padded_node_waits_for_its_folder_and_runs_there() {
        assert!(node_waits(true, false));
        assert!(!node_waits(true, true), "mounted: start now");
        assert!(!node_waits(false, false), "a plain mount starts at once");
        let base = Path::new(r"C:\base");
        let folder = Path::new(r"C:\base\site-2");
        assert_eq!(node_root(base, Some(folder)), folder);
        assert_eq!(node_root(base, None), base);
    }

    #[test]
    fn drive_letters_are_recognised_and_their_root_is_absolute() {
        assert_eq!(drive_of(Path::new("x:")), Some('X'));
        assert_eq!(drive_of(Path::new("X:")), Some('X'));
        assert_eq!(drive_of(Path::new(r"X:\")), None);
        assert_eq!(drive_of(Path::new("XY:")), None);
        assert_eq!(drive_of(Path::new("1:")), None);
        assert_eq!(drive_of(Path::new("base")), None);
        assert_eq!(root_of(Path::new("x:")), PathBuf::from(r"X:\"));
        assert_eq!(root_of(Path::new(r"C:\base")), PathBuf::from(r"C:\base"));
    }

    #[test]
    fn a_base_has_one_id_however_its_path_is_spelled() {
        let want = base_id(Path::new(r"C:\Users\me\proj"));
        for same in [
            r"c:\users\me\proj",
            r"C:\Users\me\proj\",
            "C:/Users/me/proj",
            r"\\?\C:\Users\me\proj",
        ] {
            assert_eq!(base_id(Path::new(same)), want, "{same}");
            assert!(same_base(Path::new(same), Path::new(r"C:\Users\me\proj")));
        }
        assert_ne!(base_id(Path::new(r"C:\Users\me\other")), want);
        assert_eq!(base_id(Path::new("x:")), base_id(Path::new(r"X:\")));
        assert_eq!(want.len(), ID_HEX);
        assert!(want.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn a_project_session_id_depends_on_both_the_base_and_the_project() {
        let a = Path::new(r"C:\base");
        assert_eq!(
            session_id(a, "site"),
            session_id(Path::new(r"c:\BASE\"), "site")
        );
        assert_ne!(session_id(a, "site"), session_id(a, "docs"));
        assert_ne!(
            session_id(a, "site"),
            session_id(Path::new(r"C:\other"), "site")
        );
        assert_ne!(session_id(a, "site"), base_id(a));
    }
}
