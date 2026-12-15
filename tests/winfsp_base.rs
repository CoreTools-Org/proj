// a real padded base on winfsp: two lan hosts on loopback, one guest home, two joins into one base
#![cfg(windows)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

const START: Duration = Duration::from_secs(120);
const SYNC: Duration = Duration::from_secs(30);
const QUIT: Duration = Duration::from_secs(90);

fn bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_proj"))
}

struct Proc {
    name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Proc {
    fn spawn(name: &str, home: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(bin())
            .args(args)
            .env("PROJ_HOME", home)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {name}: {e}"));
        let out = child.stdout.take().expect("stdout");
        let err = child.stderr.take().expect("stderr");
        let stdin = child.stdin.take();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        let (n, l) = (name.to_owned(), log.clone());
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if !line.starts_with("stats ") {
                    eprintln!("[{n}] {line}");
                }
                l.lock().unwrap().push(line.clone());
                let _ = tx.send(line);
            }
        });
        let (n, l) = (name.to_owned(), log.clone());
        thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                eprintln!("[{n}!] {line}");
                l.lock().unwrap().push(format!("stderr: {line}"));
            }
        });
        Self {
            name: name.to_owned(),
            child,
            stdin,
            lines: rx,
            log,
        }
    }

    fn dump(&self) -> String {
        format!(
            "--- {} ---\n{}",
            self.name,
            self.log.lock().unwrap().join("\n")
        )
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn wait_line(&mut self, what: &str, limit: Duration, f: impl Fn(&str) -> bool) {
        let end = Instant::now() + limit;
        loop {
            match self.lines.recv_timeout(Duration::from_millis(200)) {
                Ok(l) if f(&l) => return,
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "{} exited while waiting for {what}:\n{}",
                        self.name,
                        self.dump()
                    )
                }
            }
            if let Some(st) = self.exited() {
                panic!(
                    "{} exited ({st}) while waiting for {what}:\n{}",
                    self.name,
                    self.dump()
                );
            }
            assert!(
                Instant::now() < end,
                "{} did not report {what} within {limit:?}:\n{}",
                self.name,
                self.dump()
            );
        }
    }

    fn say(&mut self, cmd: &str) {
        if let Some(i) = self.stdin.as_mut() {
            let _ = writeln!(i, "{cmd}").and_then(|()| i.flush());
        }
    }

    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let end = Instant::now() + limit;
        loop {
            if let Some(st) = self.exited() {
                return Some(st);
            }
            if Instant::now() >= end {
                return None;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if self.exited().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

// declared before every process, so it drops after they are gone and their volumes with them
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let tmp = proj::sys::paths::canonicalize(std::env::temp_dir()).expect("temp dir");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = tmp.join(format!(
            "pwb-{}-{}",
            std::process::id(),
            nanos % 1_000_000_000
        ));
        fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // never walk into a base that is still mounted: that would delete host files through the guest
        if self.0.join("base").exists() {
            eprintln!(
                "leaving {} in place: the base is still there",
                self.0.display()
            );
            return;
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_proj(home: &Path, args: &[&str]) -> String {
    let out = Command::new(bin())
        .args(args)
        .env("PROJ_HOME", home)
        .stdin(Stdio::null())
        .output()
        .expect("run proj");
    assert!(
        out.status.success(),
        "proj {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8 output")
        .trim()
        .to_owned()
}

fn free_addr() -> String {
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    format!("127.0.0.1:{port}")
}

fn files_reported(l: &str) -> bool {
    l.starts_with("stats ")
        && l.split(' ')
            .any(|t| t.strip_prefix("files=").is_some_and(|v| v != "0"))
}

fn read(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn logs(procs: &[&mut Proc]) -> String {
    procs
        .iter()
        .map(|p| p.dump())
        .collect::<Vec<_>>()
        .join("\n")
}

// bounded wait that names what never happened and shows every process's output, or stops early when one dies
fn eventually(what: &str, limit: Duration, procs: &mut [&mut Proc], mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + limit;
    loop {
        if ok() {
            return;
        }
        let dead = procs
            .iter_mut()
            .find_map(|p| p.exited().map(|st| (p.name.clone(), st)));
        if let Some((name, st)) = dead {
            panic!(
                "{name} exited ({st}) while waiting for {what}:\n{}",
                logs(procs)
            );
        }
        assert!(
            Instant::now() < end,
            "timed out after {limit:?}: {what}\n{}",
            logs(procs)
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn project(root: &Path, tag: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("README.md"), format!("{tag} readme\n")).unwrap();
    fs::write(
        root.join("src").join("lib.rs"),
        format!("pub fn {tag}() {{}}\n"),
    )
    .unwrap();
}

fn host(home: &Path, root: &Path, addr: &str, name: &str) -> Proc {
    let r = root.to_str().unwrap();
    let mut h = Proc::spawn(
        name,
        home,
        &[
            "--no-tui",
            "host",
            r,
            "--listen",
            addr,
            "--no-pair",
            "--no-mdns",
        ],
    );
    h.wait_line("an indexed project", START, files_reported);
    h
}

fn join(home: &Path, base: &Path, addr: &str, host: &str, name: &str) -> Proc {
    let b = base.to_str().unwrap();
    Proc::spawn(
        name,
        home,
        &[
            "--no-tui",
            "join",
            "--into",
            b,
            "--connect",
            addr,
            "--host",
            host,
        ],
    )
}

#[test]
fn a_padded_base_shows_two_projects_and_ends_with_its_owner() {
    if let Err(e) = proj::sys::windows::fsp::probe() {
        assert!(
            std::env::var_os("CI").is_none(),
            "winfsp must be installed on ci: {e}"
        );
        eprintln!("skip: winfsp is not installed ({e})");
        return;
    }
    let s = Scratch::new();
    let (alpha, beta, base) = (s.0.join("alpha"), s.0.join("beta"), s.0.join("base"));
    let (ha, hb, g) = (s.0.join("ha"), s.0.join("hb"), s.0.join("g"));
    project(&alpha, "alpha");
    project(&beta, "beta");

    let gk = run_proj(&g, &["key", "show", "--export"]);
    for (home, label) in [(&ha, "host-a"), (&hb, "host-b")] {
        let hk = run_proj(home, &["key", "show", "--export"]);
        run_proj(
            home,
            &["trust", "add", &gk, "--role", "guest", "--name", "g"],
        );
        run_proj(
            &g,
            &["trust", "add", &hk, "--role", "host", "--name", label],
        );
    }
    let (addr_a, addr_b) = (free_addr(), free_addr());
    let mut host_a = host(&ha, &alpha, &addr_a, "host-a");
    let mut host_b = host(&hb, &beta, &addr_b, "host-b");

    let mut owner = join(&g, &base, &addr_a, "host-a", "owner");
    let a = base.join("alpha");
    eventually(
        "the first project as a folder of the base",
        START,
        &mut [&mut owner, &mut host_a],
        || read(&a.join("README.md")).as_deref() == Some("alpha readme\n"),
    );
    assert_eq!(
        read(&a.join("src").join("lib.rs")).as_deref(),
        Some("pub fn alpha() {}\n")
    );
    assert_eq!(
        names(&base),
        ["alpha"],
        "the base root before the second join"
    );
    assert_eq!(names(&a), ["README.md", "src"]);

    fs::write(a.join("from_guest.txt"), "written through the base\n").unwrap();
    eventually(
        "a write through the base on the host",
        SYNC,
        &mut [&mut owner, &mut host_a],
        || read(&alpha.join("from_guest.txt")).as_deref() == Some("written through the base\n"),
    );
    fs::write(alpha.join("from_host.txt"), "written on the host\n").unwrap();
    eventually(
        "a host write in the base",
        SYNC,
        &mut [&mut owner, &mut host_a],
        || read(&a.join("from_host.txt")).as_deref() == Some("written on the host\n"),
    );

    let mut second = join(&g, &base, &addr_b, "host-b", "second");
    let b = base.join("beta");
    eventually(
        "the second project beside the first",
        START,
        &mut [&mut owner, &mut second, &mut host_a, &mut host_b],
        || read(&b.join("README.md")).as_deref() == Some("beta readme\n"),
    );
    assert_eq!(
        read(&b.join("src").join("lib.rs")).as_deref(),
        Some("pub fn beta() {}\n")
    );
    assert_eq!(
        names(&base),
        ["alpha", "beta"],
        "one base holds both projects"
    );
    assert_eq!(
        read(&a.join("README.md")).as_deref(),
        Some("alpha readme\n"),
        "the first project is untouched by the second"
    );
    fs::write(b.join("from_second.txt"), "second project write\n").unwrap();
    eventually(
        "a write into the second project on its host",
        SYNC,
        &mut [&mut owner, &mut second, &mut host_b],
        || read(&beta.join("from_second.txt")).as_deref() == Some("second project write\n"),
    );
    assert!(!alpha.join("from_second.txt").exists());

    owner.say("quit");
    let st = owner.exit_within(QUIT).unwrap_or_else(|| {
        panic!(
            "the owner did not exit within {QUIT:?} after quit:\n{}",
            owner.dump()
        )
    });
    assert!(
        st.success(),
        "the owner exited with {st}:\n{}",
        owner.dump()
    );
    let st = second.exit_within(QUIT).unwrap_or_else(|| {
        panic!(
            "the attached terminal outlived the owner by {QUIT:?}:\n{}",
            second.dump()
        )
    });
    assert_eq!(
        st.code(),
        Some(5),
        "an attached terminal ends with code 5 when the owner goes:\n{}",
        second.dump()
    );
    assert!(
        second
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("the base was unmounted")),
        "the attached terminal says why it ended:\n{}",
        second.dump()
    );
    eventually(
        "the base unmounted after its owner exited",
        SYNC,
        &mut [&mut host_a, &mut host_b],
        || !base.exists(),
    );
    assert_eq!(
        read(&alpha.join("README.md")).as_deref(),
        Some("alpha readme\n")
    );
    assert_eq!(
        read(&beta.join("README.md")).as_deref(),
        Some("beta readme\n")
    );
    assert_eq!(
        read(&alpha.join("from_guest.txt")).as_deref(),
        Some("written through the base\n"),
        "unmounting keeps what the guest wrote on the host"
    );
}
