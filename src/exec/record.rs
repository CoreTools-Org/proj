// a durable record of each running job in <audit dir>/jobs, so a node that died without ending its jobs
// ends what is left of them, and logs their exit, when a node starts again
use super::{
    audit::{self, Audit, Event, ExitLog, Held, Kind, Side},
    now_ms,
};
use crate::{
    config,
    sys::{
        private,
        proc::{self, Ended, Group, Proc},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const DIR: &str = "jobs";
// the exit reason the audit log gives a job its node died under
pub const NODE_CRASH: &str = "node-crash";
const LOCK_FILE: &str = ".lock";
const EXT: &str = ".job";
const READ_MAX: u64 = 64 << 10;
// a temp file this old was left by a write that never finished
const TEMP_STALE: Duration = Duration::from_secs(60);

// the node process that ran a job, told apart from a later process with its pid by when it started
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: u32,
    pub start: Option<u64>,
}

impl Owner {
    pub fn me() -> Self {
        let pid = std::process::id();
        Self {
            pid,
            start: proc::start_time(pid),
        }
    }

    fn gone(&self) -> bool {
        match proc::start_time(self.pid) {
            Some(now) => Some(now) != self.start,
            None => Group::from_pid(self.pid, false).is_none_or(|g| !g.alive()),
        }
    }
}

// one running job; the leader leads its own session (a job object on windows), so its pid and start
// time name everything the job started
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub job: u64,
    pub key: [u8; 32],
    pub name: String,
    pub argv: Vec<String>,
    pub shell: Option<String>,
    pub digest: Option<String>,
    pub cwd: String,
    pub pid: u32,
    pub start: Option<u64>,
    pub boot: Option<String>,
    pub started_ms: u64,
    pub node: Owner,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    // jobs whose node had died, each now logged as ended
    pub ended: usize,
    // of those, the ones that still had processes to end
    pub killed: usize,
    // and the ones whose processes could not be told apart from others, so were left alone
    pub skipped: usize,
    pub corrupt: usize,
}

fn file_name(job: u64) -> String {
    format!("{}{EXT}", audit::job_id(job))
}

pub fn dir_of(audit: &Audit) -> PathBuf {
    audit.dir().join(DIR)
}

#[derive(Debug)]
pub struct Records {
    dir: PathBuf,
    owner: Owner,
    boot: Option<String>,
}

impl Records {
    pub fn open(dir: PathBuf, owner: Owner) -> io::Result<Self> {
        private::ensure_dir(&dir)?;
        Ok(Self {
            dir,
            owner,
            boot: proc::boot_id(),
        })
    }

    // written and synced before the job is reported started; the command is kept as the audit log
    // keeps a refused one, a prefix and the digest of the whole
    #[allow(clippy::too_many_arguments)]
    pub fn write(
        &self,
        job: u64,
        key: &[u8; 32],
        name: &str,
        argv: &[String],
        shell: Option<&str>,
        cwd: &str,
        pid: u32,
        started_ms: u64,
    ) -> io::Result<()> {
        let mut cmd = Event::new(Kind::Exit, Side::Target, key, name);
        cmd.refused_cmd(argv, shell);
        let r = Record {
            job,
            key: *key,
            name: name.to_owned(),
            argv: cmd.argv,
            shell: cmd.shell,
            digest: cmd.digest,
            cwd: cwd.to_owned(),
            pid,
            start: proc::start_time(pid),
            boot: self.boot.clone(),
            started_ms,
            node: self.owner,
        };
        let body = serde_json::to_vec(&r).map_err(io::Error::other)?;
        config::write_private(&self.dir, &file_name(job), &body)
    }

