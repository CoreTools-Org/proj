// the AI agent skill that ships inside the binary, and installing it for Claude Code and Codex

use crate::{
    config::{read_private, write_private},
    crypto::trust::hex,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
};

const SKILL: &str = include_str!("../skills/proj/SKILL.md");
const PROTOCOL: &str = include_str!("../skills/proj/references/line-protocol.md");
const REMOTE: &str = include_str!("../skills/proj/references/remote.md");
const MANIFEST: &str = ".proj-install.json";
const NOTICE_FILE: &str = "skills-notice";
const NOTICE_MAX: u64 = 64;
pub const REFRESH_HINT: &str =
    "the installed agent skill is from an older proj; run `proj skills install` to refresh it";

// relative path inside the skill directory, and its embedded content
pub const FILES: [(&str, &str); 3] = [
    ("SKILL.md", SKILL),
    ("references/line-protocol.md", PROTOCOL),
    ("references/remote.md", REMOTE),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Claude,
    Agents,
}

impl Tool {
    pub const ALL: [Tool; 2] = [Tool::Claude, Tool::Agents];

    pub fn label(self) -> &'static str {
        match self {
            Tool::Claude => "claude",
            Tool::Agents => "agents",
        }
    }
}

pub fn target(home: &Path, tool: Tool) -> PathBuf {
    match tool {
        Tool::Claude => home.join(".claude/skills/proj"),
        Tool::Agents => home.join(".agents/skills/proj"),
    }
}

fn agents_root(home: &Path) -> PathBuf {
    home.join(".agents/skills")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Missing,
    Current,
    // installed by proj, from an older release
    Outdated,
    // edited by hand
    Modified,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Missing => "not installed",
            State::Current => "installed",
            State::Outdated => "outdated",
            State::Modified => "modified by hand",
        }
    }
}

pub fn hash(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex(h.finalize().as_slice())
}

#[derive(Serialize, Deserialize, Default)]
struct Manifest {
    #[serde(default)]
    files: BTreeMap<String, String>,
}

fn read_manifest(dir: &Path) -> Manifest {
    fs::read(dir.join(MANIFEST))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_plain(path: &Path, data: &[u8]) -> io::Result<()> {
    let path = crate::sys::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(parent)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = parent.join(format!(".{name}.tmp"));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

// where a skill directory really lives, and which target links point at it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dest {
    pub labels: Vec<&'static str>,
    pub dir: PathBuf,
    pub links: Vec<PathBuf>,
}

fn clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

// a symlink target, made absolute without touching the filesystem
fn link_dest(link: &Path) -> Option<PathBuf> {
    let to = fs::read_link(link).ok()?;
    Some(clean(&if to.is_absolute() {
        to
    } else {
        link.parent()?.join(to)
    }))
}

// a Claude link into ~/.agents/skills is kept, and the one real directory is written once
pub fn plan(home: &Path, tools: &[Tool]) -> Vec<Dest> {
    let mut out: Vec<Dest> = Vec::new();
    for &t in tools {
        let at = target(home, t);
        let (dir, link) = match link_dest(&at) {
            Some(real) if real.starts_with(agents_root(home)) => (real, Some(at)),
            _ => (at, None),
        };
        match out.iter_mut().find(|d| d.dir == dir) {
            Some(d) => {
                d.labels.push(t.label());
                d.links.extend(link);
            }
            None => out.push(Dest {
                labels: vec![t.label()],
                dir,
                links: link.into_iter().collect(),
            }),
        }
    }
    out
}

// the tools to act on: the flags, or with none the agents whose home directory exists
pub fn select(home: &Path, claude: bool, codex: bool, all: bool, detect: bool) -> Vec<Tool> {
    if all {
        return Tool::ALL.to_vec();
    }
    if claude || codex {
        let mut v = Vec::new();
        if claude {
            v.push(Tool::Claude);
        }
        if codex {
            v.push(Tool::Agents);
        }
        return v;
    }
    if !detect {
        return Tool::ALL.to_vec();
    }
    let mut v = Vec::new();
    if home.join(".claude").is_dir() {
        v.push(Tool::Claude);
    }
    if home.join(".agents").is_dir() || home.join(".codex").is_dir() {
        v.push(Tool::Agents);
    }
    v
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub written: Vec<String>,
    pub current: Vec<String>,
    // files edited by hand, left alone without --force
    pub kept: Vec<String>,
}

// never overwrites a file that differs from both the new text and what proj last installed, unless forced
pub fn install_into(dir: &Path, force: bool) -> io::Result<Report> {
    let old = read_manifest(dir);
    let mut manifest = Manifest::default();
    let mut rep = Report::default();
    for (name, text) in FILES {
        let path = dir.join(name);
        let new = hash(text.as_bytes());
        let write = match fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err(e),
            Ok(bytes) => {
                let cur = hash(&bytes);
                if cur == new {
                    rep.current.push(name.to_owned());
                    manifest.files.insert(name.to_owned(), new.clone());
                    continue;
                }
                if force || old.files.get(name) == Some(&cur) {
                    true
                } else {
                    rep.kept.push(name.to_owned());
                    if let Some(h) = old.files.get(name) {
                        manifest.files.insert(name.to_owned(), h.clone());
                    }
                    continue;
                }
            }
        };
        if write {
            write_plain(&path, text.as_bytes())?;
            manifest.files.insert(name.to_owned(), new);
            rep.written.push(name.to_owned());
        }
    }
    let json = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    write_plain(&dir.join(MANIFEST), &json)?;
    Ok(rep)
}

