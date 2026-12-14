// starting one job: the request, its working directory resolved beneath the project, and the process itself
use super::Error;
use crate::{
    proto::RelPath,
    sys::{
        self,
        fd::{AsFd, OwnedFd},
        fs::{Mode, OFlags},
        proc::{self, Group},
    },
};
use std::{
    ffi::OsString,
    fs::File,
    io,
    path::{Component, Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

pub const ARGV_MAX: usize = 256;
pub const ARG_MAX: usize = 32 * 1024;
pub const SHELL_MAX: usize = 32 * 1024;
pub const ENV_MAX: usize = 64;
pub const LABEL_MAX: usize = 255;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    // run directly, never through a shell
    Argv(Vec<String>),
    // one literal string for the platform shell
    Shell(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cwd {
    // relative to the project root, `/`-separated; empty is the root itself
    Project(String),
    // anywhere, only when the policy allows it
    Abs(String),
    Home,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReqLimits {
    pub wall: Option<Duration>,
    pub cpu: Option<Duration>,
    pub mem: Option<u64>,
    pub ring: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnReq {
    pub cmd: Cmd,
    pub cwd: Cwd,
    pub env: Vec<(String, String)>,
    pub stdin: bool,
    pub pty: Option<(u16, u16)>,
    pub limits: ReqLimits,
    pub label: Option<String>,
    // what an argv program sees as its own name when that is not the file that runs, as for a
    // multi-call binary reached through a link
    pub arg0: Option<String>,
    // a retry after a dropped link carries the same nonce and gets the same job
    pub nonce: [u8; 16],
}

impl SpawnReq {
    pub fn validate(&self) -> Result<(), Error> {
        let bad = |why: &str| Err(Error::Invalid(why.to_owned()));
        match &self.cmd {
            Cmd::Argv(a) if a.is_empty() => return bad("no command given"),
            Cmd::Argv(a) if a.len() > ARGV_MAX => return bad("too many arguments"),
            Cmd::Argv(a) if a.iter().any(|s| s.len() > ARG_MAX || s.contains('\0')) => {
                return bad("an argument is too long or contains nul");
            }
            Cmd::Argv(a) if a[0].is_empty() => return bad("the program name is empty"),
            Cmd::Shell(s) if s.trim().is_empty() => return bad("empty shell command"),
            Cmd::Shell(s) if s.len() > SHELL_MAX || s.contains('\0') => {
                return bad("the shell command is too long or contains nul");
            }
            _ => {}
        }
        if self.env.len() > ENV_MAX {
            return bad("too many environment variables");
        }
        if let Some((r, c)) = self.pty
            && (r == 0 || c == 0)
        {
            return bad("a terminal needs at least one row and column");
        }
        if self.label.as_ref().is_some_and(|l| l.len() > LABEL_MAX) {
            return bad("label is too long");
        }
        if let Cwd::Abs(s) | Cwd::Project(s) = &self.cwd
            && s.contains('\0')
        {
            return bad("cwd contains nul");
        }
        Ok(())
    }

    // what the audit log and job views show for the command
    pub fn display(&self) -> String {
        match &self.cmd {
            Cmd::Argv(a) => serde_json::to_string(a).unwrap_or_default(),
            Cmd::Shell(s) => s.clone(),
        }
    }
}

// what this node can do, for the peer hello
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub exec: bool,
    pub pty: bool,
    pub cpu_limit: bool,
    pub mem_limit: bool,
}

pub fn caps() -> Caps {
    Caps {
        exec: true,
        pty: cfg!(unix),
        cpu_limit: true,
        mem_limit: proc::MEM_LIMIT,
    }
}

// where cwds are resolved from
#[derive(Clone, Debug)]
pub struct Place {
    pub root: PathBuf,
    pub home: Option<PathBuf>,
    pub cwd_any: bool,
}

// the job's working directory, held open from resolution until the child has it
#[derive(Debug)]
pub struct Dir {
    fd: OwnedFd,
    #[cfg(windows)]
    path: PathBuf,
}

fn open_dir(p: &Path) -> io::Result<OwnedFd> {
    Ok(sys::fs::open(
        p,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn plain_abs(s: &str) -> Result<PathBuf, Error> {
    let p = PathBuf::from(s);
    if !p.is_absolute() {
        return Err(Error::Invalid(format!("{s} is not an absolute path")));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::Invalid(format!("{s} contains `..`")));
    }
    Ok(p)
}

fn dir_of(fd: OwnedFd) -> Result<Dir, Error> {
    #[cfg(windows)]
    {
        let path = sys::windows::fs::final_path(fd.as_fd()).map_err(io::Error::from)?;
        Ok(Dir {
            fd,
            path: sys::paths::plain(path),
        })
    }
    #[cfg(unix)]
    {
        Ok(Dir { fd })
    }
}

fn beneath(root: &Path, rel: &str) -> Result<OwnedFd, Error> {
    let rel = rel.trim_end_matches('/');
    let rp = RelPath::new(rel).map_err(|e| {
        Error::Denied(format!(
            "cwd {rel:?} is not a plain path beneath the project: {e}"
        ))
    })?;
    let root = open_dir(root)?;
    sys::open_beneath_mode(
        root.as_fd(),
        &rp,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Error::Invalid(format!("cwd {rel:?} does not exist")),
        io::ErrorKind::NotADirectory => Error::Invalid(format!("cwd {rel:?} is not a directory")),
        _ => Error::Denied(format!(
            "cwd {rel:?} is not a plain directory beneath the project: {e}"
        )),
    })
}

pub fn resolve(cwd: &Cwd, place: &Place) -> Result<Dir, Error> {
    let fd = match cwd {
        Cwd::Project(rel) => beneath(&place.root, rel)?,
        Cwd::Abs(s) => {
            if !place.cwd_any {
                return Err(Error::Denied(
                    "the policy allows only directories inside the project".into(),
                ));
            }
            open_dir(&plain_abs(s)?)?
        }
        Cwd::Home => {
            if !place.cwd_any {
                return Err(Error::Denied(
                    "the policy allows only directories inside the project".into(),
                ));
            }
            let home = place
                .home
                .as_deref()
                .ok_or_else(|| Error::Invalid("this node has no home directory".into()))?;
            open_dir(home)?
        }
    };
    dir_of(fd)
}

pub struct Launch {
    pub cmd: Cmd,
    pub arg0: Option<String>,
    pub dir: Dir,
    pub env: Vec<(OsString, OsString)>,
    pub stdin: bool,
    pub pty: Option<(u16, u16)>,
    pub limits: proc::Limits,
}

pub enum Io {
    Pipes {
        stdin: Option<ChildStdin>,
        stdout: ChildStdout,
        stderr: ChildStderr,
    },
    // one terminal carries both directions; the master also takes resizes
    Pty {
        reader: File,
        master: File,
    },
}

pub struct Launched {
    pub child: Child,
    pub group: Group,
    pub io: Io,
}

#[cfg(unix)]
fn shell_command(s: &str) -> Command {
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(s);
    c
}

// how a shell string is shown: the program that runs it and the flag it gets
pub fn shell_label() -> String {
    #[cfg(unix)]
    {
        "sh -c".to_owned()
    }
    #[cfg(windows)]
    {
        let (_, base) = windows_shell();
        match base.as_str() {
            "pwsh" | "powershell" => format!("{base} -Command"),
            "cmd" => "cmd /C".to_owned(),
            other => format!("{other} -c"),
        }
    }
}

// the shell `proj shell` picks: SHELL as git bash sets it, then the newest powershell, then cmd
#[cfg(windows)]
fn windows_shell() -> (String, String) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let prog = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["pwsh", "powershell"]
                .iter()
                .find_map(|n| {
                    std::env::split_paths(&path).find_map(|d| sys::paths::executable_in(&d, n))
                })
                .map(|p| p.display().to_string())
        })
        .or_else(|| std::env::var("ComSpec").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "cmd.exe".into());
    let base = Path::new(&prog)
        .file_stem()
        .map(|b| b.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    (prog, base)
}

#[cfg(windows)]
fn shell_command(s: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let (prog, base) = windows_shell();
    let mut c = Command::new(&prog);
    match base.as_str() {
        "pwsh" | "powershell" => {
            c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", s]);
        }
        "cmd" => {
            c.raw_arg(format!("/D /S /C \"{s}\""));
        }
        _ => {
            c.args(["-c", s]);
        }
    }
    c
}

fn command(cmd: &Cmd, arg0: Option<&str>) -> Command {
    match cmd {
        Cmd::Argv(a) => {
            let mut c = Command::new(&a[0]);
            #[cfg(unix)]
            if let Some(n) = arg0 {
                std::os::unix::process::CommandExt::arg0(&mut c, n);
            }
            #[cfg(windows)]
            let _ = arg0;
            c.args(&a[1..]);
            c
        }
        Cmd::Shell(s) => shell_command(s),
    }
}

#[cfg(unix)]
pub fn launch(l: Launch) -> io::Result<Launched> {
    let mut cmd = command(&l.cmd, l.arg0.as_deref());
    cmd.env_clear().envs(l.env.iter().map(|(k, v)| (k, v)));
    let mut term = None;
    if let Some((rows, cols)) = l.pty {
        let (m, s) = proc::pty::open(rows, cols)?;
        cmd.stdin(Stdio::from(s.try_clone()?))
            .stdout(Stdio::from(s.try_clone()?))
            .stderr(Stdio::from(s));
        term = Some(m);
    } else {
        cmd.stdin(if l.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    }
    proc::confine(
        &mut cmd,
        proc::Confine {
            cwd: Some(l.dir.fd),
            limits: l.limits,
            ctty: term.is_some(),
            die_with_parent: true,
        },
    );
    let spawned = cmd.spawn();
    // the parent's copies of the terminal's slave side and the cwd go with the command
    drop(cmd);
    let mut child = spawned?;
    let group = Group::adopt(&child, true)?;
    let io = match term {
        Some(m) => {
            let reader = File::from(m.try_clone()?);
            Io::Pty {
                reader,
                master: File::from(m),
            }
        }
        None => Io::Pipes {
            stdin: child.stdin.take(),
            stdout: child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("no stdout pipe"))?,
            stderr: child
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("no stderr pipe"))?,
        },
    };
    Ok(Launched { child, group, io })
}

#[cfg(windows)]
pub fn launch(l: Launch) -> io::Result<Launched> {
    if l.pty.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a terminal is not available on windows",
        ));
    }
    let Dir { fd: held, path } = l.dir;
    let mut cmd = command(&l.cmd, l.arg0.as_deref());
    cmd.env_clear()
        .envs(l.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&path)
        .stdin(if l.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Group::isolate(&mut cmd);
    let mut child = cmd.spawn()?;
    drop(held);
    let group = match Group::adopt_limited(&child, l.limits) {
        Ok(g) => g,
        Err(e) => {
            let _ = child.wait();
            return Err(e);
        }
    };
    let io = Io::Pipes {
        stdin: child.stdin.take(),
        stdout: child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no stdout pipe"))?,
        stderr: child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("no stderr pipe"))?,
    };
    Ok(Launched { child, group, io })
}

