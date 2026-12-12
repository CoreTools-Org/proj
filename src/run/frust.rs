// frust wrappers (fcargo, fclippy, frustc ...) take over rust commands when installed and wanted; args and exit codes pass through

use crate::{cloud::buildcache, settings};
use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub const BYPASS_ENV: &str = "FRUST_BYPASS";
pub const LABEL: &str = "frust";

// the first executable file called `name` in the PATH-style list
pub fn find_in(name: &str, path: &OsStr) -> Option<PathBuf> {
    env::split_paths(path).find_map(|d| crate::sys::paths::executable_in(&d, name))
}

fn path_var() -> OsString {
    env::var_os("PATH").unwrap_or_default()
}

pub fn available_in(path: &OsStr) -> bool {
    find_in("fcargo", path).is_some() && find_in("fclippy", path).is_some()
}

// fcargo and fclippy are installed; looked up once per process
pub fn available() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| available_in(&path_var()))
}

// an explicit FRUST_BYPASS (anything but empty or 0) means cargo untouched
pub fn bypassed(v: Option<&OsStr>) -> bool {
    v.is_some_and(|v| !v.is_empty() && v != OsStr::new("0"))
}

fn swap(program: &str, rest: &[String]) -> Vec<String> {
    std::iter::once(program.to_owned())
        .chain(rest.iter().cloned())
        .collect()
}

// only bare program names are swapped: a path names that exact program
pub fn equivalent(argv: &[String]) -> Option<Vec<String>> {
    let first = argv.first()?;
    let rest = &argv[1..];
    let program = match first.as_str() {
        "cargo" => {
            let toolchain = rest.first().is_some_and(|a| a.starts_with('+'));
            // fclippy is cargo clippy itself, so a +toolchain keeps to fcargo, which takes it
            if !toolchain && rest.first().map(String::as_str) == Some("clippy") {
                return Some(swap("fclippy", &rest[1..]));
            }
            "fcargo"
        }
        "rustc" => "frustc",
        "rustfmt" => "frustfmt",
        "rustdoc" => "frustdoc",
        "rustup" => "frustup",
        _ => return None,
    };
    Some(swap(program, rest))
}

// the argv to run instead, or None to run it as given
pub fn rewrite_with(
    argv: &[String],
    prefer: bool,
    bypass: bool,
    path: &OsStr,
) -> Option<Vec<String>> {
    if !prefer || bypass {
        return None;
    }
    let out = equivalent(argv)?;
    find_in(&out[0], path)?;
    Some(out)
}

// build.prefer_frust: .proj first, then the central config, then true
pub fn preferred(root: &Path) -> bool {
    let central = settings::load_default()
        .map(|(s, _)| s.build_defaults())
        .unwrap_or_default();
    buildcache::effective_config(root, &central)
        .ok()
        .and_then(|c| c.prefer_frust)
        .unwrap_or(true)
}

pub fn rewrite(argv: &[String], root: &Path) -> Option<Vec<String>> {
    if bypassed(env::var_os(BYPASS_ENV).as_deref()) || equivalent(argv).is_none() {
        return None;
    }
    rewrite_with(argv, preferred(root), false, &path_var())
}

