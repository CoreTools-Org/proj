// finds what can be run in a project from its files alone: cargo, package.json scripts, make targets, gradle, go and bazel

use super::{frust, history::task_key};
use crate::sys::proc::Group;
use crossbeam_channel::bounded;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

// the history key of the command, which also identifies the task in the view
pub type TaskId = String;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub id: TaskId,
    // the tool, plus the directory when it is not the project root: "pnpm · apps/web"
    pub group: String,
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
}

const UNITS_MAX: usize = 64;
const TARGETS_MAX: usize = 40;
const DISCOVER_MAX: usize = 200;
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(120);
const FILE_MAX: u64 = 2 << 20;
const OUTPUT_MAX: u64 = 8 << 20;

fn read_text(p: &Path) -> Option<String> {
    let mut s = String::new();
    fs::File::open(p)
        .ok()?
        .take(FILE_MAX)
        .read_to_string(&mut s)
        .ok()?;
    Some(s)
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn is_dir(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_dir())
}

// a label in forward slashes on every platform
fn rel(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(r) if !r.as_os_str().is_empty() => r
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        _ => String::new(),
    }
}

struct Maker<'a> {
    root: &'a Path,
    out: &'a mut Vec<Task>,
    // rust commands run through frust; the id stays the cargo one so the history survives the switch
    frust: bool,
}

impl Maker<'_> {
    fn add(&mut self, cwd: &Path, tool: &str, group_dir: &Path, name: &str, argv: Vec<String>) {
        let id = task_key(self.root, cwd, &argv);
        if self.out.iter().any(|t| t.id == id) {
            return;
        }
        let (tool, argv) = match self.frust.then(|| frust::equivalent(&argv)).flatten() {
            Some(f) => (frust::LABEL, f),
            None => (tool, argv),
        };
        let r = rel(self.root, group_dir);
        let group = if r.is_empty() {
            tool.to_owned()
        } else {
            format!("{tool} · {r}")
        };
        self.out.push(Task {
            id,
            group,
            name: name.to_owned(),
            argv,
            cwd: cwd.to_path_buf(),
        });
    }
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| (*s).to_owned()).collect()
}

// `dir/*` lists the sub-directories, a plain path is itself; other globs are not followed
fn expand(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let pat = pattern
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/');
    if pat.is_empty() || pat.starts_with('!') || pat.starts_with('/') || pat.contains("..") {
        return Vec::new();
    }
    let base = pat.strip_suffix("/**").or_else(|| pat.strip_suffix("/*"));
    match base {
        Some(b) if !b.contains('*') => {
            let mut dirs: Vec<PathBuf> = fs::read_dir(root.join(b))
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.path())
                        .filter(|p| is_dir(p))
                        .collect()
                })
                .unwrap_or_default();
            dirs.retain(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                !n.starts_with('.') && n != "node_modules" && n != "target"
            });
            dirs.sort();
            dirs
        }
        None if !pat.contains('*') => {
            let p = root.join(pat);
            if is_dir(&p) { vec![p] } else { Vec::new() }
        }
        _ => Vec::new(),
    }
}

// the `packages:` list of a pnpm-workspace.yaml
pub fn pnpm_packages(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for l in text.lines() {
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if !l.starts_with([' ', '\t', '-']) {
            inside = t.trim_end() == "packages:";
            continue;
        }
        if inside && let Some(item) = t.strip_prefix('-') {
            let item = item.trim().trim_matches(['\'', '"']);
            if !item.is_empty() {
                out.push(item.to_owned());
            }
        }
    }
    out
}

