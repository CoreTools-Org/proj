// `proj run` with pipes instead of a terminal: the command's bytes and exit status come through untouched

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn home(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("proj-run-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

// an isolated proj identity, so no test can reach the developer's account or build cache
fn proj(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_proj"));
    c.arg("run")
        .args(args)
        .env("PROJ_HOME", home.join("proj-home"))
        .current_dir(home);
    c
}

fn sh(home: &Path, script: &str) -> Command {
    proj(home, &["sh", "-c", script])
}

#[test]
fn exit_codes_pass_through_exactly() {
    let h = home("codes");
    for code in [0, 1, 2, 42, 127, 255] {
        let st = sh(&h, &format!("exit {code}")).status().unwrap();
        assert_eq!(st.code(), Some(code), "exit {code}");
    }
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn a_command_killed_by_a_signal_exits_128_plus_the_signal() {
    let h = home("signal");
    let st = sh(&h, "kill -9 $$").status().unwrap();
    assert_eq!(st.code(), Some(137));
    let st = sh(&h, "kill -TERM $$").status().unwrap();
    assert_eq!(st.code(), Some(143));
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn stdout_and_stderr_are_byte_for_byte_what_the_command_wrote() {
    let h = home("bytes");
    let script = r"printf 'a\r\nb\033[31mred\033[0m\n\000bin\377\n'; printf 'err\r' >&2; printf 'tail without newline'";
    let direct = Command::new("sh").arg("-c").arg(script).output().unwrap();
    let wrapped = sh(&h, script).output().unwrap();
    assert_eq!(wrapped.stdout, direct.stdout);
    assert_eq!(wrapped.stderr, direct.stderr);
    assert!(
        wrapped.stdout.contains(&0u8)
            && wrapped.stdout.contains(&0xffu8)
            && wrapped.stdout.contains(&0x1bu8)
    );
    assert_eq!(wrapped.status.code(), direct.status.code());
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn large_output_is_not_truncated_or_reordered() {
    let h = home("large");
    let script = "i=0; while [ $i -lt 20000 ]; do echo \"line $i\"; i=$((i+1)); done";
    let direct = Command::new("sh").arg("-c").arg(script).output().unwrap();
    let wrapped = sh(&h, script).output().unwrap();
    assert_eq!(wrapped.stdout.len(), direct.stdout.len());
    assert_eq!(wrapped.stdout, direct.stdout);
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn stdin_reaches_the_command() {
    let h = home("stdin");
    let mut child = proj(&h, &["cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello\nworld\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.stdout, b"hello\nworld\n");
    assert_eq!(out.status.code(), Some(0));
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn the_environment_and_working_directory_are_the_callers() {
    let h = home("env");
    fs::write(h.join("marker"), "x").unwrap();
    let out = sh(&h, "printf \"$FROM_TEST\"; ls marker >/dev/null")
        .env("FROM_TEST", "set-by-test")
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"set-by-test");
    assert_eq!(out.status.code(), Some(0));
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn a_missing_command_exits_127_and_a_data_file_exits_126() {
    let h = home("spawn");
    let st = proj(&h, &["/definitely/not/a/command"])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(127));
    fs::write(h.join("data"), "not a program").unwrap();
    let st = proj(&h, &["./data"])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(126));
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn a_command_with_hyphen_arguments_gets_them_verbatim() {
    let h = home("args");
    let out = proj(&h, &["printf", "%s|%s|%s", "-n", "--flag", "a b"])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"-n|--flag|a b");
    let _ = fs::remove_dir_all(&h);
}

#[test]
fn sigterm_sent_to_proj_stops_the_command_and_the_exit_code_says_so() {
    let h = home("term");
    let mut child = sh(&h, "echo ready; exec sleep 30")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    // the handler is installed right after the command starts
    std::thread::sleep(Duration::from_millis(300));
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "proj did not stop the command"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        st.code(),
        Some(143),
        "proj must outlive the signal to report the command's status: {:?}",
        st.signal()
    );
    let _ = fs::remove_dir_all(&h);
}