#[cfg(unix)]
pub fn resize(master: &File, rows: u16, cols: u16) -> io::Result<()> {
    proc::pty::resize(master.as_fd(), rows, cols)
}

#[cfg(windows)]
pub fn resize(_master: &File, _rows: u16, _cols: u16) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a terminal is not available on windows",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::Read;

    pub(crate) fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "proj-exec-{tag}-{}-{:x}",
            std::process::id(),
            rand_u64()
        ));
        std::fs::create_dir_all(&d).unwrap();
        sys::paths::canonicalize(&d).unwrap()
    }

    fn rand_u64() -> u64 {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        u64::from_le_bytes(b)
    }

    fn place(root: &Path) -> Place {
        Place {
            root: root.to_path_buf(),
            home: None,
            cwd_any: false,
        }
    }

    fn req(cmd: Cmd) -> SpawnReq {
        SpawnReq {
            cmd,
            cwd: Cwd::Project(String::new()),
            env: vec![],
            stdin: false,
            pty: None,
            limits: ReqLimits::default(),
            label: None,
            arg0: None,
            nonce: [0; 16],
        }
    }

    #[test]
    fn requests_out_of_bounds_are_invalid() {
        let ok = req(Cmd::Argv(vec!["echo".into()]));
        assert!(ok.validate().is_ok());
        for bad in [
            req(Cmd::Argv(vec![])),
            req(Cmd::Argv(vec![String::new()])),
            req(Cmd::Argv(vec!["x".into(); ARGV_MAX + 1])),
            req(Cmd::Argv(vec!["x".repeat(ARG_MAX + 1)])),
            req(Cmd::Argv(vec!["a\0b".into()])),
            req(Cmd::Shell("  ".into())),
            req(Cmd::Shell("x".repeat(SHELL_MAX + 1))),
        ] {
            assert!(matches!(bad.validate(), Err(Error::Invalid(_))), "{bad:?}");
        }
        let mut r = ok.clone();
        r.pty = Some((0, 80));
        assert!(r.validate().is_err());
        let mut r = ok.clone();
        r.env = vec![("A".into(), "b".into()); ENV_MAX + 1];
        assert!(r.validate().is_err());
        let mut r = ok;
        r.label = Some("l".repeat(LABEL_MAX + 1));
        assert!(r.validate().is_err());
    }

    #[test]
    fn caps_follow_the_platform() {
        let c = caps();
        assert!(c.exec && c.cpu_limit);
        assert_eq!(c.pty, cfg!(unix));
        assert_eq!(c.mem_limit, cfg!(any(target_os = "linux", windows)));
    }

    #[test]
    fn cwd_escapes_are_refused() {
        let root = scratch("cwd");
        let outside = scratch("outside");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let p = place(&root);
        assert!(resolve(&Cwd::Project(String::new()), &p).is_ok());
        assert!(resolve(&Cwd::Project("a/b".into()), &p).is_ok());
        assert!(resolve(&Cwd::Project("a/b/".into()), &p).is_ok());
        for bad in [
            "..",
            "a/../..",
            "../outside",
            "a/./b",
            "/etc",
            "//etc",
            "a//b",
        ] {
            assert!(
                matches!(
                    resolve(&Cwd::Project(bad.into()), &p),
                    Err(Error::Denied(_))
                ),
                "{bad} escaped"
            );
        }
        assert!(matches!(
            resolve(&Cwd::Project("missing".into()), &p),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            resolve(&Cwd::Abs(outside.display().to_string()), &p),
            Err(Error::Denied(_))
        ));
        let any = Place {
            cwd_any: true,
            ..p.clone()
        };
        assert!(resolve(&Cwd::Abs(outside.display().to_string()), &any).is_ok());
        assert!(matches!(
            resolve(&Cwd::Abs("relative/dir".into()), &any),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            resolve(&Cwd::Abs(format!("{}/a/..", root.display())), &any),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(resolve(&Cwd::Home, &p), Err(Error::Denied(_))));
        assert!(matches!(resolve(&Cwd::Home, &any), Err(Error::Invalid(_))));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("esc")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("a/esc")).unwrap();
            std::os::unix::fs::symlink(root.join("a"), root.join("inside")).unwrap();
            for bad in ["esc", "a/esc", "inside", "inside/b"] {
                assert!(
                    matches!(
                        resolve(&Cwd::Project(bad.into()), &p),
                        Err(Error::Denied(_))
                    ),
                    "{bad} followed a symlink"
                );
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    fn run(cmd: Cmd, dir: Dir, env: &[(OsString, OsString)]) -> (String, std::process::ExitStatus) {
        let mut l = launch(Launch {
            cmd,
            arg0: None,
            dir,
            env: env.to_vec(),
            stdin: false,
            pty: None,
            limits: proc::Limits::default(),
        })
        .unwrap();
        let mut out = String::new();
        if let Io::Pipes { stdout, .. } = &mut l.io {
            stdout.read_to_string(&mut out).unwrap();
        }
        (out, l.child.wait().unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_for_a_symlink_after_resolve_is_not_followed() {
        let root = scratch("swap");
        let outside = scratch("swap-out");
        std::fs::create_dir(root.join("sub")).unwrap();
        let dir = resolve(&Cwd::Project("sub".into()), &place(&root)).unwrap();
        std::fs::rename(root.join("sub"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        let (out, st) = run(Cmd::Argv(vec!["/bin/pwd".into(), "-P".into()]), dir, &[]);
        assert!(st.success());
        assert_eq!(Path::new(out.trim()), root.join("moved"));
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn argv_never_goes_through_a_shell_and_the_environment_is_exactly_what_was_built() {
        let root = scratch("argv");
        let p = place(&root);
        let dir = resolve(&Cwd::Project(String::new()), &p).unwrap();
        let (out, st) = run(
            Cmd::Argv(vec!["/bin/echo".into(), "$HOME;".into(), "`id`".into()]),
            dir,
            &[],
        );
        assert!(st.success());
        assert_eq!(out, "$HOME; `id`\n");
        let dir = resolve(&Cwd::Project(String::new()), &p).unwrap();
        let env = [(OsString::from("ONLY"), OsString::from("this"))];
        let (out, _) = run(Cmd::Argv(vec!["/usr/bin/env".into()]), dir, &env);
        assert_eq!(out, "ONLY=this\n");
        let dir = resolve(&Cwd::Project(String::new()), &p).unwrap();
        let (out, st) = run(Cmd::Shell("echo $((1+2)); exit 3".into()), dir, &[]);
        assert_eq!((out.as_str(), st.code()), ("3\n", Some(3)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_job_leads_its_own_session_and_gets_its_cpu_limit() {
        let root = scratch("session");
        let dir = resolve(&Cwd::Project(String::new()), &place(&root)).unwrap();
        let cmd = Cmd::Shell("ps -o pgid= -p $$; echo $$; ulimit -t".into());
        let mut l = launch(Launch {
            cmd,
            arg0: None,
            dir,
            env: vec![(OsString::from("PATH"), OsString::from("/bin:/usr/bin"))],
            stdin: false,
            pty: None,
            limits: proc::Limits {
                cpu_s: Some(7),
                mem: None,
            },
        })
        .unwrap();
        let mut out = String::new();
        if let Io::Pipes { stdout, .. } = &mut l.io {
            stdout.read_to_string(&mut out).unwrap();
        }
        assert!(l.child.wait().unwrap().success());
        let lines: Vec<&str> = out.lines().collect();
        let pid = lines[1].trim();
        assert_eq!(pid, l.child.id().to_string());
        assert_eq!(lines[2].trim(), "7");
        assert_eq!(lines[0].trim(), pid);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn terminal_descriptors_are_close_on_exec_from_the_start() {
        use std::os::fd::AsRawFd;
        let (m, s) = proc::pty::open(24, 80).unwrap();
        for fd in [&m, &s] {
            assert!(
                rustix::io::fcntl_getfd(fd)
                    .unwrap()
                    .contains(rustix::io::FdFlags::CLOEXEC)
            );
        }
        let probe = format!(
            "test -e /dev/fd/{} && echo master; test -e /dev/fd/{} && echo slave; true",
            m.as_raw_fd(),
            s.as_raw_fd()
        );
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(probe)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    }

    #[cfg(unix)]
    #[test]
    fn a_program_can_be_run_by_its_canonical_path_under_the_name_it_was_found_by() {
        let root = scratch("arg0");
        let dir = resolve(&Cwd::Project(String::new()), &place(&root)).unwrap();
        let mut l = launch(Launch {
            cmd: Cmd::Argv(vec!["/bin/sh".into(), "-c".into(), "echo $0".into()]),
            arg0: Some("found-as".into()),
            dir,
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: proc::Limits::default(),
        })
        .unwrap();
        let mut out = String::new();
        if let Io::Pipes { stdout, .. } = &mut l.io {
            stdout.read_to_string(&mut out).unwrap();
        }
        assert!(l.child.wait().unwrap().success());
        assert_eq!(out.trim(), "found-as");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_terminal_job_sees_a_tty_of_the_requested_size() {
        let root = scratch("pty");
        let dir = resolve(&Cwd::Project(String::new()), &place(&root)).unwrap();
        let cmd = Cmd::Shell("test -t 0 && test -t 1 && stty size".into());
        let mut l = launch(Launch {
            cmd,
            arg0: None,
            dir,
            env: vec![(OsString::from("PATH"), OsString::from("/bin:/usr/bin"))],
            stdin: true,
            pty: Some((33, 101)),
            limits: proc::Limits::default(),
        })
        .unwrap();
        let mut out = Vec::new();
        if let Io::Pty { reader, .. } = &mut l.io {
            let mut buf = [0u8; 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
            }
        }
        assert!(l.child.wait().unwrap().success());
        assert_eq!(String::from_utf8_lossy(&out).trim(), "33 101");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
