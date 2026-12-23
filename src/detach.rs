// `proj host --detach`: the session runs in a process of its own. the caller starts a short-lived
// launcher, the launcher starts the session and exits, and the session reports through a file once it is up
use crate::{
    cli::EXIT_FAIL,
    cloud::uplink,
    config::{self, Dirs},
    ctl::{self, CtlReq, SessionReq},
    sys::{self, ipc},
};
use std::{
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

pub const LOG_NAME: &str = "host.log";
pub const LAUNCH_FLAG: &str = "--detach-launch=";
const SESSION_FLAG: &str = "--detached=";
const LOG_CAP: u64 = 4 << 20;
const LOG_CHECK: Duration = Duration::from_secs(2);
const LOG_HEAD: u64 = 4 << 10;
const SEEN: usize = 256;
const POLL: Duration = Duration::from_millis(50);
const REPORT_MAX: u64 = 64 << 10;
const REPORT_TRIES: u32 = 30;
const REPORT_PAUSE: Duration = Duration::from_millis(100);
// polls between two questions to the session itself
const ASK_POLLS: u32 = 20;

pub fn log_path(dirs: &Dirs, root: &Path) -> PathBuf {
    dirs.project_dir(root).join(LOG_NAME)
}

// the control socket of the host that serves `root` on this machine, if one does
pub fn running_at(dirs: &Dirs, root: &Path) -> io::Result<Option<PathBuf>> {
    Ok(dirs
        .ctl_socket_candidates("host", &config::path_id(root))?
        .into_iter()
        .find(|p| ipc::connect(p).is_ok()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    // the session record of the host that is up
    Ready(String),
    Failed { code: u8, msg: String },
}

fn parse_outcome(text: &str) -> Option<Outcome> {
    let (head, rest) = text.split_once('\n')?;
    if head == "ready" {
        return Some(Outcome::Ready(rest.trim_end().to_owned()));
    }
    Some(Outcome::Failed {
        code: head.strip_prefix("failed ")?.parse().ok()?,
        msg: rest.to_owned(),
    })
}

fn read_outcome(report: &Path) -> Option<Outcome> {
    let raw = config::read_private(report, REPORT_MAX).ok()?;
    parse_outcome(&String::from_utf8_lossy(&raw))
}

// the session's end of the report; only the first word counts
pub struct Report {
    path: PathBuf,
    sent: AtomicBool,
}

impl Report {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            sent: AtomicBool::new(false),
        }
    }

    pub fn log(&self) -> PathBuf {
        self.path.with_file_name(LOG_NAME)
    }

    pub fn ready(&self, record: &str) {
        self.send(&format!("ready\n{record}\n"));
    }

    pub fn failed(&self, code: u8, msg: &str) {
        self.send(&format!("failed {code}\n{msg}"));
    }

    fn send(&self, text: &str) {
        if self.sent.swap(true, Ordering::AcqRel) {
            return;
        }
        let (Some(dir), Some(name)) = (
            self.path.parent(),
            self.path.file_name().and_then(|n| n.to_str()),
        ) else {
            return;
        };
        // a disk that is full for a moment must not leave the caller waiting
        let mut tries = 0;
        while let Err(e) = config::write_private(dir, name, text.as_bytes()) {
            tries += 1;
            if tries == REPORT_TRIES {
                let _ = writeln!(io::stderr(), "proj: cannot report to the caller: {e}");
                return;
            }
            thread::sleep(REPORT_PAUSE);
        }
    }
}

// the record of the session `pid`, asked from the session itself, once it is up
fn up_record(sockets: &[PathBuf], pid: u32) -> Option<String> {
    let pid = format!("pid={pid}");
    sockets.iter().find_map(|sock| {
        let status = ctl::request(sock, &CtlReq::Status).ok()?;
        let line = status.lines().next()?;
        let has = |want: &str| line.split(' ').any(|f| f == want);
        let up = line.starts_with("session ")
            && has(&pid)
            && has("detached=true")
            && ctl::request_session(sock, &SessionReq::Up).is_ok_and(|r| r == "up\n");
        up.then(|| line.to_owned())
    })
}

// `born` is the start time of `pid`, which tells it from a later process given the same number. the report
// may never be written, so the session is asked too
fn wait(report: &Path, pid: u32, born: Option<u64>, sockets: &[PathBuf]) -> Outcome {
    let mut until_ask = ASK_POLLS;
    loop {
        // asked first, so a report written just before an exit is never missed
        let alive =
            sys::detach::alive(pid) && born.is_none_or(|b| sys::proc::start_time(pid) == Some(b));
        if let Some(o) = read_outcome(report) {
            return o;
        }
        if !alive {
            return Outcome::Failed {
                code: EXIT_FAIL,
                msg: format!(
                    "the detached host ended before it was ready; see {}",
                    report.with_file_name(LOG_NAME).display()
                ),
            };
        }
        until_ask -= 1;
        if until_ask == 0 {
            until_ask = ASK_POLLS;
            if let Some(record) = up_record(sockets, pid) {
                return Outcome::Ready(record);
            }
        }
        thread::sleep(POLL);
    }
}

// runs the launcher with `args`, which carry LAUNCH_FLAG for `report`, then waits for the session's
// word, from the report or from one of `sockets`. the second value is what the launcher had to warn about
pub fn start(
    report: &Path,
    args: &[OsString],
    sockets: &[PathBuf],
) -> io::Result<(Outcome, Option<String>)> {
    sys::detach::keep_own_handles();
    let out = Command::new(env::current_exe()?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let pid = String::from_utf8_lossy(&out.stdout).trim().parse::<u32>();
    let (true, Ok(pid)) = (out.status.success(), pid) else {
        return Err(io::Error::other(format!(
            "cannot start the detached host: {said}"
        )));
    };
    let outcome = wait(report, pid, sys::proc::start_time(pid), sockets);
    let _ = fs::remove_file(report);
    Ok((outcome, (!said.is_empty()).then_some(said)))
}

// the launcher: the same command line, as the session, in a session and process group of its own
pub fn launch(report: &Path) -> io::Result<()> {
    sys::detach::keep_own_handles();
    sys::detach::new_session()?;
    let log = report.with_file_name(LOG_NAME);
    trim_log(&log, LOG_CAP)?;
    let out = open_log(&log)?;
    let mut from = OsString::from(LAUNCH_FLAG);
    from.push(report);
    let mut to = OsString::from(SESSION_FLAG);
    to.push(report);
    let mut cmd = Command::new(env::current_exe()?);
    cmd.args(
        env::args_os()
            .skip(1)
            .map(|a| if a == from { to.clone() } else { a }),
    )
    .stdin(Stdio::null())
    .stdout(out.try_clone()?)
    .stderr(out);
    let (pid, apart) = sys::detach::spawn_outliving(&mut cmd)?;
    println!("{pid}");
    if !apart {
        eprintln!("the detached host stays in the caller's job and ends if that job is closed");
    }
    Ok(())
}

fn open_log(log: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.append(true).create(true);
    sys::private_mode(&mut o).open(log)
}

// the lock beside a log: exclusive while it is rewritten, shared while it is followed, so a follower never
// sees it half written
fn log_lock(log: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    sys::private_mode(&mut o).open(log.with_extension("log.lock"))
}

// past `cap` the log keeps its first session record and the newest half
pub fn trim_log(log: &Path, cap: u64) -> io::Result<()> {
    if fs::metadata(log).map_or(true, |m| m.len() <= cap) {
        return Ok(());
    }
    let held = log_lock(log)?;
    held.lock()?;
    let mut f = match OpenOptions::new().read(true).write(true).open(log) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if f.metadata()?.len() <= cap {
        return Ok(());
    }
    let mut head = Vec::new();
    (&mut f)
        .take(LOG_HEAD.min(cap / 4))
        .read_to_end(&mut head)?;
    let header = head
        .split_inclusive(|b| *b == b'\n')
        .find(|l| l.starts_with(b"session ") && l.ends_with(b"\n"))
        .unwrap_or_default();
    f.seek(SeekFrom::End(-i64::try_from(cap / 2).unwrap_or(i64::MAX)))?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail)?;
    let cut = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
    f.set_len(0)?;
    f.rewind()?;
    f.write_all(header)?;
    f.write_all(&tail[cut..])
}

// the session writes its log through stdout and stderr, so both are held while it is rewritten
fn trim_under_writers(log: &Path, cap: u64) -> io::Result<()> {
    if fs::metadata(log).map_or(true, |m| m.len() <= cap) {
        return Ok(());
    }
    let _out = io::stdout().lock();
    let _err = io::stderr().lock();
    trim_log(log, cap)
}

// keeps the session's own log under its cap for as long as the process runs
pub fn watch_log(log: PathBuf) -> io::Result<()> {
    thread::Builder::new()
        .name("proj-log".into())
        .spawn(move || {
            loop {
                thread::sleep(LOG_CHECK);
                let _ = trim_under_writers(&log, LOG_CAP);
            }
        })?;
    Ok(())
}

// reads a log as it grows, across the trims that rewrite it
pub struct Follower {
    path: PathBuf,
    pos: u64,
    // the last bytes handed out, which show whether `pos` still means the same place
    seen: Vec<u8>,
}

impl Follower {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            pos: 0,
            seen: Vec::new(),
        }
    }

    // what was added since the last call, in whole lines unless this is the `last` one
    pub fn read(&mut self, last: bool) -> io::Result<Vec<u8>> {
        let mut f = File::open(&self.path)?;
        // without the lock, as in a directory that cannot be written, the log is read as it is
        let _held = log_lock(&self.path)
            .and_then(|l| l.lock_shared().map(|()| l))
            .ok();
        let mut back = vec![0; self.seen.len()];
        let unchanged = self.pos.checked_sub(back.len() as u64).is_some_and(|at| {
            f.seek(SeekFrom::Start(at)).is_ok()
                && f.read_exact(&mut back).is_ok()
                && back == self.seen
        });
        let from = if unchanged { self.pos } else { 0 };
        f.seek(SeekFrom::Start(from))?;
        let mut new = Vec::new();
        f.read_to_end(&mut new)?;
        let skip = if unchanged || self.seen.is_empty() {
            0
        } else {
            new.windows(self.seen.len())
                .rposition(|w| w == self.seen)
                .map_or_else(
                    // more was trimmed than had been read: all that stays is new, bar the kept record
                    || {
                        new.starts_with(b"session ")
                            .then(|| new.iter().position(|b| *b == b'\n'))
                            .flatten()
                            .map_or(0, |i| i + 1)
                    },
                    |i| i + self.seen.len(),
                )
        };
        let end = if last {
            new.len()
        } else {
            new[skip..]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(skip, |i| skip + i + 1)
        };
        let out = new[skip..end].to_vec();
        self.pos = from + end as u64;
        if !out.is_empty() {
            if !unchanged {
                self.seen.clear();
            }
            self.seen.extend_from_slice(&out);
            let old = self.seen.len().saturating_sub(SEEN);
            self.seen.drain(..old);
        }
        Ok(out)
    }
}