// removes what proj installed; hand-edited files stay unless forced
pub fn uninstall_from(dir: &Path, force: bool) -> io::Result<Report> {
    let old = read_manifest(dir);
    let mut rep = Report::default();
    for (name, text) in FILES {
        let path = dir.join(name);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let cur = hash(&bytes);
        if force || cur == hash(text.as_bytes()) || old.files.get(name) == Some(&cur) {
            fs::remove_file(&path)?;
            rep.written.push(name.to_owned());
        } else {
            rep.kept.push(name.to_owned());
        }
    }
    if rep.kept.is_empty() {
        let _ = fs::remove_file(dir.join(MANIFEST));
        let _ = fs::remove_dir(dir.join("references"));
        let _ = fs::remove_dir(dir);
    }
    Ok(rep)
}

pub fn state_of(dir: &Path) -> State {
    let old = read_manifest(dir);
    let (mut present, mut missing, mut outdated, mut modified) = (0, 0, 0, 0);
    for (name, text) in FILES {
        match fs::read(dir.join(name)) {
            Err(_) => missing += 1,
            Ok(bytes) => {
                present += 1;
                let cur = hash(&bytes);
                if cur == hash(text.as_bytes()) {
                    continue;
                }
                if old.files.get(name) == Some(&cur) {
                    outdated += 1;
                } else {
                    modified += 1;
                }
            }
        }
    }
    match (present, missing, outdated, modified) {
        (0, _, _, _) => State::Missing,
        (_, _, _, m) if m > 0 => State::Modified,
        (_, 0, 0, 0) => State::Current,
        _ => State::Outdated,
    }
}

#[derive(Debug)]
pub struct Status {
    pub label: &'static str,
    pub path: PathBuf,
    pub state: State,
    // set when `path` is a link into the shared agents directory
    pub via: Option<PathBuf>,
}

pub fn status(home: &Path) -> Vec<Status> {
    Tool::ALL
        .iter()
        .map(|&t| {
            let path = target(home, t);
            let dest = plan(home, &[t]).remove(0);
            let via = (!dest.links.is_empty()).then(|| dest.dir.clone());
            Status {
                label: t.label(),
                path,
                state: state_of(&dest.dir),
                via,
            }
        })
        .collect()
}

pub fn any_outdated(home: &Path) -> bool {
    status(home).iter().any(|s| s.state == State::Outdated)
}

