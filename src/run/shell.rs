// no rc file is ever written; the generated files live in the state dir for the session

use super::{
    frust,
    inline::{cache_setup, passthrough},
};
use crate::{
    cloud::buildcache::{Shell, quote},
    config::{self, Dirs},
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

pub const SHELL_ENV: &str = "PROJ_SHELL";
pub const ROOT_ENV: &str = "PROJ_ROOT";
pub const WRAP_ENV: &str = "PROJ_WRAP";
const ZDOTDIR_ORIG_ENV: &str = "PROJ_ZDOTDIR_ORIG";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Zsh,
    Bash,
    Fish,
    // sh and dash get the environment only
    Posix,
}

pub fn flavor_of(argv: &[String]) -> Option<Flavor> {
    let name = Path::new(argv.first()?).file_name()?.to_str()?;
    Some(match name {
        "zsh" => Flavor::Zsh,
        "bash" => Flavor::Bash,
        "fish" => Flavor::Fish,
        "sh" | "dash" => Flavor::Posix,
        _ => return None,
    })
}

// only a plain interactive start gets hooks; `-c`, scripts and other flags run with the environment alone
fn interactive(f: Flavor, args: &[String]) -> bool {
    let ok: &[&str] = match f {
        Flavor::Zsh => &["-i", "-l"],
        Flavor::Fish => &["-i", "-l", "--interactive", "--login"],
        Flavor::Bash => &["-i"],
        Flavor::Posix => return false,
    };
    args.iter().all(|a| ok.contains(&a.as_str()))
}

// which of a tool's invocations go through `proj run`; the rest run the real tool untouched
struct Gate {
    // when set, only these first arguments are wrapped
    only: &'static [&'static str],
    // when set, these first arguments are not wrapped
    not: &'static [&'static str],
    // with `only` holding "run": the script names that stay unwrapped (servers and watchers)
    run_not: &'static [&'static str],
    // wrapped only when this argument is present anywhere
    arg: Option<&'static str>,
}

const ANY: Gate = Gate {
    only: &[],
    not: &[],
    run_not: &[],
    arg: None,
};

struct Tool {
    name: &'static str,
    gate: Gate,
}

const SERVERS: &[&str] = &["dev", "start", "serve", "watch", "preview"];
const NODE: &[&str] = &[
    "install",
    "i",
    "ci",
    "add",
    "remove",
    "test",
    "build",
    "lint",
    "typecheck",
    "run",
];

const fn node(name: &'static str) -> Tool {
    Tool {
        name,
        gate: Gate {
            only: NODE,
            not: &[],
            run_not: SERVERS,
            arg: None,
        },
    }
}

const fn any(name: &'static str) -> Tool {
    Tool { name, gate: ANY }
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "cargo",
        gate: Gate {
            only: &[],
            not: &[
                "run", "login", "logout", "publish", "owner", "yank", "new", "init",
            ],
            run_not: &[],
            arg: None,
        },
    },
    any("rustc"),
    any("rustfmt"),
    any("rustdoc"),
    node("npm"),
    node("pnpm"),
    node("yarn"),
    node("bun"),
    Tool {
        name: "go",
        gate: Gate {
            only: &["build", "test", "vet", "install", "generate", "get"],
            not: &[],
            run_not: &[],
            arg: None,
        },
    },
    any("make"),
    any("gmake"),
    any("gradle"),
    any("gradlew"),
    any("mvn"),
    Tool {
        name: "bazel",
        gate: Gate {
            only: &[],
            not: &["run"],
            run_not: &[],
            arg: None,
        },
    },
    Tool {
        name: "bazelisk",
        gate: Gate {
            only: &[],
            not: &["run"],
            run_not: &[],
            arg: None,
        },
    },
    any("tsc"),
    any("jest"),
    Tool {
        name: "vitest",
        gate: Gate {
            only: &["run", "bench"],
            not: &[],
            run_not: &[],
            arg: None,
        },
    },
    any("pytest"),
    any("ninja"),
    Tool {
        name: "cmake",
        gate: Gate {
            only: &[],
            not: &[],
            run_not: &[],
            arg: Some("--build"),
        },
    },
];

const POSIX_PRELUDE: &str =
    "# proj session hooks: generated for this session and removed when the shell exits