// the project a log's first session record names
fn project_of(log: &Path) -> Option<String> {
    let mut head = Vec::new();
    File::open(log)
        .ok()?
        .take(LOG_HEAD)
        .read_to_end(&mut head)
        .ok()?;
    let text = String::from_utf8_lossy(&head);
    let line = text.lines().find(|l| l.starts_with("session "))?;
    uplink::parse_host(PathBuf::new(), line).map(|h| h.project)
}

// the log an ended host left: by root or project name, else that of the root around `cwd`
pub fn stopped_log(dirs: &Dirs, selector: Option<&str>, cwd: Option<&Path>) -> Option<PathBuf> {
    let there = |p: PathBuf| p.is_file().then_some(p);
    let Some(sel) = selector else {
        return cwd?.ancestors().find_map(|a| there(log_path(dirs, a)));
    };
    if let Ok(root) = sys::paths::canonicalize(Path::new(sel))
        && let Some(log) = there(log_path(dirs, &root))
    {
        return Some(log);
    }
    fs::read_dir(dirs.state.join("projects"))
        .ok()?
        .flatten()
        .map(|e| e.path().join(LOG_NAME))
        .filter(|log| project_of(log).as_deref() == Some(sel))
        .max_by_key(|log| fs::metadata(log).and_then(|m| m.modified()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::relay_host::tests::TmpDir;

    fn append(log: &Path, text: &str) {
        open_log(log).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_log_past_its_cap_keeps_the_session_record_and_the_newest_lines() {
        let d = TmpDir::new();
        let log = d.0.join(LOG_NAME);
        trim_log(&log, 4096).unwrap();
        append(&log, "session role=host project=web root=/r\n");
        for i in 0..1000 {
            append(&log, &format!("notice n={i}\n"));
        }
        trim_log(&log, 4096).unwrap();
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.len() <= 4096, "{}", text.len());
        assert!(
            text.starts_with("session role=host project=web root=/r\nnotice n="),
            "{}",
            &text[..80]
        );
        assert!(text.ends_with("notice n=999\n"));
        trim_log(&log, 4096).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), text, "under the cap");
        assert!(crate::sys::private::is_private(&log));
    }

    #[test]
    fn following_a_log_hands_out_each_line_once_even_across_a_trim() {
        let d = TmpDir::new();
        let log = d.0.join(LOG_NAME);
        for i in 0..600 {
            append(&log, &format!("notice n={i}\n"));
        }
        let mut f = Follower::new(log.clone());
        assert!(f.read(false).unwrap().ends_with(b"notice n=599\n"));
        append(&log, "notice n=600\npart");
        assert_eq!(f.read(false).unwrap(), b"notice n=600\n");
        trim_log(&log, 4096).unwrap();
        append(&log, "ial\n");
        assert_eq!(f.read(false).unwrap(), b"partial\n");
        append(&log, "tail");
        assert_eq!(f.read(false).unwrap(), b"");
        assert_eq!(f.read(true).unwrap(), b"tail");
    }

    #[test]
    fn a_report_is_read_back_and_only_its_first_word_counts() {
        let d = TmpDir::new();
        let path = d.0.join("r.report");
        assert_eq!(read_outcome(&path), None);
        let r = Report::new(path.clone());
        r.failed(4, "no plan\nsubscribe");
        r.ready("session role=host");
        assert_eq!(
            read_outcome(&path),
            Some(Outcome::Failed {
                code: 4,
                msg: "no plan\nsubscribe".into()
            })
        );
        Report::new(path.clone()).ready("session role=host pid=1");
        assert_eq!(
            read_outcome(&path),
            Some(Outcome::Ready("session role=host pid=1".into()))
        );
    }

    #[test]
    fn a_report_that_cannot_be_written_at_once_is_written_when_it_can() {
        let d = TmpDir::new();
        let path = d.0.join("r.report");
        // a directory in the way fails the write as a full disk would
        fs::create_dir(&path).unwrap();
        let clear = {
            let path = path.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                fs::remove_dir(path).unwrap();
            })
        };
        Report::new(path.clone()).ready("session role=host");
        clear.join().unwrap();
        assert_eq!(
            read_outcome(&path),
            Some(Outcome::Ready("session role=host".into()))
        );
    }

    #[test]
    fn a_session_that_cannot_report_is_asked_and_a_reused_pid_is_not_waited_for() {
        let d = TmpDir::new();
        let me = std::process::id();
        let none = d.0.join("none.report");
        let paths = Dirs::under(&d.0)
            .ctl_socket_candidates("host", &config::path_id(&d.0))
            .unwrap();
        let record = format!("session role=host pid={me} detached=true");
        let said = format!("{record}\n");
        let srv = ctl::serve_first(
            &paths,
            ctl::Handler::text(move |_| said.clone()).with_session(|_| "up\n".into()),
        )
        .unwrap();
        let born = sys::proc::start_time(me);
        assert_eq!(wait(&none, me, born, &paths), Outcome::Ready(record));
        // the same number with another start time is another process
        let gone = wait(&none, me, born.map(|b| b + 1), &paths);
        assert!(matches!(gone, Outcome::Failed { .. }), "{gone:?}");
        drop(srv);
    }

    #[test]
    fn a_log_is_not_rewritten_under_a_writer_nor_read_half_written() {
        let d = TmpDir::new();
        let log = d.0.join(LOG_NAME);
        append(&log, "session role=host project=web root=/r\n");
        for i in 0..1000 {
            append(&log, &format!("notice n={i}\n"));
        }
        let whole = fs::metadata(&log).unwrap().len();
        let writing = io::stdout().lock();
        let trim = {
            let log = log.clone();
            thread::spawn(move || trim_under_writers(&log, 4096).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        assert_eq!(fs::metadata(&log).unwrap().len(), whole);
        drop(writing);
        trim.join().unwrap();
        assert!(fs::metadata(&log).unwrap().len() <= 4096);

        let mut f = Follower::new(log.clone());
        f.read(false).unwrap();
        let held = log_lock(&log).unwrap();
        held.lock().unwrap();
        let kept = fs::read(&log).unwrap();
        fs::write(&log, "").unwrap();
        let reading = thread::spawn(move || f.read(false).unwrap());
        thread::sleep(Duration::from_millis(100));
        fs::write(&log, kept).unwrap();
        append(&log, "notice n=1000\n");
        held.unlock().unwrap();
        assert_eq!(reading.join().unwrap(), b"notice n=1000\n");
    }

    #[test]
    fn a_root_is_hosted_only_while_its_control_socket_answers() {
        let d = TmpDir::new();
        let dirs = Dirs::under(&d.0);
        let root = d.0.join("web");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(running_at(&dirs, &root).unwrap(), None);
        let paths = dirs
            .ctl_socket_candidates("host", &config::path_id(&root))
            .unwrap();
        let srv =
            crate::ctl::serve_first(&paths, crate::ctl::Handler::text(|_| "ok\n".into())).unwrap();
        assert!(running_at(&dirs, &root).unwrap().is_some());
        drop(srv);
        assert_eq!(running_at(&dirs, &root).unwrap(), None);
    }

    #[test]
    fn the_log_of_an_ended_host_is_found_by_name_root_or_current_directory() {
        let d = TmpDir::new();
        let dirs = Dirs::under(&d.0);
        let root = d.0.join("web");
        fs::create_dir_all(root.join("src")).unwrap();
        let root = sys::paths::canonicalize(&root).unwrap();
        let log = log_path(&dirs, &root);
        assert_eq!(stopped_log(&dirs, None, Some(&root)), None);
        config::ensure_private_dir(&dirs.project_dir(&root)).unwrap();
        append(&log, "session role=host project=my%20web root=/r\n");
        assert_eq!(
            stopped_log(&dirs, None, Some(&root.join("src"))),
            Some(log.clone())
        );
        assert_eq!(stopped_log(&dirs, Some("my web"), None), Some(log.clone()));
        assert_eq!(stopped_log(&dirs, root.to_str(), None), Some(log.clone()));
        assert_eq!(stopped_log(&dirs, Some("other"), None), None);
    }
}