// the refresh hint, once per release: a release that ships a changed skill leaves the installed copy behind,
// and the first run of the new binary is the first that can tell
pub fn refresh_notice(home: &Path, state: &Path, version: &str) -> Option<&'static str> {
    let shown = read_private(&state.join(NOTICE_FILE), NOTICE_MAX).ok();
    if shown.as_deref() == Some(version.as_bytes()) || !any_outdated(home) {
        return None;
    }
    let _ = write_private(state, NOTICE_FILE, version.as_bytes());
    Some(REFRESH_HINT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::trust;
    use std::env;

    fn home(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let p = env::temp_dir().join(format!("proj-skills-{tag}-{}", trust::hex(&r)));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn the_embedded_skill_has_frontmatter_naming_proj() {
        assert!(SKILL.starts_with("---\nname: proj\ndescription: "));
        let end = SKILL[4..].find("\n---\n").expect("frontmatter closes");
        assert!(SKILL[4..4 + end].lines().count() == 2);
        assert!(
            SKILL.contains("--no-tui")
                && SKILL.contains("proj doctor")
                && SKILL.contains("proj run")
        );
        assert!(PROTOCOL.contains("gitclaim"));
    }

    #[test]
    fn install_writes_every_file_and_a_second_run_changes_nothing() {
        let h = home("fresh");
        let dir = target(&h, Tool::Claude);
        let r = install_into(&dir, false).unwrap();
        assert_eq!(r.written.len(), FILES.len());
        assert_eq!(fs::read_to_string(dir.join("SKILL.md")).unwrap(), SKILL);
        assert_eq!(state_of(&dir), State::Current);
        let r = install_into(&dir, false).unwrap();
        assert!(r.written.is_empty() && r.kept.is_empty());
        assert_eq!(r.current.len(), FILES.len());
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn a_file_edited_by_hand_is_kept_without_force_and_replaced_with_it() {
        let h = home("modified");
        let dir = target(&h, Tool::Agents);
        install_into(&dir, false).unwrap();
        fs::write(dir.join("SKILL.md"), "my own notes").unwrap();
        assert_eq!(state_of(&dir), State::Modified);
        let r = install_into(&dir, false).unwrap();
        assert_eq!(r.kept, vec!["SKILL.md".to_owned()]);
        assert_eq!(
            fs::read_to_string(dir.join("SKILL.md")).unwrap(),
            "my own notes"
        );
        let r = install_into(&dir, true).unwrap();
        assert!(r.written.contains(&"SKILL.md".to_owned()));
        assert_eq!(fs::read_to_string(dir.join("SKILL.md")).unwrap(), SKILL);
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn an_unknown_existing_file_is_never_overwritten_without_force() {
        let h = home("foreign");
        let dir = target(&h, Tool::Claude);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "someone else's skill").unwrap();
        let r = install_into(&dir, false).unwrap();
        assert_eq!(r.kept, vec!["SKILL.md".to_owned()]);
        assert_eq!(
            fs::read_to_string(dir.join("SKILL.md")).unwrap(),
            "someone else's skill"
        );
        assert_eq!(state_of(&dir), State::Modified);
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn a_file_proj_installed_earlier_is_upgraded_in_place() {
        let h = home("upgrade");
        let dir = target(&h, Tool::Claude);
        install_into(&dir, false).unwrap();
        let old = "an older release of the skill";
        fs::write(dir.join("SKILL.md"), old).unwrap();
        let mut m = read_manifest(&dir);
        m.files.insert("SKILL.md".into(), hash(old.as_bytes()));
        fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(state_of(&dir), State::Outdated);
        let r = install_into(&dir, false).unwrap();
        assert_eq!(r.written, vec!["SKILL.md".to_owned()]);
        assert_eq!(state_of(&dir), State::Current);
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn uninstall_removes_ours_keeps_edits_and_tidies_up() {
        let h = home("uninstall");
        let dir = target(&h, Tool::Claude);
        install_into(&dir, false).unwrap();
        fs::write(dir.join("references/line-protocol.md"), "edited").unwrap();
        let r = uninstall_from(&dir, false).unwrap();
        assert_eq!(
            r.written,
            vec!["SKILL.md".to_owned(), "references/remote.md".to_owned()]
        );
        assert_eq!(r.kept, vec!["references/line-protocol.md".to_owned()]);
        assert!(dir.join("references/line-protocol.md").exists());
        let r = uninstall_from(&dir, true).unwrap();
        assert_eq!(r.kept.len(), 0);
        assert!(!dir.exists());
        assert_eq!(state_of(&dir), State::Missing);
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn a_claude_link_into_the_agents_directory_is_kept_and_installed_once() {
        let h = home("link");
        fs::create_dir_all(h.join(".claude/skills")).unwrap();
        fs::create_dir_all(h.join(".agents/skills")).unwrap();
        let agents = target(&h, Tool::Agents);
        let claude = target(&h, Tool::Claude);
        crate::sys::symlink("../../.agents/skills/proj", &claude).unwrap();
        let p = plan(&h, &Tool::ALL);
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0].dir, agents);
        assert_eq!(p[0].labels, vec!["claude", "agents"]);
        assert_eq!(p[0].links, vec![claude.clone()]);
        install_into(&p[0].dir, false).unwrap();
        assert!(
            fs::symlink_metadata(&claude)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(claude.join("SKILL.md")).unwrap(), SKILL);
        let st = status(&h);
        assert!(st.iter().all(|s| s.state == State::Current));
        assert_eq!(st[0].via.as_deref(), Some(agents.as_path()));
        assert!(st[1].via.is_none());
        let only_claude = plan(&h, &[Tool::Claude]);
        assert_eq!(only_claude[0].dir, agents);
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn a_link_to_somewhere_else_is_written_through() {
        let h = home("elsewhere");
        fs::create_dir_all(h.join(".claude/skills")).unwrap();
        let other = h.join("dotfiles/proj-skill");
        fs::create_dir_all(&other).unwrap();
        crate::sys::symlink(&other, target(&h, Tool::Claude)).unwrap();
        let p = plan(&h, &[Tool::Claude]);
        assert_eq!(p[0].dir, target(&h, Tool::Claude));
        assert!(p[0].links.is_empty());
        install_into(&p[0].dir, false).unwrap();
        assert!(other.join("SKILL.md").exists());
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn targets_are_selected_by_flag_or_by_what_is_installed() {
        let h = home("select");
        assert!(select(&h, false, false, false, true).is_empty());
        assert_eq!(select(&h, false, false, false, false), Tool::ALL.to_vec());
        assert_eq!(select(&h, true, false, false, true), vec![Tool::Claude]);
        assert_eq!(select(&h, false, true, false, true), vec![Tool::Agents]);
        assert_eq!(select(&h, false, false, true, true), Tool::ALL.to_vec());
        fs::create_dir_all(h.join(".codex")).unwrap();
        assert_eq!(select(&h, false, false, false, true), vec![Tool::Agents]);
        fs::create_dir_all(h.join(".claude")).unwrap();
        assert_eq!(select(&h, false, false, false, true), Tool::ALL.to_vec());
        fs::remove_dir_all(&h).unwrap();
    }

    #[test]
    fn an_outdated_skill_is_announced_once_per_release() {
        let h = home("notice");
        let state = h.join("state");
        crate::config::ensure_private_dir(&state).unwrap();
        let dir = target(&h, Tool::Claude);
        assert_eq!(refresh_notice(&h, &state, "0.4.0"), None);
        install_into(&dir, false).unwrap();
        assert_eq!(refresh_notice(&h, &state, "0.4.0"), None);
        let old = "an older release of the skill";
        fs::write(dir.join("SKILL.md"), old).unwrap();
        let mut m = read_manifest(&dir);
        m.files.insert("SKILL.md".into(), hash(old.as_bytes()));
        fs::write(dir.join(MANIFEST), serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(any_outdated(&h));
        assert_eq!(refresh_notice(&h, &state, "0.4.0"), Some(REFRESH_HINT));
        assert_eq!(refresh_notice(&h, &state, "0.4.0"), None);
        assert_eq!(refresh_notice(&h, &state, "0.5.0"), Some(REFRESH_HINT));
        install_into(&dir, false).unwrap();
        assert!(!any_outdated(&h));
        assert_eq!(refresh_notice(&h, &state, "0.6.0"), None);
        fs::remove_dir_all(&h).unwrap();
    }
}
