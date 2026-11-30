// per-machine links from a local directory to a cloud project, kept in the state directory

use crate::config::{self, Dirs};
use crate::crypto::trust;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, io,
    path::{Path, PathBuf},
};

pub const LINKS_FILE: &str = "links.json";
const LINKS_MAX: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    // the linked directory; a path below it resolves to this link
    pub path: PathBuf,
    pub project_id: String,
    pub project: String,
    pub url: String,
    pub linked_unix: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    #[serde(default)]
    links: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    project_id: String,
    project: String,
    url: String,
    #[serde(default)]
    linked_unix: u64,
}

fn file(dirs: &Dirs) -> PathBuf {
    dirs.state.join(LINKS_FILE)
}

fn load(dirs: &Dirs) -> io::Result<Store> {
    let raw = match config::read_private(&file(dirs), LINKS_MAX) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(e) => return Err(e),
    };
    serde_json::from_slice(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid: {e}", file(dirs).display()),
        )
    })
}

fn save(dirs: &Dirs, store: &Store) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(store).map_err(io::Error::other)?;
    config::write_private(&dirs.state, LINKS_FILE, &json)
}

// the key a directory is stored under: absolute, symlinks resolved when it exists
pub fn normalize(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    Ok(std::fs::canonicalize(&abs).unwrap_or(abs))
}

fn key(path: &Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path is not valid UTF-8"))
}

fn info(path: &str, e: &Entry) -> LinkInfo {
    LinkInfo {
        path: PathBuf::from(path),
        project_id: e.project_id.clone(),
        project: e.project.clone(),
        url: e.url.clone(),
        linked_unix: e.linked_unix,
    }
}

// replaces any link already on `path`
pub fn record(
    dirs: &Dirs,
    path: &Path,
    project_id: &str,
    project: &str,
    url: &str,
) -> io::Result<LinkInfo> {
    let path = normalize(path)?;
    config::ensure_private_dir(&dirs.state)?;
    let mut store = load(dirs)?;
    let k = key(&path)?;
    let entry = Entry {
        project_id: project_id.to_owned(),
        project: project.to_owned(),
        url: url.to_owned(),
        linked_unix: trust::now_unix(),
    };
    let out = info(&k, &entry);
    store.links.insert(k, entry);
    save(dirs, &store)?;
    Ok(out)
}

// the link on exactly `path`, if there was one
pub fn remove(dirs: &Dirs, path: &Path) -> io::Result<Option<LinkInfo>> {
    let path = normalize(path)?;
    let mut store = load(dirs)?;
    let k = key(&path)?;
    let Some(e) = store.links.remove(&k) else {
        return Ok(None);
    };
    save(dirs, &store)?;
    Ok(Some(info(&k, &e)))
}

// drops links whose directory is gone and that are older than `min_age_s`; returns how many went
pub fn prune_missing(dirs: &Dirs, now: u64, min_age_s: u64) -> io::Result<usize> {
    let mut store = load(dirs)?;
    let before = store.links.len();
    store.links.retain(|p, e| {
        now.saturating_sub(e.linked_unix) < min_age_s || std::fs::symlink_metadata(p).is_ok()
    });
    let gone = before - store.links.len();
    if gone > 0 {
        save(dirs, &store)?;
    }
    Ok(gone)
}

pub fn list(dirs: &Dirs) -> io::Result<Vec<LinkInfo>> {
    Ok(load(dirs)?.links.iter().map(|(p, e)| info(p, e)).collect())
}

// the nearest link on `path` or one of its ancestors
pub fn nearest(dirs: &Dirs, path: &Path) -> io::Result<Option<LinkInfo>> {
    let store = load(dirs)?;
    let path = normalize(path)?;
    Ok(path.ancestors().find_map(|a| {
        a.to_str()
            .and_then(|k| store.links.get(k).map(|e| info(k, e)))
    }))
}