case $- in *i*) ;; *) return 0;; esac
[ -n \"${__proj_hooks-}\" ] && return 0
__proj_hooks=1

__proj_wrap() {
  local tool=$1
  shift
  if [ \"${PROJ_WRAP-}\" = 0 ] || [ ! -t 0 ] || [ ! -t 1 ] || [ ! -t 2 ]; then
    command \"$tool\" \"$@\"
    return
  fi
  PROJ_WRAP=0 command {exe} run -- \"$tool\" \"$@\"
}
";

const FISH_PRELUDE: &str =
    "# proj session hooks: generated for this session and removed when the shell exits
status is-interactive; or return 0
set -q __proj_hooks; and return 0
set -g __proj_hooks 1

function __proj_wrap
    set -l tool $argv[1]
    set -e argv[1]
    if test \"$PROJ_WRAP\" = 0; or not isatty stdin; or not isatty stdout; or not isatty stderr
        command $tool $argv
        return $status
    end
    env PROJ_WRAP=0 {exe} run -- $tool $argv
end
";

fn posix_fn(t: &Tool) -> String {
    let g = &t.gate;
    let mut s = String::from("\nfunction {n} {\n");
    if let Some(flag) = g.arg {
        s.push_str(&format!(
            "  local a\n  for a in \"$@\"; do\n    if [ \"$a\" = {flag} ]; then\n      __proj_wrap {{n}} \"$@\"\n      return\n    fi\n  done\n  command {{n}} \"$@\"\n"
        ));
    } else if !g.only.is_empty() {
        s.push_str("  case \"${1-}\" in\n");
        let split_run = !g.run_not.is_empty();
        if split_run {
            s.push_str(&format!(
                "    run)\n      case \"${{2-}}\" in\n        {}) command {{n}} \"$@\"; return;;\n      esac\n      __proj_wrap {{n}} \"$@\";;\n",
                g.run_not.join("|")
            ));
        }
        let rest: Vec<&str> = g
            .only
            .iter()
            .copied()
            .filter(|a| !(split_run && *a == "run"))
            .collect();
        if !rest.is_empty() {
            s.push_str(&format!(
                "    {}) __proj_wrap {{n}} \"$@\";;\n",
                rest.join("|")
            ));
        }
        s.push_str("    *) command {n} \"$@\";;\n  esac\n");
    } else if !g.not.is_empty() {
        s.push_str(&format!("  case \"${{1-}}\" in\n    {}) command {{n}} \"$@\"; return;;\n  esac\n  __proj_wrap {{n}} \"$@\"\n", g.not.join("|")));
    } else {
        s.push_str("  __proj_wrap {n} \"$@\"\n");
    }
    s.push_str("}\n");
    s.replace("{n}", t.name)
}

fn fish_fn(t: &Tool) -> String {
    let g = &t.gate;
    let mut s = String::from("\nfunction {n} --wraps {n}\n");
    if let Some(flag) = g.arg {
        s.push_str(&format!(
            "    if contains -- {flag} $argv\n        __proj_wrap {{n}} $argv\n    else\n        command {{n}} $argv\n    end\n"
        ));
    } else if !g.only.is_empty() {
        s.push_str("    switch \"$argv[1]\"\n");
        let split_run = !g.run_not.is_empty();
        if split_run {
            s.push_str(&format!(
                "        case run\n            switch \"$argv[2]\"\n                case {}\n                    command {{n}} $argv\n                case '*'\n                    __proj_wrap {{n}} $argv\n            end\n",
                g.run_not.join(" ")
            ));
        }
        let rest: Vec<&str> = g
            .only
            .iter()
            .copied()
            .filter(|a| !(split_run && *a == "run"))
            .collect();
        if !rest.is_empty() {
            s.push_str(&format!(
                "        case {}\n            __proj_wrap {{n}} $argv\n",
                rest.join(" ")
            ));
        }
        s.push_str("        case '*'\n            command {n} $argv\n    end\n");
    } else if !g.not.is_empty() {
        s.push_str(&format!(
            "    switch \"$argv[1]\"\n        case {}\n            command {{n}} $argv\n            return $status\n    end\n    __proj_wrap {{n}} $argv\n",
            g.not.join(" ")
        ));
    } else {
        s.push_str("    __proj_wrap {n} $argv\n");
    }
    s.push_str("end\n");
    s.replace("{n}", t.name)
}

fn render_hooks(flavor: Flavor, exe: &Path, tools: &[&Tool]) -> String {
    let fish = flavor == Flavor::Fish;
    let q = quote(
        if fish { Shell::Fish } else { Shell::Bash },
        &exe.display().to_string(),
    );
    let mut out = if fish { FISH_PRELUDE } else { POSIX_PRELUDE }.replace("{exe}", &q);
    for t in tools {
        out.push_str(&if fish { fish_fn(t) } else { posix_fn(t) });
    }
    out
}

// the hooks for the tools that are installed
pub fn hooks(flavor: Flavor, exe: &Path, have: &dyn Fn(&str) -> bool) -> String {
    let tools: Vec<&Tool> = TOOLS.iter().filter(|t| have(t.name)).collect();
    render_hooks(flavor, exe, &tools)
}

fn zsh_files(dir: &Path) -> Vec<(&'static str, String)> {
    let d = quote(Shell::Zsh, &dir.display().to_string());
    let hooks = quote(Shell::Zsh, &dir.join("hooks.zsh").display().to_string());
    let real = |file: &str| {
        format!(
            "ZDOTDIR=$__proj_zd\nif [[ -f $__proj_zd/{file} ]]; then source $__proj_zd/{file}; fi\nZDOTDIR={d}\n"
        )
    };
    vec![
        (
            ".zshenv",
            format!(
                "# proj session: your own zsh files first, then the proj hooks\ntypeset -g __proj_zd=${{{ORIG}:-$HOME}}\n{}__proj_zd=${{ZDOTDIR:-$HOME}}\nZDOTDIR={d}\n",
                "ZDOTDIR=$__proj_zd\nif [[ -f $__proj_zd/.zshenv ]]; then source $__proj_zd/.zshenv; fi\n",
                ORIG = ZDOTDIR_ORIG_ENV
            ),
        ),
        (".zprofile", real(".zprofile")),
        (
            ".zshrc",
            format!(
                "{}source {hooks}\nif [[ -n ${ORIG} || $__proj_zd != $HOME ]]; then ZDOTDIR=$__proj_zd; else unset ZDOTDIR; fi\nunset {ORIG}\n",
                real(".zshrc"),
                ORIG = ZDOTDIR_ORIG_ENV
            ),
        ),
    ]
}

// --rcfile only replaces ~/.bashrc; bash reads /etc/bash.bashrc itself iff built with SYS_BASHRC, so sourcing it here would double or misfire
fn bash_rc(dir: &Path) -> String {
    let hooks = quote(Shell::Bash, &dir.join("hooks.bash").display().to_string());
    format!(
        "# proj session: your own bash startup files first, then the proj hooks\nif [ -f \"$HOME/.bashrc\" ]; then . \"$HOME/.bashrc\"; fi\n. {hooks}\n"
    )
}

pub struct Plan {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    // file names inside the session dir and their text
    pub files: Vec<(&'static str, String)>,
}

// without `session`, or for anything but a plain interactive start, the shell runs as given with only the session env
pub fn plan(
    argv: &[String],
    session: Option<(&Path, &Path)>,
    root: &Path,
    zdotdir: Option<&str>,
    have: &dyn Fn(&str) -> bool,
) -> Plan {
    let mut env = vec![
        (SHELL_ENV.to_owned(), "1".to_owned()),
        (ROOT_ENV.to_owned(), root.display().to_string()),
    ];
    let plain = Plan {
        argv: argv.to_vec(),
        env: Vec::new(),
        files: Vec::new(),
    };
    let (Some(flavor), Some((dir, exe))) = (flavor_of(argv), session) else {
        return Plan { env, ..plain };
    };
    let (prog, args) = (&argv[0], &argv[1..]);
    if !interactive(flavor, args) {
        return Plan { env, ..plain };
    }
    let mut files = Vec::new();
    let mut out = vec![prog.clone()];
    match flavor {
        Flavor::Zsh => {
            files = zsh_files(dir);
            files.push(("hooks.zsh", hooks(flavor, exe, have)));
            env.push(("ZDOTDIR".into(), dir.display().to_string()));
            env.push((ZDOTDIR_ORIG_ENV.into(), zdotdir.unwrap_or("").to_owned()));
        }
        Flavor::Bash => {
            files.push(("bashrc", bash_rc(dir)));
            files.push(("hooks.bash", hooks(flavor, exe, have)));
            out.extend([
                "--rcfile".to_owned(),
                dir.join("bashrc").display().to_string(),
            ]);
        }
        Flavor::Fish => {
            files.push(("hooks.fish", hooks(flavor, exe, have)));
            let hooks_path = quote(Shell::Fish, &dir.join("hooks.fish").display().to_string());
            out.extend(["-C".to_owned(), format!("source {hooks_path}")]);
        }
        Flavor::Posix => unreachable!("posix shells never take the hook path"),
    }
    out.extend(args.iter().cloned());
    Plan {
        argv: out,
        env,
        files,
    }
}

// the generated files of one session; removed when the session ends
struct Session {
    dir: PathBuf,
}

static SEQ: AtomicU64 = AtomicU64::new(0);
// younger entries may belong to a session that is still being set up
const STALE_AFTER: Duration = Duration::from_secs(5);

// only a missing process counts as dead; a pid owned by someone else is still alive
fn pid_alive(pid: u32) -> bool {
    crate::sys::proc::Group::from_pid(pid, false).is_none_or(|g| g.alive())
}

// removes session dirs `<pid>-<n>` left by shells that were killed; never this process's own
fn sweep_stale(root: &Path, me: u32, min_age: Duration, alive: &dyn Fn(u32) -> bool) {
    let Ok(rd) = fs::read_dir(root) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.split_once('-'))
            .filter(|(_, seq)| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|(p, _)| p.parse::<u32>().ok())
        else {
            continue;
        };
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|a| a >= min_age);
        if pid != me && old && !alive(pid) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

impl Session {
    fn create(dirs: &Dirs) -> io::Result<Session> {
        let me = std::process::id();
        sweep_stale(&dirs.state.join("shell"), me, STALE_AFTER, &pid_alive);
        let name = format!("{me}-{}", SEQ.fetch_add(1, Ordering::Relaxed));
        let dir = dirs.state.join("shell").join(name);
        config::ensure_private_dir(&dir)?;
        Ok(Session { dir })
    }

    fn write(&self, files: &[(&'static str, String)]) -> io::Result<()> {
        for (name, text) in files {
            config::write_private(&self.dir, name, text.as_bytes())?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// runs the shell and returns its exit code unchanged
pub fn run(argv: Vec<String>) -> u8 {
    if argv.is_empty() {
        eprintln!("proj: run needs a command");
        return 2;
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cache = cache_setup(&cwd, true);
    for n in &cache.notices {
        eprintln!("proj: {n}");
    }
    let cache_env = cache.wiring.map(|w| w.env).unwrap_or_default();
    let path = env::var_os("PATH").unwrap_or_default();
    let have = |name: &str| frust::find_in(name, &path).is_some();
    let zdotdir = env::var("ZDOTDIR").ok();
    let exe = env::current_exe().ok();
    let session = Dirs::discover().ok().and_then(|d| Session::create(&d).ok());
    let mut p = match (&session, &exe) {
        (Some(s), Some(e)) => plan(
            &argv,
            Some((s.dir.as_path(), e.as_path())),
            &cwd,
            zdotdir.as_deref(),
            &have,
        ),
        _ => plan(&argv, None, &cwd, zdotdir.as_deref(), &have),
    };
    if let Some(s) = &session
        && let Err(e) = s.write(&p.files)
    {
        eprintln!("proj: cannot set up the shell hooks: {e}");
        p = plan(&argv, None, &cwd, zdotdir.as_deref(), &have);
    }
    let mut vars = cache_env;
    vars.extend(p.env);
    passthrough(&p.argv, &vars)
}

// `proj shell`: the login shell with the same session
pub fn main() -> u8 {
    let sh = env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_shell);
    run(vec![sh])
}

#[cfg(unix)]
fn default_shell() -> String {
    "/bin/sh".into()
}

// without SHELL (set by git bash), the newest powershell present, then the command interpreter
#[cfg(windows)]
fn default_shell() -> String {
    let path = env::var_os("PATH").unwrap_or_default();
    ["pwsh", "powershell"]
        .iter()
        .find_map(|n| env::split_paths(&path).find_map(|d| crate::sys::paths::executable_in(&d, n)))
        .map(|p| p.display().to_string())
        .or_else(|| env::var("ComSpec").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "cmd.exe".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::process::{Command, Stdio};

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("proj-shell-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn all(_: &str) -> bool {
        true
    }

    fn cargo_gate() -> Tool {
        Tool {
            name: "cargo",
            gate: Gate {
                only: &[],
                not: &["run", "login"],
                run_not: &[],
                arg: None,
            },
        }
    }

    fn go_gate() -> Tool {
        Tool {
            name: "go",
            gate: Gate {
                only: &["build", "test"],
                not: &[],
                run_not: &[],
                arg: None,
            },
        }
    }

    #[test]
    fn shells_are_recognised_by_their_program_name() {
        assert_eq!(flavor_of(&v(&["zsh"])), Some(Flavor::Zsh));
        assert_eq!(flavor_of(&v(&["/bin/bash", "-i"])), Some(Flavor::Bash));
        assert_eq!(
            flavor_of(&v(&["/opt/homebrew/bin/fish"])),
            Some(Flavor::Fish)
        );
        assert_eq!(flavor_of(&v(&["dash"])), Some(Flavor::Posix));
        assert_eq!(flavor_of(&v(&["sh"])), Some(Flavor::Posix));
        assert_eq!(flavor_of(&v(&["cargo"])), None);
        assert_eq!(flavor_of(&v(&["nu"])), None);
        assert_eq!(flavor_of(&[]), None);
    }

    #[test]
    fn only_a_plain_interactive_start_gets_hooks() {
        assert!(interactive(Flavor::Zsh, &[]));
        assert!(interactive(Flavor::Zsh, &v(&["-l"])));
        assert!(interactive(Flavor::Bash, &v(&["-i"])));
        assert!(interactive(Flavor::Fish, &v(&["--login"])));
        assert!(!interactive(Flavor::Zsh, &v(&["-c", "cargo build"])));
        assert!(!interactive(Flavor::Zsh, &v(&["script.zsh"])));
        assert!(!interactive(Flavor::Bash, &v(&["-l"])));
        assert!(!interactive(Flavor::Bash, &v(&["--norc"])));
        assert!(!interactive(Flavor::Posix, &[]));
    }

    #[test]
    fn the_bash_and_zsh_hooks_match_the_golden_text() {
        let exe = Path::new("/bin/proj");
        let (c, g) = (cargo_gate(), go_gate());
        let text = render_hooks(Flavor::Bash, exe, &[&c, &g]);
        let golden =
            "# proj session hooks: generated for this session and removed when the shell exits
case $- in *i*) ;; *) return 0;; esac
[ -n \"${__proj_hooks-}\" ] && return 0
__proj_hooks=1

__proj_wrap() {
  local tool=$1
  shift
  if [ \"${PROJ_WRAP-}\" = 0 ] || [ ! -t 0 ] || [ ! -t 1 ] || [ ! -t 2 ]; then
    command \"$tool\" \"$@\"
    return
  fi
  PROJ_WRAP=0 command '/bin/proj' run -- \"$tool\" \"$@\"
}

function cargo {
  case \"${1-}\" in
    run|login) command cargo \"$@\"; return;;
  esac
  __proj_wrap cargo \"$@\"
}

function go {
  case \"${1-}\" in
    build|test) __proj_wrap go \"$@\";;
    *) command go \"$@\";;
  esac
}
";
        assert_eq!(text, golden);
        assert_eq!(render_hooks(Flavor::Zsh, exe, &[&c, &g]), golden);
    }

    #[test]
    fn the_fish_hooks_match_the_golden_text() {
        let (c, g) = (cargo_gate(), go_gate());
        let text = render_hooks(Flavor::Fish, Path::new("/bin/proj"), &[&c, &g]);
        let golden =
            "# proj session hooks: generated for this session and removed when the shell exits
status is-interactive; or return 0
set -q __proj_hooks; and return 0
set -g __proj_hooks 1

function __proj_wrap
    set -l tool $argv[1]
    set -e argv[1]
    if test \"$PROJ_WRAP\" = 0; or not isatty stdin; or not isatty stdout; or not isatty stderr
        command $tool $argv
        return $status
    end
    env PROJ_WRAP=0 '/bin/proj' run -- $tool $argv
end

function cargo --wraps cargo
    switch \"$argv[1]\"
        case run login
            command cargo $argv
            return $status
    end
    __proj_wrap cargo $argv
end

function go --wraps go
    switch \"$argv[1]\"
        case build test
            __proj_wrap go $argv
        case '*'
            command go $argv
    end
end
";
        assert_eq!(text, golden);
    }

    #[test]
    fn node_scripts_keep_servers_unwrapped_and_cmake_wraps_only_builds() {
        let exe = Path::new("/bin/proj");
        let npm = node("npm");
        let cmake = Tool {
            name: "cmake",
            gate: Gate {
                only: &[],
                not: &[],
                run_not: &[],
                arg: Some("--build"),
            },
        };
        let sh = render_hooks(Flavor::Bash, exe, &[&npm, &cmake]);
        assert!(sh.contains("    run)\n      case \"${2-}\" in\n        dev|start|serve|watch|preview) command npm \"$@\"; return;;\n      esac\n      __proj_wrap npm \"$@\";;\n"));
        assert!(sh.contains("    install|i|ci|add|remove|test|build|lint|typecheck) __proj_wrap npm \"$@\";;\n    *) command npm \"$@\";;"));
        assert!(sh.contains("    if [ \"$a\" = --build ]; then\n      __proj_wrap cmake \"$@\"\n"));
        let fish = render_hooks(Flavor::Fish, exe, &[&npm, &cmake]);
        assert!(fish.contains("        case run\n            switch \"$argv[2]\"\n                case dev start serve watch preview\n                    command npm $argv\n"));
        assert!(fish.contains("    if contains -- --build $argv\n        __proj_wrap cmake $argv\n    else\n        command cmake $argv\n    end\n"));
    }

    #[test]
    fn every_script_can_be_bypassed_and_is_gated_on_a_terminal_and_interactivity() {
        let exe = Path::new("/bin/proj");
        for f in [Flavor::Bash, Flavor::Zsh, Flavor::Fish] {
            let t = hooks(f, exe, &all);
            assert!(t.contains("PROJ_WRAP"), "{f:?}");
            assert!(t.contains("command "), "{f:?}");
            assert!(t.contains("-t 0") || t.contains("isatty stdin"), "{f:?}");
            assert!(t.contains("-t 1") || t.contains("isatty stdout"), "{f:?}");
            assert!(t.contains("-t 2") || t.contains("isatty stderr"), "{f:?}");
            assert!(t.contains("*i*") || t.contains("is-interactive"), "{f:?}");
            assert!(t.contains("__proj_hooks"), "{f:?}");
            for tool in TOOLS {
                let def = if f == Flavor::Fish {
                    format!("function {} --wraps {}\n", tool.name, tool.name)
                } else {
                    format!("function {} {{\n", tool.name)
                };
                assert!(t.contains(&def), "{f:?} {}", tool.name);
            }
        }
    }

    #[test]
    fn the_wrapper_never_re_enters_itself() {
        let exe = Path::new("/bin/proj");
        for f in [Flavor::Bash, Flavor::Fish] {
            let t = hooks(f, exe, &all);
            assert!(
                t.contains("PROJ_WRAP=0 command '/bin/proj' run --")
                    || t.contains("env PROJ_WRAP=0 '/bin/proj' run --"),
                "{f:?}"
            );
        }
    }

    #[test]
    fn only_installed_tools_get_functions() {
        let t = hooks(Flavor::Bash, Path::new("/bin/proj"), &|n| {
            n == "make" || n == "go"
        });
        assert!(t.contains("function make {") && t.contains("function go {"));
        assert!(!t.contains("function cargo {") && !t.contains("function npm {"));
    }

    #[test]
    fn a_path_with_a_quote_is_quoted_for_the_shell() {
        let t = render_hooks(Flavor::Bash, Path::new("/it's/proj"), &[]);
        assert!(t.contains("command '/it'\\''s/proj' run --"));
        let t = render_hooks(Flavor::Fish, Path::new("/it's/proj"), &[]);
        assert!(t.contains("env PROJ_WRAP=0 '/it\\'s/proj' run --"));
    }

    #[cfg(unix)]
    #[test]
    fn zsh_gets_a_zdotdir_whose_files_source_the_users_files_before_the_hooks() {
        let dir = Path::new("/s/shell/1-0");
        let p = plan(
            &v(&["zsh"]),
            Some((dir, Path::new("/bin/proj"))),
            Path::new("/work"),
            Some("/home/u/.config/zsh"),
            &all,
        );
        assert_eq!(p.argv, ["zsh"]);
        let get = |k: &str| p.env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("ZDOTDIR"), Some("/s/shell/1-0"));
        assert_eq!(get("PROJ_ZDOTDIR_ORIG"), Some("/home/u/.config/zsh"));
        assert_eq!(
            (get("PROJ_SHELL"), get("PROJ_ROOT")),
            (Some("1"), Some("/work"))
        );
        let file = |n: &str| p.files.iter().find(|(f, _)| *f == n).unwrap().1.clone();
        let env = file(".zshenv");
        assert!(env.contains("${PROJ_ZDOTDIR_ORIG:-$HOME}"));
        assert!(env.contains("source $__proj_zd/.zshenv"));
        let rc = file(".zshrc");
        let user = rc.find("source $__proj_zd/.zshrc").unwrap();
        let hooks = rc.find("source '/s/shell/1-0/hooks.zsh'").unwrap();
        assert!(user < hooks, "the user's file comes first");
        assert!(rc.contains("unset ZDOTDIR") && rc.contains("unset PROJ_ZDOTDIR_ORIG"));
        assert!(file(".zprofile").contains("source $__proj_zd/.zprofile"));
        assert!(file("hooks.zsh").contains("function cargo {"));
        assert_eq!(get("HOME"), None, "HOME is left alone");
    }

    #[test]
    fn zsh_without_a_user_zdotdir_records_none() {
        let p = plan(
            &v(&["/bin/zsh", "-l"]),
            Some((Path::new("/s/1"), Path::new("/bin/proj"))),
            Path::new("/w"),
            None,
            &all,
        );
        assert_eq!(p.argv, ["/bin/zsh", "-l"]);
        assert!(
            p.env
                .contains(&("PROJ_ZDOTDIR_ORIG".to_owned(), String::new()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_starts_from_a_generated_rcfile_that_sources_bashrc_first() {
        let dir = Path::new("/s/1");
        let p = plan(
            &v(&["bash"]),
            Some((dir, Path::new("/bin/proj"))),
            Path::new("/w"),
            None,
            &all,
        );
        assert_eq!(p.argv, ["bash", "--rcfile", "/s/1/bashrc"]);
        let rc = &p.files.iter().find(|(f, _)| *f == "bashrc").unwrap().1;
        let user = rc.find(". \"$HOME/.bashrc\"").unwrap();
        let hooks = rc.find(". '/s/1/hooks.bash'").unwrap();
        assert!(user < hooks);
        assert!(
            !rc.contains("bash.bashrc"),
            "bash reads the system file itself where it is built to"
        );
        assert!(p.files.iter().any(|(f, _)| *f == "hooks.bash"));
        assert!(!p.env.iter().any(|(k, _)| k == "ZDOTDIR"));
    }

    #[cfg(unix)]
    #[test]
    fn fish_sources_the_hooks_with_an_init_command() {
        let p = plan(
            &v(&["fish", "-i"]),
            Some((Path::new("/s/1"), Path::new("/bin/proj"))),
            Path::new("/w"),
            None,
            &all,
        );
        assert_eq!(p.argv, ["fish", "-C", "source '/s/1/hooks.fish'", "-i"]);
        assert_eq!(p.files.len(), 1);
    }

    #[test]
    fn posix_shells_scripts_and_missing_sessions_get_only_the_environment() {
        let sess = Some((Path::new("/s/1"), Path::new("/bin/proj")));
        for argv in [
            v(&["sh"]),
            v(&["dash"]),
            v(&["zsh", "-c", "cargo build"]),
            v(&["bash", "script.sh"]),
        ] {
            let p = plan(&argv, sess, Path::new("/w"), None, &all);
            assert_eq!(p.argv, argv);
            assert!(p.files.is_empty());
            assert!(p.env.iter().any(|(k, v)| k == "PROJ_SHELL" && v == "1"));
        }
        let p = plan(&v(&["zsh"]), None, Path::new("/w"), None, &all);
        assert_eq!(p.argv, ["zsh"]);
        assert!(p.files.is_empty() && !p.env.iter().any(|(k, _)| k == "ZDOTDIR"));
    }

    #[test]
    fn a_session_writes_private_files_and_removes_them_on_drop() {
        let base = scratch("session");
        let dirs = Dirs::under(&base.join("home"));
        let session = Session::create(&dirs).unwrap();
        let dir = session.dir.clone();
        assert!(dir.starts_with(dirs.state.join("shell")));
        session
            .write(&[
                (".zshenv", "x\n".to_owned()),
                ("hooks.zsh", "y\n".to_owned()),
            ])
            .unwrap();
        assert_eq!(fs::read_to_string(dir.join(".zshenv")).unwrap(), "x\n");
        assert!(dir.join("hooks.zsh").exists());
        let other = Session::create(&dirs).unwrap();
        assert_ne!(other.dir, dir, "sessions never share a directory");
        drop(session);
        assert!(!dir.exists());
        assert!(other.dir.exists());
        drop(other);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn stale_session_dirs_of_dead_processes_are_swept_and_live_ones_are_kept() {
        let base = scratch("sweep");
        for name in ["111-0", "222-0", "333-1", "junk", "444-x"] {
            fs::create_dir_all(base.join(name)).unwrap();
        }
        let alive = |pid: u32| pid == 222;
        sweep_stale(&base, 333, Duration::from_secs(3600), &alive);
        assert!(base.join("111-0").exists(), "too young to touch");
        sweep_stale(&base, 333, Duration::ZERO, &alive);
        assert!(!base.join("111-0").exists(), "dead pid is removed");
        assert!(base.join("222-0").exists(), "live pid is kept");
        assert!(
            base.join("333-1").exists(),
            "the current process is never swept"
        );
        assert!(
            base.join("junk").exists() && base.join("444-x").exists(),
            "unrelated names are left alone"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn this_process_is_alive() {
        assert!(pid_alive(std::process::id()));
    }

    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // runs the shell with no terminal and returns what it printed on stdout
    #[cfg(unix)]
    fn run_without_tty(shell: &str, args: &[&str], env: &[(&str, String)], bin: &Path) -> String {
        let path = format!("{}:{}", bin.display(), env::var("PATH").unwrap_or_default());
        for _ in 0..5 {
            let out = Command::new(shell)
                .args(args)
                .env("PATH", &path)
                .envs(env.iter().map(|(k, v)| (*k, v)))
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            if text.contains("REAL") || text.contains("WRAPPED") {
                return text;
            }
            // a script that was just written can still be busy; try again
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        String::new()
    }

    #[cfg(unix)]
    fn smoke(flavor: Flavor, name: &str) {
        let path = env::var_os("PATH").unwrap_or_default();
        if frust::find_in(name, &path).is_none() {
            eprintln!("skipping the {name} smoke test: {name} is not on PATH");
            return;
        }
        let base = scratch(&format!("smoke-{name}"));
        let bin = base.join("bin");
        let home = base.join("home");
        let dir = base.join("session");
        for d in [&bin, &home, &dir] {
            fs::create_dir_all(d).unwrap();
        }
        script(&bin.join("cargo"), "echo REAL \"$@\"");
        script(&bin.join("proj"), "echo WRAPPED \"$@\"");
        let exe = bin.join("proj");
        let only_cargo = |n: &str| n == "cargo";
        let p = plan(
            &[name.to_owned()],
            Some((dir.as_path(), exe.as_path())),
            &base,
            None,
            &only_cargo,
        );
        for (f, text) in &p.files {
            fs::write(dir.join(f), text).unwrap();
        }
        let mut env: Vec<(&str, String)> = vec![
            ("HOME", home.display().to_string()),
            (
                "XDG_CONFIG_HOME",
                home.join(".config").display().to_string(),
            ),
        ];
        env.extend(p.env.iter().map(|(k, v)| (k.as_str(), v.clone())));
        let mut args: Vec<String> = p.argv[1..].to_vec();
        args.push("-i".to_owned());
        let probe = "type cargo; cargo build";
        args.extend(["-c".to_owned(), probe.to_owned()]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_without_tty(name, &args, &env, &bin);
        assert!(
            out.contains("function"),
            "{flavor:?}: cargo should be a function:\n{out}"
        );
        assert!(
            out.contains("REAL build"),
            "{flavor:?}: without a terminal the real tool runs:\n{out}"
        );
        assert!(
            !out.contains("WRAPPED"),
            "{flavor:?}: nothing is wrapped without a terminal:\n{out}"
        );
        let off = run_without_tty(
            name,
            &args,
            &[env.clone(), vec![("PROJ_WRAP", "0".to_owned())]].concat(),
            &bin,
        );
        assert!(
            off.contains("REAL build") && !off.contains("WRAPPED"),
            "{flavor:?}: PROJ_WRAP=0 passes through:\n{off}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn bash_defines_the_override_but_does_not_wrap_without_a_terminal() {
        smoke(Flavor::Bash, "bash");
    }

    #[cfg(unix)]
    #[test]
    fn zsh_defines_the_override_but_does_not_wrap_without_a_terminal() {
        smoke(Flavor::Zsh, "zsh");
    }

    #[cfg(unix)]
    #[test]
    fn fish_defines_the_override_but_does_not_wrap_without_a_terminal() {
        smoke(Flavor::Fish, "fish");
    }
}