fn cargo_members(root: &Path, doc: &toml::Table) -> Vec<PathBuf> {
    let Some(members) = doc
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
    else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for pat in members.iter().filter_map(|m| m.as_str()) {
        for d in expand(root, pat) {
            if is_file(&d.join("Cargo.toml")) && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    dirs
}

fn node_members(root: &Path) -> Vec<PathBuf> {
    let mut patterns: Vec<String> = Vec::new();
    if let Some(t) = read_text(&root.join("pnpm-workspace.yaml")) {
        patterns.extend(pnpm_packages(&t));
    }
    if let Some(v) = read_text(&root.join("package.json"))
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
    {
        let ws = v.get("workspaces");
        let list = ws.and_then(|w| {
            w.as_array()
                .or_else(|| w.get("packages").and_then(|p| p.as_array()))
        });
        patterns.extend(
            list.into_iter()
                .flatten()
                .filter_map(|p| p.as_str().map(str::to_owned)),
        );
    }
    let mut dirs = Vec::new();
    for pat in &patterns {
        for d in expand(root, pat) {
            if is_file(&d.join("package.json")) && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    dirs
}

fn go_members(root: &Path) -> Vec<PathBuf> {
    let Some(text) = read_text(&root.join("go.work")) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut block = false;
    for l in text.lines() {
        let t = l.trim();
        let item = if block {
            if t == ")" {
                block = false;
                continue;
            }
            t
        } else if let Some(rest) = t.strip_prefix("use") {
            let rest = rest.trim();
            if rest == "(" {
                block = true;
                continue;
            }
            rest
        } else {
            continue;
        };
        let item = item.trim_matches('"');
        dirs.extend(expand(root, item));
    }
    dirs
}

// the project root first, then every workspace member directory, once each
fn units(root: &Path, cargo: Option<&toml::Table>) -> Vec<PathBuf> {
    let mut v = vec![root.to_path_buf()];
    let members = cargo.map(|c| cargo_members(root, c)).unwrap_or_default();
    for d in members
        .into_iter()
        .chain(node_members(root))
        .chain(go_members(root))
    {
        if !v.contains(&d) {
            v.push(d);
        }
    }
    v.truncate(UNITS_MAX);
    v
}

fn manager(root: &Path, unit: &Path) -> &'static str {
    for dir in [unit, root] {
        let has = |n: &str| is_file(&dir.join(n));
        if has("pnpm-lock.yaml") {
            return "pnpm";
        }
        if has("yarn.lock") {
            return "yarn";
        }
        if has("bun.lock") || has("bun.lockb") {
            return "bun";
        }
        if has("package-lock.json") {
            return "npm";
        }
    }
    "npm"
}

fn node_tasks(m: &mut Maker, unit: &Path) {
    let Some(v) = read_text(&unit.join("package.json"))
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
    else {
        return;
    };
    let pm = manager(m.root, unit);
    if unit == m.root {
        m.add(unit, pm, unit, "install", args(&[pm, "install"]));
    }
    if let Some(scripts) = v.get("scripts").and_then(|s| s.as_object()) {
        for name in scripts.keys().take(TARGETS_MAX) {
            m.add(unit, pm, unit, name, args(&[pm, "run", name.as_str()]));
        }
    }
}

// rule names of a makefile: plain targets only, never patterns, variables, special targets or file paths
pub fn make_targets(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in text.lines() {
        if l.starts_with([' ', '\t', '#', '.']) || l.is_empty() {
            continue;
        }
        let Some((names, after)) = l.split_once(':') else {
            continue;
        };
        if after.starts_with('=') || names.contains(['=', '$', '%', '(']) {
            continue;
        }
        for n in names.split_whitespace() {
            let ok = n
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
            if ok && !n.starts_with('.') && !out.iter().any(|o| o == n) {
                out.push(n.to_owned());
            }
        }
    }
    out.truncate(TARGETS_MAX);
    out
}

fn make_tasks(m: &mut Maker, unit: &Path) {
    for f in ["Makefile", "makefile", "GNUmakefile"] {
        if let Some(text) = read_text(&unit.join(f)) {
            for t in make_targets(&text) {
                m.add(unit, "make", unit, &t, args(&["make", t.as_str()]));
            }
            return;
        }
    }
}

// the wrapper gradle writes for this platform: a batch file on windows
const GRADLEW: &str = if cfg!(windows) {
    "gradlew.bat"
} else {
    "gradlew"
};

fn gradle_prog(unit: &Path) -> Option<String> {
    if is_file(&unit.join(GRADLEW)) {
        return Some(unit.join(GRADLEW).display().to_string());
    }
    [
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
    ]
    .iter()
    .any(|f| is_file(&unit.join(f)))
    .then(|| "gradle".to_owned())
}

fn gradle_tasks(m: &mut Maker, unit: &Path) {
    let Some(prog) = gradle_prog(unit) else {
        return;
    };
    for t in ["build", "test", "assemble"] {
        m.add(unit, "gradle", unit, t, vec![prog.clone(), t.to_owned()]);
    }
}

fn cargo_tasks(m: &mut Maker, doc: &toml::Table) {
    let root = m.root.to_path_buf();
    m.add(&root, "cargo", &root, "build", args(&["cargo", "build"]));
    m.add(&root, "cargo", &root, "test", args(&["cargo", "test"]));
    m.add(
        &root,
        "cargo",
        &root,
        "clippy",
        args(&["cargo", "clippy", "--all-targets"]),
    );
    for dir in cargo_members(&root, doc) {
        let name = read_text(&dir.join("Cargo.toml"))
            .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
            .and_then(|d| d.get("package")?.get("name")?.as_str().map(str::to_owned));
        let Some(name) = name else { continue };
        m.add(
            &root,
            "cargo",
            &dir,
            "build",
            args(&["cargo", "build", "-p", name.as_str()]),
        );
        m.add(
            &root,
            "cargo",
            &dir,
            "test",
            args(&["cargo", "test", "-p", name.as_str()]),
        );
    }
}

pub fn detect(root: &Path) -> Vec<Task> {
    detect_with(root, frust::wanted(root))
}

pub fn detect_with(root: &Path, frust: bool) -> Vec<Task> {
    let mut out = Vec::new();
    let cargo =
        read_text(&root.join("Cargo.toml")).and_then(|t| toml::from_str::<toml::Table>(&t).ok());
    let mut m = Maker {
        root,
        out: &mut out,
        frust,
    };
    if let Some(doc) = &cargo {
        cargo_tasks(&mut m, doc);
    }
    let all = units(root, cargo.as_ref());
    for unit in &all {
        node_tasks(&mut m, unit);
    }
    for unit in &all {
        make_tasks(&mut m, unit);
        if is_file(&unit.join("go.mod")) {
            m.add(unit, "go", unit, "build", args(&["go", "build", "./..."]));
            m.add(unit, "go", unit, "test", args(&["go", "test", "./..."]));
        }
        gradle_tasks(&mut m, unit);
    }
    if ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
        .iter()
        .any(|f| is_file(&root.join(f)))
    {
        m.add(
            root,
            "bazel",
            root,
            "build //...",
            args(&["bazel", "build", "//..."]),
        );
        m.add(
            root,
            "bazel",
            root,
            "test //...",
            args(&["bazel", "test", "//..."]),
        );
    }
    out
}

// runs a program with a time limit and returns what it printed on stdout
fn capture(argv: &[String], cwd: &Path) -> Option<String> {
    capture_within(argv, cwd, DISCOVER_TIMEOUT)
}

// in its own process group, so a timeout also ends whatever it started that still holds the pipe
fn capture_within(argv: &[String], cwd: &Path, limit: Duration) -> Option<String> {
    let mut cmd = Command::new(argv.first()?);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Group::isolate(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let group = match Group::adopt(&child, true) {
        Ok(g) => g,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };
    let mut pipe = child.stdout.take()?;
    let (tx, rx) = bounded::<String>(1);
    thread::Builder::new()
        .name("proj-run-discover-read".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = (&mut pipe).take(OUTPUT_MAX).read_to_end(&mut bytes);
            let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
        })
        .ok()?;
    match rx.recv_timeout(limit) {
        Ok(t) => {
            let _ = child.wait();
            Some(t)
        }
        Err(_) => {
            let _ = group.kill_group();
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

// `build - Assembles and tests this project.` lines of `gradlew tasks --all`
pub fn gradle_task_names(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in text.lines() {
        let Some((name, _)) = l.split_once(" - ") else {
            continue;
        };
        let ok = !name.is_empty()
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'));
        if ok && !out.iter().any(|o| o == name) {
            out.push(name.to_owned());
        }
    }
    out
}

// adds the gradle tasks and bazel targets that only the tools can list; existing tasks are kept
pub fn discover(root: &Path, all: &mut Vec<Task>) {
    let mut m = Maker {
        root,
        out: all,
        frust: false,
    };
    for unit in units(root, None) {
        let Some(prog) = gradle_prog(&unit) else {
            continue;
        };
        let listing = capture(
            &[
                prog.clone(),
                "tasks".into(),
                "--all".into(),
                "--console=plain".into(),
                "--quiet".into(),
            ],
            &unit,
        );
        for name in listing
            .iter()
            .flat_map(|t| gradle_task_names(t))
            .take(DISCOVER_MAX)
        {
            m.add(
                &unit,
                "gradle",
                &unit,
                &name,
                vec![prog.clone(), name.clone()],
            );
        }
    }
    if ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
        .iter()
        .any(|f| is_file(&root.join(f)))
    {
        let q = args(&[
            "bazel",
            "query",
            "//...",
            "--output=label",
            "--noshow_progress",
        ]);
        if let Some(text) = capture(&q, root) {
            for label in text
                .lines()
                .filter(|l| l.starts_with("//"))
                .take(DISCOVER_MAX)
            {
                m.add(root, "bazel", root, label, args(&["bazel", "build", label]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_that_times_out_kills_everything_it_started() {
        let d = std::env::temp_dir().join(format!("proj-capture-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let pidfile = d.join("pid");
        let script = format!("sleep 100 & echo $! > '{}'; wait", pidfile.display());
        let t0 = std::time::Instant::now();
        let got = capture_within(
            &args(&["sh", "-c", &script]),
            &d,
            Duration::from_millis(300),
        );
        assert!(got.is_none());
        assert!(t0.elapsed() < Duration::from_secs(10));
        let pid = fs::read_to_string(&pidfile).unwrap().trim().to_owned();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the background child outlived the timeout"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let _ = fs::remove_dir_all(&d);
        assert_eq!(
            capture_within(
                &args(&["sh", "-c", "echo hi"]),
                Path::new("/"),
                Duration::from_secs(5)
            )
            .as_deref(),
            Some("hi\n")
        );
    }

    // the machine's frust install must not change what these tests see
    fn detect(root: &Path) -> Vec<Task> {
        detect_with(root, false)
    }

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("proj-tasks-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, text) in files {
            let p = root.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        root
    }

    fn names(tasks: &[Task], group: &str) -> Vec<String> {
        tasks
            .iter()
            .filter(|t| t.group == group)
            .map(|t| t.name.clone())
            .collect()
    }

    #[test]
    fn an_empty_directory_has_no_tasks() {
        let root = tree("empty", &[("readme.txt", "x")]);
        assert!(detect(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cargo_gives_build_test_and_clippy() {
        let root = tree(
            "cargo",
            &[(
                "Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            )],
        );
        let t = detect(&root);
        assert_eq!(names(&t, "cargo"), vec!["build", "test", "clippy"]);
        assert_eq!(t[2].argv, args(&["cargo", "clippy", "--all-targets"]));
        assert_eq!(t[0].id, "cargo build");
        assert_eq!(t[0].cwd, root);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cargo_tasks_run_through_frust_when_it_is_wanted_and_say_so() {
        let root = tree(
            "frust",
            &[(
                "Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            )],
        );
        let t = detect_with(&root, true);
        assert_eq!(names(&t, "frust"), vec!["build", "test", "clippy"]);
        assert!(names(&t, "cargo").is_empty());
        assert_eq!(t[0].argv, args(&["fcargo", "build"]));
        assert_eq!(t[1].argv, args(&["fcargo", "test"]));
        assert_eq!(t[2].argv, args(&["fclippy", "--all-targets"]));
        assert_eq!(t[0].id, "cargo build");
        let plain = detect_with(&root, false);
        assert_eq!(names(&plain, "cargo"), vec!["build", "test", "clippy"]);
        assert_eq!(plain[0].argv, args(&["cargo", "build"]));
        assert_eq!(
            plain.iter().map(|x| &x.id).collect::<Vec<_>>(),
            t.iter().map(|x| &x.id).collect::<Vec<_>>()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn frust_member_tasks_keep_their_directory_in_the_group_and_other_tools_are_untouched() {
        let root = tree(
            "frustws",
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/a\"]\n"),
                (
                    "crates/a/Cargo.toml",
                    "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
                ),
                ("Makefile", "all:\n\t@true\n"),
            ],
        );
        let t = detect_with(&root, true);
        let a = t
            .iter()
            .find(|x| x.group == "frust · crates/a" && x.name == "test")
            .unwrap();
        assert_eq!(a.argv, args(&["fcargo", "test", "-p", "alpha"]));
        assert_eq!(names(&t, "make"), vec!["all"]);
        assert_eq!(
            t.iter().find(|x| x.group == "make").unwrap().argv,
            args(&["make", "all"])
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cargo_workspace_members_get_package_tasks() {
        let root = tree(
            "cargows",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\", \"tools/cli\"]\n",
                ),
                (
                    "crates/a/Cargo.toml",
                    "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
                ),
                (
                    "crates/b/Cargo.toml",
                    "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n",
                ),
                (
                    "tools/cli/Cargo.toml",
                    "[package]\nname = \"cli\"\nversion = \"0.1.0\"\n",
                ),
            ],
        );
        let t = detect(&root);
        assert!(
            t.iter().any(|x| x.group == "cargo · crates/a"
                && x.argv == args(&["cargo", "test", "-p", "alpha"]))
        );
        assert!(
            t.iter()
                .any(|x| x.group == "cargo · tools/cli" && x.name == "build")
        );
        assert!(
            t.iter()
                .filter(|x| x.group.starts_with("cargo · "))
                .all(|x| x.cwd == root)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn package_scripts_use_the_lockfile_manager_and_workspaces_are_followed() {
        let root = tree(
            "node",
            &[
                (
                    "package.json",
                    "{\"name\":\"r\",\"scripts\":{\"lint\":\"x\",\"build\":\"y\"}}",
                ),
                ("pnpm-lock.yaml", ""),
                (
                    "pnpm-workspace.yaml",
                    "packages:\n  - 'apps/*'\n  - \"!apps/skip\"\n",
                ),
                ("apps/web/package.json", "{\"scripts\":{\"dev\":\"vite\"}}"),
                ("apps/docs/readme.md", "no package here"),
            ],
        );
        let t = detect(&root);
        assert_eq!(names(&t, "pnpm"), vec!["install", "build", "lint"]);
        let dev = t.iter().find(|x| x.name == "dev").unwrap();
        assert_eq!(dev.group, "pnpm · apps/web");
        assert_eq!(dev.argv, args(&["pnpm", "run", "dev"]));
        assert_eq!(dev.cwd, root.join("apps/web"));
        assert_eq!(dev.id, "apps/web: pnpm run dev");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn package_json_workspaces_arrays_and_objects_both_work() {
        let root = tree(
            "npmws",
            &[
                (
                    "package.json",
                    "{\"workspaces\":{\"packages\":[\"packages/*\"]}}",
                ),
                ("packages/x/package.json", "{\"scripts\":{\"test\":\"t\"}}"),
            ],
        );
        let t = detect(&root);
        assert_eq!(names(&t, "npm · packages/x"), vec!["test"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn make_targets_skip_patterns_variables_and_special_targets() {
        let text = ".PHONY: all\nCC := gcc\nVERSION ?= 1\nall: build test\nbuild test:\n\t@echo hi\n%.o: %.c\n\t$(CC) $<\nbuild/out.bin: x\n  indented: no\n# comment: no\nrelease-notes:\nexport FOO := bar\n";
        assert_eq!(
            make_targets(text),
            ["all", "build", "test", "release-notes"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn makefiles_in_the_root_and_members_become_tasks() {
        let root = tree(
            "make",
            &[
                ("Makefile", "all:\n\t@true\n"),
                ("Cargo.toml", "[workspace]\nmembers = [\"sub\"]\n"),
                (
                    "sub/Cargo.toml",
                    "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n",
                ),
                ("sub/Makefile", "check:\n\t@true\n"),
            ],
        );
        let t = detect(&root);
        assert_eq!(names(&t, "make"), vec!["all"]);
        assert_eq!(names(&t, "make · sub"), vec!["check"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gradle_and_bazel_are_detected_from_their_files() {
        let root = tree(
            "others",
            &[
                ("go.mod", "module x\n"),
                (GRADLEW, "#!/bin/sh\n"),
                ("MODULE.bazel", "module(name = \"x\")\n"),
            ],
        );
        let t = detect(&root);
        assert_eq!(names(&t, "go"), vec!["build", "test"]);
        assert_eq!(names(&t, "gradle"), vec!["build", "test", "assemble"]);
        assert!(t.iter().find(|x| x.group == "gradle").unwrap().argv[0].ends_with(GRADLEW));
        assert_eq!(names(&t, "bazel"), vec!["build //...", "test //..."]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn go_work_members_are_units() {
        let root = tree(
            "gowork",
            &[
                (
                    "go.work",
                    "go 1.22\nuse (\n\t./svc\n\t./lib\n)\nuse ./tool\n",
                ),
                ("svc/go.mod", "module s\n"),
                ("tool/go.mod", "module t\n"),
            ],
        );
        let t = detect(&root);
        assert_eq!(names(&t, "go · svc"), vec!["build", "test"]);
        assert_eq!(names(&t, "go · tool"), vec!["build", "test"]);
        assert!(names(&t, "go · lib").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gradle_listing_names_are_extracted() {
        let text = "Build tasks\n-----------\nassemble - Assembles the outputs.\napp:build - Builds.\nclean - Deletes the build directory.\nnot a task line\n> Task noise\n";
        assert_eq!(
            gradle_task_names(text),
            vec!["assemble", "app:build", "clean"]
        );
    }

    #[test]
    fn pnpm_package_lists_parse_quotes_and_stop_at_the_next_key() {
        let text = "packages:\n  # apps\n  - 'apps/*'\n  - packages/**\ncatalog:\n  - nope\n";
        assert_eq!(pnpm_packages(text), vec!["apps/*", "packages/**"]);
    }

    #[test]
    fn unsafe_workspace_patterns_are_ignored() {
        let root = tree("unsafe", &[("a/x", "")]);
        assert!(expand(&root, "../*").is_empty());
        assert!(expand(&root, "/etc").is_empty());
        assert!(expand(&root, "**/x").is_empty());
        assert_eq!(expand(&root, "a"), vec![root.join("a")]);
        let _ = fs::remove_dir_all(&root);
    }
}