    // marks the node as alive for the job now; see `end`
    pub fn touch(&self, job: u64) -> io::Result<()> {
        let mut o = fs::OpenOptions::new();
        o.append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW);
        o.open(self.dir.join(file_name(job)))?
            .set_modified(SystemTime::now())
    }

    pub fn remove(&self, job: u64) -> io::Result<()> {
        match fs::remove_file(self.dir.join(file_name(job))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn read(p: &Path) -> io::Result<Record> {
    let body = config::read_private(p, READ_MAX)?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn stale_temp(name: &str, p: &Path) -> bool {
    name.starts_with('.')
        && name.ends_with(".tmp")
        && fs::symlink_metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= TEMP_STALE)
}

// the job's own processes are ended only while the boot and every start time still match
// the record's modification time is the last moment its node was known to run
fn end(r: &Record, alive: Option<SystemTime>) -> Ended {
    let same_boot = match (&r.boot, proc::boot_id()) {
        (Some(was), Some(now)) => *was == now,
        _ => true,
    };
    match r.start {
        Some(start) if same_boot => proc::end_recorded(Proc { pid: r.pid, start }, alive),
        _ => Ended::NotOurs,
    }
}

fn exit_event(r: &Record, ended: Ended) -> Event {
    let mut ev = Event::new(Kind::Exit, Side::Target, &r.key, &r.name);
    ev.job = Some(audit::job_id(r.job));
    ev.started_ms = Some(r.started_ms);
    ev.argv = r.argv.clone();
    ev.shell = r.shell.clone();
    ev.digest = r.digest.clone();
    ev.cwd = Some(r.cwd.clone());
    ev.reason = Some(
        match ended {
            Ended::Signalled => {
                "the node stopped without ending the job; it was ended when a node started again"
            }
            Ended::Gone => {
                "the node stopped without ending the job; it had ended before a node started again"
            }
            Ended::NotOurs => {
                "the node stopped without ending the job; nothing was signalled because the boot or \
                 the leader's start time no longer matches, so it may still be running"
            }
        }
        .into(),
    );
    ev.exit = Some(ExitLog {
        code: None,
        signal: None,
        reason: NODE_CRASH.into(),
        ended_ms: now_ms(),
    });
    ev
}

// an unreadable record is removed; the log keeps its name and why
fn corrupt_event(name: &str, e: &io::Error) -> Event {
    let mut ev = Event::new(Kind::Exit, Side::Target, &[0; 32], "");
    ev.key.clear();
    ev.job = name.strip_suffix(EXT).map(str::to_owned);
    ev.reason = Some(format!(
        "the record of a job whose node stopped could not be read and was removed: {e}"
    ));
    ev.exit = Some(ExitLog {
        code: None,
        signal: None,
        reason: NODE_CRASH.into(),
        ended_ms: now_ms(),
    });
    ev
}

// run when a node starts: every record whose node process is gone has what is left of its job ended
// and an exit logged, then is removed. records of live nodes sharing the directory are left alone
pub fn recover(audit: &Audit) -> io::Result<Recovered> {
    let dir = dir_of(audit);
    private::ensure_dir(&dir)?;
    let lock = audit::ensure_private(&dir.join(LOCK_FILE))?;
    let _held = Held::take(&lock);
    let mut out = Recovered::default();
    for e in fs::read_dir(&dir)?.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let p = dir.join(&name);
        if stale_temp(&name, &p) {
            let _ = fs::remove_file(&p);
            continue;
        }
        if !name.ends_with(EXT) || name.starts_with('.') {
            continue;
        }
        let r = match read(&p) {
            Ok(r) => r,
            Err(err) => {
                let _ = fs::remove_file(&p);
                let _ = audit.append(&corrupt_event(&name, &err));
                out.corrupt += 1;
                continue;
            }
        };
        if !r.node.gone() {
            continue;
        }
        let alive = fs::symlink_metadata(&p).and_then(|m| m.modified()).ok();
        let ended = end(&r, alive);
        // kept for the next start when the exit cannot be logged or the record not removed
        if audit.append(&exit_event(&r, ended)).is_err() || fs::remove_file(&p).is_err() {
            continue;
        }
        out.ended += 1;
        out.killed += usize::from(ended == Ended::Signalled);
        out.skipped += usize::from(ended == Ended::NotOurs);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn scratch(tag: &str) -> PathBuf {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).unwrap();
        let d = std::env::temp_dir().join(format!(
            "proj-record-{tag}-{}-{:x}",
            std::process::id(),
            u64::from_le_bytes(b)
        ));
        private::ensure_dir(&d).unwrap();
        d
    }

    // this process under a start time it never had, as a node that has since died looks
    pub(crate) fn dead_owner() -> Owner {
        let me = Owner::me();
        Owner {
            pid: me.pid,
            start: Some(me.start.map_or(1, |s| s ^ 1)),
        }
    }

    fn exits(a: &Audit) -> Vec<Event> {
        a.tail(usize::MAX)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == Kind::Exit)
            .collect()
    }

    #[test]
    fn a_corrupt_record_is_removed_and_logged_and_recovery_goes_on() {
        let root = scratch("corrupt");
        let a = Audit::open(&root.join("audit")).unwrap();
        let recs = Records::open(dir_of(&a), dead_owner()).unwrap();
        let bad = file_name(0xfeed);
        config::write_private(&recs.dir, &bad, b"{not json").unwrap();
        let got = recover(&a).unwrap();
        assert_eq!((got.corrupt, got.ended), (1, 0));
        assert!(!recs.dir.join(&bad).exists());
        let ev = exits(&a);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].job.as_deref(), Some(audit::job_id(0xfeed).as_str()));
        assert_eq!(ev[0].exit.as_ref().unwrap().reason, NODE_CRASH);
        assert_eq!(recover(&a).unwrap(), Recovered::default());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_record_of_a_live_node_is_left_alone() {
        let root = scratch("live");
        let a = Audit::open(&root.join("audit")).unwrap();
        let recs = Records::open(dir_of(&a), Owner::me()).unwrap();
        let pid = std::process::id();
        recs.write(
            7,
            &[3; 32],
            "laptop",
            &["x".into()],
            None,
            "",
            pid,
            now_ms(),
        )
        .unwrap();
        assert_eq!(recover(&a).unwrap(), Recovered::default());
        assert!(recs.dir.join(file_name(7)).exists());
        assert!(exits(&a).is_empty());
        recs.remove(7).unwrap();
        assert!(!recs.dir.join(file_name(7)).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use crate::sys::proc::{Confine, confine};
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command, Stdio},
            time::Instant,
        };

        // a session leader of its own, as a job is, running `script`; its stdin and stdout are piped
        fn leader(script: &str) -> Child {
            let mut c = Command::new("/bin/sh");
            c.arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            confine(&mut c, Confine::default());
            c.spawn().unwrap()
        }

        fn first_pid(c: &mut Child) -> u32 {
            let mut line = String::new();
            BufReader::new(c.stdout.as_mut().unwrap())
                .read_line(&mut line)
                .unwrap();
            line.trim().parse().unwrap()
        }

        fn ended(p: Proc) -> bool {
            let until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < until {
                if proc::start_time(p.pid) != Some(p.start) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }

        fn seen(pid: u32) -> Proc {
            Proc {
                pid,
                start: proc::start_time(pid).unwrap(),
            }
        }

        fn reason(a: &Audit) -> String {
            exits(a).last().unwrap().reason.clone().unwrap()
        }

        // only ever a process this test started
        fn kill(pid: u32) {
            let _ = rustix::process::kill_process(
                rustix::process::Pid::from_raw(pid as i32).unwrap(),
                rustix::process::Signal::KILL,
            );
        }

        fn note(recs: &Records, job: u64, pid: u32) {
            recs.write(
                job,
                &[9; 32],
                "laptop",
                &[],
                Some("sleep 600 & sleep 600"),
                "crates/x",
                pid,
                now_ms(),
            )
            .unwrap();
        }

        #[test]
        fn a_job_whose_node_died_is_ended_whole_and_its_exit_logged() {
            let root = scratch("crash");
            let a = Audit::open(&root.join("audit")).unwrap();
            let recs = Records::open(dir_of(&a), dead_owner()).unwrap();
            let mut lead = leader("sleep 600 & echo $!; exec sleep 600");
            let bg = seen(first_pid(&mut lead));
            note(&recs, 0xabc, lead.id());
            let got = recover(&a).unwrap();
            assert_eq!((got.ended, got.killed), (1, 1));
            lead.wait().unwrap();
            assert!(ended(bg), "the job's background process outlived recovery");
            assert!(!recs.dir.join(file_name(0xabc)).exists());
            let ev = exits(&a);
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].exit.as_ref().unwrap().reason, NODE_CRASH);
            assert_eq!(ev[0].job.as_deref(), Some(audit::job_id(0xabc).as_str()));
            assert_eq!(ev[0].key, crate::crypto::trust::hex(&[9; 32]));
            assert_eq!(ev[0].shell.as_deref(), Some("sleep 600 & sleep 600"));
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn what_outlived_a_dead_leader_is_found_by_its_session_and_ended() {
            let root = scratch("orphan");
            let a = Audit::open(&root.join("audit")).unwrap();
            let recs = Records::open(dir_of(&a), dead_owner()).unwrap();
            let mut lead = leader("sleep 600 & echo $!; read x");
            let bg = seen(first_pid(&mut lead));
            let pid = lead.id();
            note(&recs, 0xdef, pid);
            drop(lead.stdin.take());
            lead.wait().unwrap();
            assert_eq!(proc::start_time(bg.pid), Some(bg.start));
            let got = recover(&a).unwrap();
            assert_eq!((got.ended, got.killed), (1, 1));
            assert!(ended(bg), "an orphan of the job outlived recovery");
            assert!(reason(&a).contains("it was ended when"), "{}", reason(&a));
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn a_session_member_that_started_after_the_node_was_last_alive_is_left_alone() {
            let root = scratch("late");
            let a = Audit::open(&root.join("audit")).unwrap();
            let recs = Records::open(dir_of(&a), dead_owner()).unwrap();
            let mut lead = leader("read x; sleep 600 & echo $!");
            note(&recs, 0x1a7e, lead.id());
            let old = SystemTime::now() - Duration::from_secs(30);
            fs::File::options()
                .append(true)
                .open(recs.dir.join(file_name(0x1a7e)))
                .unwrap()
                .set_modified(old)
                .unwrap();
            drop(lead.stdin.take());
            let late = seen(first_pid(&mut lead));
            lead.wait().unwrap();
            let got = recover(&a).unwrap();
            assert_eq!((got.ended, got.killed, got.skipped), (1, 0, 0));
            assert_eq!(proc::start_time(late.pid), Some(late.start));
            assert!(reason(&a).contains("it had ended before"), "{}", reason(&a));
            kill(late.pid);
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn the_node_touching_a_record_moves_its_last_sign_of_life() {
            let root = scratch("touch");
            let a = Audit::open(&root.join("audit")).unwrap();
            let recs = Records::open(dir_of(&a), Owner::me()).unwrap();
            note(&recs, 0x70c, std::process::id());
            let p = recs.dir.join(file_name(0x70c));
            let old = SystemTime::now() - Duration::from_secs(30);
            fs::File::options()
                .append(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
            recs.touch(0x70c).unwrap();
            let now = fs::metadata(&p).unwrap().modified().unwrap();
            assert!(now > old + Duration::from_secs(20));
            assert_eq!(read(&p).unwrap().job, 0x70c);
            fs::remove_dir_all(&root).unwrap();
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        #[test]
        fn another_boot_is_skipped_and_logged_as_possibly_running_not_as_ended() {
            assert!(
                proc::boot_id().is_some(),
                "this platform reports no boot id"
            );
            let root = scratch("boot");
            let a = Audit::open(&root.join("audit")).unwrap();
            let recs = Records::open(dir_of(&a), dead_owner()).unwrap();
            let mut lead = leader("exec sleep 600");
            let me = seen(lead.id());
            note(&recs, 0xb007, lead.id());
            let mut r = read(&recs.dir.join(file_name(0xb007))).unwrap();
            r.boot = Some("another boot".into());
            config::write_private(
                &recs.dir,
                &file_name(0xb007),
                &serde_json::to_vec(&r).unwrap(),
            )
            .unwrap();
            let got = recover(&a).unwrap();
            assert_eq!((got.ended, got.killed, got.skipped), (1, 0, 1));
            assert_eq!(proc::start_time(me.pid), Some(me.start));
            assert!(
                reason(&a).contains("may still be running"),
                "{}",
                reason(&a)
            );
            kill(me.pid);
            lead.wait().unwrap();
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn a_pid_that_now_names_another_process_is_never_signalled() {
            let root = scratch("reuse");
            let a = Audit::open(&root.join("audit")).unwrap();
            let recs = Records::open(dir_of(&a), dead_owner()).unwrap();
            let mut lead = leader("sleep 600 & echo $!; exec sleep 600");
            let bg = seen(first_pid(&mut lead));
            let me = seen(lead.id());
            note(&recs, 0x123, lead.id());
            let p = recs.dir.join(file_name(0x123));
            let mut r = read(&p).unwrap();
            r.start = Some(me.start ^ 1);
            config::write_private(
                &recs.dir,
                &file_name(0x123),
                &serde_json::to_vec(&r).unwrap(),
            )
            .unwrap();
            let got = recover(&a).unwrap();
            assert_eq!((got.ended, got.killed, got.skipped), (1, 0, 1));
            assert!(
                reason(&a).contains("may still be running"),
                "{}",
                reason(&a)
            );
            assert_eq!(proc::start_time(me.pid), Some(me.start));
            assert_eq!(proc::start_time(bg.pid), Some(bg.start));
            assert!(lead.try_wait().unwrap().is_none());
            let ev = exits(&a);
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].exit.as_ref().unwrap().reason, NODE_CRASH);
            for pid in [bg.pid, me.pid] {
                kill(pid);
            }
            lead.wait().unwrap();
            fs::remove_dir_all(&root).unwrap();
        }
    }
}