// for the terminal interface: any problem reading the links is "not linked"
pub fn linked_project(path: &Path) -> Option<LinkInfo> {
    let dirs = Dirs::discover().ok()?;
    nearest(&dirs, path).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};

    fn scratch(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let base = env::temp_dir().join(format!("proj-links-{tag}-{}", trust::hex(&r)));
        fs::create_dir_all(&base).unwrap();
        fs::canonicalize(&base).unwrap()
    }

    fn dirs(base: &Path) -> Dirs {
        Dirs::under(&base.join("home"))
    }

    #[test]
    fn a_link_is_recorded_listed_and_removed() {
        let base = scratch("basic");
        let d = dirs(&base);
        let proj = base.join("web");
        fs::create_dir_all(&proj).unwrap();
        assert!(list(&d).unwrap().is_empty());
        let l = record(&d, &proj, "p1", "web", "https://proj.sh").unwrap();
        assert_eq!(
            (l.path.as_path(), l.project_id.as_str(), l.project.as_str()),
            (proj.as_path(), "p1", "web")
        );
        assert_eq!(fs::metadata(file(&d)).unwrap().mode() & 0o777, 0o600);
        record(&d, &proj, "p2", "web2", "https://proj.sh").unwrap();
        let all = list(&d).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].project_id, "p2");
        assert_eq!(remove(&d, &proj).unwrap().unwrap().project_id, "p2");
        assert!(remove(&d, &proj).unwrap().is_none());
        assert!(list(&d).unwrap().is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn links_to_gone_folders_are_pruned_only_once_old() {
        let base = scratch("prune");
        let d = dirs(&base);
        let (kept, gone, young) = (base.join("kept"), base.join("gone"), base.join("young"));
        for p in [&kept, &gone, &young] {
            fs::create_dir_all(p).unwrap();
            record(&d, p, "p", "p", "https://proj.sh").unwrap();
        }
        fs::remove_dir_all(&gone).unwrap();
        fs::remove_dir_all(&young).unwrap();
        let mut store = load(&d).unwrap();
        for (k, e) in store.links.iter_mut() {
            if !k.ends_with("young") {
                e.linked_unix = 1_000;
            }
        }
        save(&d, &store).unwrap();
        assert_eq!(prune_missing(&d, trust::now_unix(), 86_400).unwrap(), 1);
        let left: Vec<_> = list(&d).unwrap().into_iter().map(|l| l.path).collect();
        assert_eq!(left, vec![kept.clone(), young.clone()]);
        assert_eq!(prune_missing(&d, trust::now_unix(), 86_400).unwrap(), 0);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_nearest_ancestor_link_wins() {
        let base = scratch("nearest");
        let d = dirs(&base);
        let deep = base.join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();
        assert!(nearest(&d, &deep).unwrap().is_none());
        record(&d, &base.join("a"), "outer", "outer", "https://proj.sh").unwrap();
        assert_eq!(nearest(&d, &deep).unwrap().unwrap().project_id, "outer");
        record(
            &d,
            &base.join("a").join("b"),
            "inner",
            "inner",
            "https://proj.sh",
        )
        .unwrap();
        let hit = nearest(&d, &deep).unwrap().unwrap();
        assert_eq!(hit.project_id, "inner");
        assert_eq!(hit.path, base.join("a").join("b"));
        assert_eq!(
            nearest(&d, &base.join("a")).unwrap().unwrap().project_id,
            "outer"
        );
        assert!(nearest(&d, &base).unwrap().is_none());
        assert!(nearest(&d, &base.join("ab")).unwrap().is_none());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn symlinked_paths_resolve_to_the_same_link() {
        let base = scratch("symlink");
        let d = dirs(&base);
        let real = base.join("real");
        fs::create_dir_all(&real).unwrap();
        let via = base.join("via");
        std::os::unix::fs::symlink(&real, &via).unwrap();
        record(&d, &via, "p", "p", "https://proj.sh").unwrap();
        assert_eq!(nearest(&d, &real).unwrap().unwrap().path, real);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_corrupt_store_is_an_error_not_a_silent_reset() {
        let base = scratch("corrupt");
        let d = dirs(&base);
        config::write_private(&d.state, LINKS_FILE, b"{not json").unwrap();
        assert!(list(&d).is_err());
        assert!(record(&d, &base, "p", "p", "u").is_err());
        fs::remove_dir_all(&base).unwrap();
    }
}