// whether rust tasks for this project run through frust
pub fn wanted(root: &Path) -> bool {
    !bypassed(env::var_os(BYPASS_ENV).as_deref()) && available() && preferred(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn exe(n: &str) -> String {
        format!("{n}{}", env::consts::EXE_SUFFIX)
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn bin_dir(tag: &str, names: &[&str]) -> PathBuf {
        let dir = env::temp_dir().join(format!("proj-frust-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for n in names {
            let p = dir.join(exe(n));
            fs::write(&p, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        dir
    }

    #[test]
    fn a_fake_fcargo_and_fclippy_on_the_given_path_are_detected() {
        let dir = bin_dir("detect", &["fcargo", "fclippy"]);
        assert!(available_in(dir.as_os_str()));
        assert_eq!(
            find_in("fcargo", dir.as_os_str()),
            Some(dir.join(exe("fcargo")))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn both_tools_are_needed_and_a_file_that_cannot_run_does_not_count() {
        let only = bin_dir("only", &["fcargo"]);
        assert!(!available_in(only.as_os_str()));
        let plain = only.join("fclippy");
        fs::write(&plain, "x").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&plain, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        assert!(!available_in(only.as_os_str()));
        assert!(!available_in(OsStr::new("")));
        let _ = fs::remove_dir_all(&only);
    }

    #[test]
    fn cargo_becomes_fcargo_and_clippy_becomes_fclippy() {
        assert_eq!(
            equivalent(&v(&["cargo", "build"])),
            Some(v(&["fcargo", "build"]))
        );
        assert_eq!(
            equivalent(&v(&["cargo", "clippy", "--", "-D", "warnings"])),
            Some(v(&["fclippy", "--", "-D", "warnings"]))
        );
        assert_eq!(
            equivalent(&v(&["cargo", "clippy", "--all-targets"])),
            Some(v(&["fclippy", "--all-targets"]))
        );
        assert_eq!(
            equivalent(&v(&["cargo", "+nightly", "clippy"])),
            Some(v(&["fcargo", "+nightly", "clippy"]))
        );
        assert_eq!(
            equivalent(&v(&["cargo", "test", "-p", "x"])),
            Some(v(&["fcargo", "test", "-p", "x"]))
        );
        assert_eq!(equivalent(&v(&["cargo"])), Some(v(&["fcargo"])));
    }

    #[test]
    fn the_other_rust_tools_map_one_to_one() {
        assert_eq!(
            equivalent(&v(&["rustc", "a.rs"])),
            Some(v(&["frustc", "a.rs"]))
        );
        assert_eq!(
            equivalent(&v(&["rustfmt", "--check"])),
            Some(v(&["frustfmt", "--check"]))
        );
        assert_eq!(
            equivalent(&v(&["rustdoc", "x"])),
            Some(v(&["frustdoc", "x"]))
        );
        assert_eq!(
            equivalent(&v(&["rustup", "show"])),
            Some(v(&["frustup", "show"]))
        );
    }

    #[test]
    fn other_programs_paths_and_frust_itself_are_left_alone() {
        assert_eq!(equivalent(&v(&["make"])), None);
        assert_eq!(equivalent(&v(&["/usr/bin/cargo", "build"])), None);
        assert_eq!(equivalent(&v(&["fcargo", "build"])), None);
        assert_eq!(equivalent(&v(&["cargo-clippy"])), None);
        assert_eq!(equivalent(&[]), None);
    }

    #[test]
    fn rewriting_needs_the_preference_no_bypass_and_the_replacement_installed() {
        let dir = bin_dir("rewrite", &["fcargo", "fclippy", "frustc"]);
        let path = dir.as_os_str();
        let argv = v(&["cargo", "build"]);
        assert_eq!(
            rewrite_with(&argv, true, false, path),
            Some(v(&["fcargo", "build"]))
        );
        assert_eq!(
            rewrite_with(&v(&["rustc", "a.rs"]), true, false, path),
            Some(v(&["frustc", "a.rs"]))
        );
        assert_eq!(rewrite_with(&argv, false, false, path), None);
        assert_eq!(rewrite_with(&argv, true, true, path), None);
        assert_eq!(
            rewrite_with(&v(&["rustfmt", "a.rs"]), true, false, path),
            None
        );
        assert_eq!(rewrite_with(&argv, true, false, OsStr::new("")), None);
        assert_eq!(rewrite_with(&v(&["ls"]), true, false, path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn frust_bypass_counts_when_set_to_anything_but_empty_or_zero() {
        assert!(bypassed(Some(OsStr::new("1"))));
        assert!(bypassed(Some(OsStr::new("true"))));
        assert!(!bypassed(Some(OsStr::new("0"))));
        assert!(!bypassed(Some(OsStr::new(""))));
        assert!(!bypassed(None));
    }
}
