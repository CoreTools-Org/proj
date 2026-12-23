// `proj host --detach` end to end: the host outlives whatever started it and is worked from other commands

#![cfg(unix)]

use proj::{cloud::Account, config::Dirs};
use rustix::process::{Pid, Signal, getpgid, kill_process_group};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    net::{TcpListener, TcpStream},
    os::unix::process::CommandExt as _,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_proj");

// an isolated identity and one project; the host of it is stopped however the test ends
struct Fixture {
    base: PathBuf,
    home: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("proj-dt-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("web")).unwrap();
        let base = fs::canonicalize(base).unwrap();
        Self {
            home: base.join("h"),
            root: base.join("web"),
            base,
        }
    }

    fn proj(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("PROJ_HOME", &self.home)
            .current_dir(&self.base)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn root_arg(&self) -> &str {
        self.root.to_str().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.proj(&["stop", self.root_arg()]);
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn field<'a>(record: &'a str, key: &str) -> Option<&'a str> {
    record
        .split(' ')
        .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

#[test]
fn a_detached_host_outlives_the_process_group_that_started_it() {
    let f = Fixture::new("group");
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    // the shell leads a group of its own and stays after proj returns, as an agent's tool does
    let script =
        r#""$0" host --detach --listen "$1" --no-mdns "$2"; echo "done $?"; exec sleep 600"#;
    let mut shell = Command::new("sh")
        .args(["-c", script, BIN, &listen, f.root_arg()])
        .env("PROJ_HOME", &f.home)
        .current_dir(&f.base)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let group = Pid::from_child(&shell);
    let mut out = BufReader::new(shell.stdout.take().unwrap());
    let mut said = String::new();
    loop {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "{said}");
        said.push_str(&line);
        if line.starts_with("done ") {
            break;
        }
    }
    assert!(said.ends_with("done 0\n"), "{said}");
    let record = said
        .lines()
        .find(|l| l.starts_with("session "))
        .unwrap_or_else(|| panic!("{said}"));
    assert_eq!(field(record, "role"), Some("host"), "{record}");
    assert_eq!(field(record, "detached"), Some("true"), "{record}");
    assert!(field(record, "log").is_some(), "{record}");
    let pid: i32 = field(record, "pid").unwrap().parse().unwrap();
    let host = Pid::from_raw(pid).unwrap();
    assert_ne!(getpgid(Some(host)).unwrap(), group);

    kill_process_group(group, Signal::KILL).unwrap();
    shell.wait().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut rest = Vec::new();
        let _ = out.read_to_end(&mut rest);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the host holds the caller's pipe");
    TcpStream::connect(&listen).expect("the host still listens");

    let again = f.proj(&["host", "--detach", f.root_arg()]);
    assert!(again.status.success(), "{}", text(&again));
    assert!(
        text(&again).contains(&format!(" pid={pid} ")),
        "{}",
        text(&again)
    );
    let second = f.proj(&["host", "--listen", "127.0.0.1:0", "--no-mdns", f.root_arg()]);
    assert!(
        !second.status.success() && text(&second).contains("already running"),
        "{}",
        text(&second)
    );
    let logs = f.proj(&["logs", f.root_arg()]);
    assert!(
        logs.status.success() && text(&logs).contains("session role=host"),
        "{}",
        text(&logs)
    );

    let stop = f.proj(&["stop", f.root_arg()]);
    assert!(
        stop.status.success() && text(&stop).contains("stopped the host"),
        "{}",
        text(&stop)
    );
    let until = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(&listen).is_ok() {
        assert!(Instant::now() < until, "the stopped host still listens");
        thread::sleep(Duration::from_millis(50));
    }
    let ended = f.proj(&["logs", f.root_arg()]);
    assert!(
        text(&ended).contains("session role=host"),
        "the log outlives the host: {}",
        text(&ended)
    );
}

#[test]
fn stopping_and_answering_with_json_print_one_object() {
    let f = Fixture::new("json");
    let listen = format!("127.0.0.1:{}", free_port());
    let up = f.proj(&[
        "host",
        "--detach",
        "--listen",
        &listen,
        "--no-mdns",
        f.root_arg(),
    ]);
    assert!(up.status.success(), "{}", text(&up));
    let object = |o: &Output| -> serde_json::Value {
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(o)))
    };

    let gone = f.proj(&["accept", "pair-9-none", "--json"]);
    assert_eq!(gone.status.code(), Some(6), "{}", text(&gone));
    assert_eq!(object(&gone)["error"]["code"], "not_found");

    let stop = f.proj(&["stop", f.root_arg(), "--json"]);
    assert!(stop.status.success(), "{}", text(&stop));
    let v = object(&stop);
    assert_eq!(v["root"], f.root_arg());
    assert_eq!(v["kept"], false);
    assert_eq!(v["stopped"], true);
    assert!(v["project"].is_string() && v["pid"].is_u64(), "{v}");
}

#[test]
fn hosting_a_root_that_is_hosted_registers_nothing() {
    let f = Fixture::new("order");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    Account {
        url: format!("http://{}", server.local_addr().unwrap()),
        machine_id: "m1".into(),
        token: "tok".into(),
        email: String::new(),
        user_id: "u1".into(),
    }
    .save(&Dirs::under(&f.home))
    .unwrap();
    let listen = format!("127.0.0.1:{}", free_port());
    let first = f.proj(&[
        "host",
        "--detach",
        "--listen",
        &listen,
        "--no-mdns",
        f.root_arg(),
    ]);
    assert!(first.status.success(), "{}", text(&first));

    let cloud = f.proj(&["host", "--cloud", "web", f.root_arg()]);
    assert!(
        !cloud.status.success() && text(&cloud).contains("already running"),
        "{}",
        text(&cloud)
    );
    let detached = f.proj(&["host", "--cloud", "web", "--detach", f.root_arg()]);
    assert!(
        detached.status.success() && text(&detached).contains("session role=host"),
        "{}",
        text(&detached)
    );
    let asked = server.accept();
    assert!(
        asked.is_err(),
        "the proj server was asked for something: {asked:?}"
    );
}
