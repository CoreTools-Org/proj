use super::GitError;
use crossbeam_channel::{Receiver, bounded};
use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
const OUT_CAP: usize = 64 << 20;
const TERM_GRACE: Duration = Duration::from_secs(3);
const DRAIN_WAIT: Duration = Duration::from_millis(500);
const NAP_MAX: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    // stdout then stderr, trimmed: hooks and git itself use both
    pub fn combined(&self) -> String {
        let (o, e) = (self.out(), self.err());
        let (o, e) = (o.trim(), e.trim());
        match (o.is_empty(), e.is_empty()) {
            (true, _) => e.to_owned(),
            (_, true) => o.to_owned(),
            _ => format!("{o}\n{e}"),
        }
    }
}

type Buf = Arc<Mutex<Vec<u8>>>;

fn drain(r: Option<impl Read + Send + 'static>) -> (Buf, Receiver<()>) {
    let buf: Buf = Arc::default();
    let (tx, rx) = bounded(1);
    match r {
        Some(mut r) => {
            let b = buf.clone();
            thread::spawn(move || {
                let mut chunk = [0u8; 16 * 1024];
                loop {
                    match r.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut g = b.lock().unwrap_or_else(PoisonError::into_inner);
                            let room = OUT_CAP.saturating_sub(g.len());
                            g.extend_from_slice(&chunk[..n.min(room)]);
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = tx.send(());
            });
        }
        None => {
            let _ = tx.send(());
        }
    }
    (buf, rx)
}

fn signal(pid: u32, sig: Signal) {
    if let Some(p) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(p, sig);
    }
}

fn take(buf: &Buf, done: &Receiver<()>) -> Vec<u8> {
    // a daemon that inherited the pipe must not hold the result back
    let _ = done.recv_timeout(DRAIN_WAIT);
    std::mem::take(&mut *buf.lock().unwrap_or_else(PoisonError::into_inner))
}

// runs the command in its own process group; `limit` and `cancel` kill the whole group
pub fn run(
    cmd: &mut Command,
    stdin: Option<Vec<u8>>,
    limit: Option<Duration>,
    cancel: &AtomicBool,
) -> Result<Output, GitError> {
    cmd.process_group(0)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| GitError::Spawn(e.to_string()))?;
    let pid = child.id();
    if let (Some(data), Some(mut si)) = (stdin, child.stdin.take()) {
        thread::spawn(move || {
            let _ = si.write_all(&data);
        });
    }
    let (out, out_done) = drain(child.stdout.take());
    let (err, err_done) = drain(child.stderr.take());
    let start = Instant::now();
    let mut stop: Option<GitError> = None;
    let mut term_at = start;
    let mut killed = false;
    let mut nap = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => return Err(GitError::Spawn(e.to_string())),
        }
        if stop.is_none() {
            if cancel.load(Ordering::Relaxed) {
                stop = Some(GitError::Cancelled);
            } else if limit.is_some_and(|l| start.elapsed() >= l) {
                stop = Some(GitError::Timeout);
            }
            if stop.is_some() {
                signal(pid, Signal::TERM);
                term_at = Instant::now();
            }
        } else if !killed && term_at.elapsed() >= TERM_GRACE {
            signal(pid, Signal::KILL);
            killed = true;
        }
        thread::sleep(nap);
        nap = (nap * 2).min(NAP_MAX);
    };
    if stop.is_some() {
        signal(pid, Signal::KILL);
    }
    let stdout = take(&out, &out_done);
    let stderr = take(&err, &err_done);
    if let Some(e) = stop {
        return Err(e);
    }
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    Ok(Output {
        code,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    #[test]
    fn captures_both_streams_and_the_exit_code() {
        let no = AtomicBool::new(false);
        let o = run(&mut sh("echo out; echo err >&2; exit 3"), None, None, &no).unwrap();
        assert_eq!(o.code, 3);
        assert_eq!(o.out().trim(), "out");
        assert_eq!(o.err().trim(), "err");
        assert_eq!(o.combined(), "out\nerr");
    }

    #[test]
    fn stdin_larger_than_a_pipe_does_not_deadlock() {
        let no = AtomicBool::new(false);
        let data = vec![b'x'; 1 << 20];
        let o = run(&mut sh("cat"), Some(data), None, &no).unwrap();
        assert_eq!(o.stdout.len(), 1 << 20);
    }

    #[test]
    fn a_signal_death_maps_to_128_plus_the_signal() {
        let no = AtomicBool::new(false);
        let o = run(&mut sh("kill -9 $$"), None, None, &no).unwrap();
        assert_eq!(o.code, 137);
    }

    #[test]
    fn cancel_kills_the_whole_group() {
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            c2.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let r = run(&mut sh("sleep 100 & sleep 100"), None, None, &cancel);
        t.join().unwrap();
        assert_eq!(r.unwrap_err(), GitError::Cancelled);
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_read_limit_times_out() {
        let no = AtomicBool::new(false);
        let r = run(
            &mut sh("sleep 100"),
            None,
            Some(Duration::from_millis(100)),
            &no,
        );
        assert_eq!(r.unwrap_err(), GitError::Timeout);
    }

    #[test]
    fn a_missing_program_is_a_spawn_error() {
        let no = AtomicBool::new(false);
        let r = run(&mut Command::new("proj-no-such-program"), None, None, &no);
        assert!(matches!(r, Err(GitError::Spawn(_))));
    }
}
