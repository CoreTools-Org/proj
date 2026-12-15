// a spawned command and everything it starts, signalled as one: a process group on unix, a job object on windows
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::{
    collections::HashSet,
    io,
    process::{Child, Command, ExitStatus},
    sync::Mutex,
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sig {
    Int,
    Term,
    Hup,
    Kill,
    Quit,
    Usr1,
    Usr2,
}

// limits a spawned command runs under; memory is enforced on linux and windows only
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Limits {
    pub cpu_s: Option<u64>,
    pub mem: Option<u64>,
}

pub const MEM_LIMIT: bool = cfg!(any(target_os = "linux", windows));

// which limit, if any, the platform says ended the command
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Cpu,
    Mem,
    // a kill proj did not send and no limit explains, such as the out-of-memory killer
    Killed,
}

// the extra seconds a process that catches sigxcpu gets before the hard limit kills it
#[cfg(unix)]
const CPU_GRACE_S: u64 = 2;

// for a command proj did not signal itself: SIGXCPU, or a SIGKILL once the process had used its cpu
// limit, on unix; any other SIGKILL is a plain kill. windows asks the job's own accounting
pub fn limit_hit(g: &Group, st: &ExitStatus, l: Limits, cpu_used: Option<Duration>) -> Option<Hit> {
    #[cfg(unix)]
    {
        let _ = g;
        let sig = exit_signal(st)?;
        let over = l
            .cpu_s
            .is_some_and(|c| cpu_used.is_some_and(|u| u.as_secs() >= c));
        match sig {
            libc::SIGXCPU if l.cpu_s.is_some() => Some(Hit::Cpu),
            libc::SIGKILL if over => Some(Hit::Cpu),
            libc::SIGKILL => Some(Hit::Killed),
            _ => None,
        }
    }
    #[cfg(windows)]
    {
        let _ = (st, cpu_used);
        g.limit_hit(l)
    }
}

// waits for the child and reports the cpu time it used, where the platform says
pub fn wait_used(child: &mut Child) -> io::Result<(ExitStatus, Option<Duration>)> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let pid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
        let mut status = 0;
        // safety: rusage is a plain c struct, valid when zeroed.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            // safety: status and ru are valid for writes for the duration of the call.
            if unsafe { libc::wait4(pid, &mut status, 0, &mut ru) } == pid {
                break;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        let tv = |t: libc::timeval| {
            Duration::from_secs(u64::try_from(t.tv_sec).unwrap_or(0))
                + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
        };
        Ok((
            ExitStatus::from_raw(status),
            Some(tv(ru.ru_utime) + tv(ru.ru_stime)),
        ))
    }
    #[cfg(windows)]
    {
        Ok((child.wait()?, None))
    }
}

// one process, told apart from a later one that reuses its pid by when it started
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Proc {
    pub pid: u32,
    pub start: u64,
}

// when `pid` started, in the platform's own unit; None where that cannot be read
pub fn start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat_fields(&stat).map(|(_, start)| start)
    }
    #[cfg(target_os = "macos")]
    {
        bsd_info(pid).map(|i| i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec)
    }
    #[cfg(windows)]
    {
        win::created(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}

// which boot of the machine this is, where start times count from boot; None where they do not
pub fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(id.trim().to_owned()).filter(|s| !s.is_empty())
    }
    // kern.boottime moves when the clock is stepped; the boot session uuid does not
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // safety: the name is nul-terminated and buf is writable for len bytes.
        let r = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return None;
        }
        let id = std::ffi::CStr::from_bytes_until_nul(&buf[..len.min(buf.len())])
            .ok()?
            .to_str()
            .ok()?;
        Some(id.trim().to_owned()).filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

// (parent pid, start time) from a /proc/<pid>/stat line
#[cfg(target_os = "linux")]
fn stat_fields(stat: &str) -> Option<(u32, u64)> {
    let f = stat_rest(stat)?;
    Some((f.get(1)?.parse().ok()?, f.get(19)?.parse().ok()?))
}

// the fields after the command name, which may itself hold spaces and parentheses
#[cfg(target_os = "linux")]
fn stat_rest(stat: &str) -> Option<Vec<&str>> {
    Some(stat[stat.rfind(')')? + 1..].split_whitespace().collect())
}

// `t` in the unit start_time uses: clock ticks since boot on linux, microseconds since the epoch on macos
#[cfg(unix)]
fn start_at(t: std::time::SystemTime) -> Option<u64> {
    let since_epoch = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let btime: u64 = stat
            .lines()
            .find_map(|l| l.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()?;
        // safety: sysconf only reads the named setting.
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let ms = u64::try_from(since_epoch.as_millis())
            .ok()?
            .saturating_sub(btime * 1000);
        Some(ms.saturating_mul(hz) / 1000)
    }
    #[cfg(target_os = "macos")]
    {
        u64::try_from(since_epoch.as_micros()).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = since_epoch;
        None
    }
}

// every process in session `sid` that started at `since` or later, and no later than `until` when
// given, other than this one
#[cfg(unix)]
fn in_session(sid: u32, since: u64, until: Option<u64>) -> Vec<Proc> {
    let me = std::process::id();
    #[cfg(target_os = "linux")]
    let all: Vec<Proc> = {
        let Ok(rd) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        rd.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let f = stat_rest(&stat)?;
                let (s, start): (u32, u64) = (f.get(3)?.parse().ok()?, f.get(19)?.parse().ok()?);
                (s == sid).then_some(Proc { pid, start })
            })
            .collect()
    };
    #[cfg(target_os = "macos")]
    let all: Vec<Proc> = all_pids()
        .into_iter()
        .filter(|pid| {
            i32::try_from(*pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .and_then(|p| rustix::process::getsid(Some(p)).ok())
                .is_some_and(|s| u32::try_from(s.as_raw_nonzero().get()) == Ok(sid))
        })
        .filter_map(|pid| start_time(pid).map(|start| Proc { pid, start }))
        .collect();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let all: Vec<Proc> = {
        let _ = sid;
        Vec::new()
    };
    all.into_iter()
        .filter(|p| p.pid != me && p.start >= since && until.is_none_or(|u| p.start <= u))
        .collect()
}

#[cfg(target_os = "macos")]
fn all_pids() -> Vec<u32> {
    let mut cap = 4096usize;
    loop {
        let mut buf: Vec<libc::pid_t> = vec![0; cap];
        let bytes = libc::c_int::try_from(cap * std::mem::size_of::<libc::pid_t>())
            .unwrap_or(libc::c_int::MAX);
        // safety: buf is writable for `bytes` bytes.
        let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
        let Ok(n) = usize::try_from(n) else {
            return Vec::new();
        };
        if n < cap || cap >= 1 << 20 {
            buf.truncate(n.min(cap));
            return buf
                .into_iter()
                .filter_map(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)
                .collect();
        }
        cap *= 4;
    }
}

// what became of a job recorded before a restart
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Signalled,
    // nothing of the job was left to find
    Gone,
    // the pid names a process that cannot be told to be the leader, so nothing was signalled
    NotOurs,
}

// how long after the last sign of its node a process may have started and still be the job's
#[cfg(unix)]
const ALIVE_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

// ends what is left of a job recorded before a restart: its leader while it is still the recorded
// process, and whatever of its session started after it, frozen and swept as a live job's tree is.
// a pid now naming another process is never touched, nor anything in that process's session. once
// the leader is gone its session id may have passed to another process, so only members that
// started by `alive` (the last moment the node was known to run, None when unknown) are taken
pub fn end_recorded(leader: Proc, alive: Option<std::time::SystemTime>) -> Ended {
    #[cfg(unix)]
    {
        let same = start_time(leader.pid) == Some(leader.start);
        let gone = unix::Group::from_pid(leader.pid, false).is_none_or(|g| !g.alive());
        if !same && !gone {
            return Ended::NotOurs;
        }
        let found = if same {
            in_session(leader.pid, leader.start, None)
        } else {
            match alive.and_then(|t| start_at(t + ALIVE_SLACK)) {
                Some(until) => in_session(leader.pid, leader.start, Some(until)),
                None => Vec::new(),
            }
        };
        if !same && found.is_empty() {
            return Ended::Gone;
        }
        let tree = Tree {
            leader,
            seen: Mutex::new(HashSet::new()),
        };
        tree.remember(found);
        tree.kill();
        Ended::Signalled
    }
    #[cfg(windows)]
    {
        let _ = alive;
        match start_time(leader.pid) {
            Some(s) if s == leader.start => {
                if win::Group::from_pid(leader.pid, false).is_some_and(|g| g.kill().is_ok()) {
                    Ended::Signalled
                } else {
                    Ended::Gone
                }
            }
            Some(_) => Ended::NotOurs,
            None if win::Group::from_pid(leader.pid, false).is_some_and(|g| g.alive()) => {
                Ended::NotOurs
            }
            None => Ended::Gone,
        }
    }
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // safety: proc_bsdinfo is a plain c struct, valid when zeroed.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // safety: info is writable for `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (n == size).then_some(info)
}

// the processes on the machine by parent, read once and shared by every job's tree: on linux one pass
// over /proc, on macos each parent's children asked for when needed
pub struct Procs {
    #[cfg(target_os = "linux")]
    by_parent: HashMap<u32, Vec<Proc>>,
}

impl Procs {
    pub fn now() -> Self {
        #[cfg(target_os = "linux")]
        {
            let mut by_parent: HashMap<u32, Vec<Proc>> = HashMap::new();
            if let Ok(rd) = std::fs::read_dir("/proc") {
                for e in rd.flatten() {
                    let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    if let Some((ppid, start)) =
                        std::fs::read_to_string(format!("/proc/{pid}/stat"))
                            .ok()
                            .and_then(|s| stat_fields(&s))
                    {
                        by_parent.entry(ppid).or_default().push(Proc { pid, start });
                    }
                }
            }
            Self { by_parent }
        }
        #[cfg(not(target_os = "linux"))]
        Self {}
    }

    fn children(&self, ppid: u32) -> Vec<Proc> {
        #[cfg(target_os = "linux")]
        {
            self.by_parent.get(&ppid).cloned().unwrap_or_default()
        }
        #[cfg(target_os = "macos")]
        {
            child_pids(ppid)
                .into_iter()
                .filter_map(|pid| start_time(pid).map(|start| Proc { pid, start }))
                .collect()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = ppid;
            Vec::new()
        }
    }

    // every live process below any of `roots`, through parent links; the roots themselves are left out
    pub fn below(&self, roots: &[u32]) -> Vec<Proc> {
        let mut out: Vec<Proc> = Vec::new();
        let mut known: HashSet<u32> = roots.iter().copied().collect();
        let mut parents = roots.to_vec();
        while let Some(p) = parents.pop() {
            for c in self.children(p) {
                if known.insert(c.pid) {
                    out.push(c);
                    parents.push(c.pid);
                }
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
fn child_pids(ppid: u32) -> Vec<u32> {
    let Ok(ppid) = libc::pid_t::try_from(ppid) else {
        return Vec::new();
    };
    let mut cap = 256usize;
    loop {
        let mut buf: Vec<libc::pid_t> = vec![0; cap];
        let bytes = libc::c_int::try_from(cap * std::mem::size_of::<libc::pid_t>())
            .unwrap_or(libc::c_int::MAX);
        // safety: buf is writable for `bytes` bytes.
        let n = unsafe { libc::proc_listchildpids(ppid, buf.as_mut_ptr().cast(), bytes) };
        let Ok(n) = usize::try_from(n) else {
            return Vec::new();
        };
        if n < cap || cap >= 1 << 16 {
            buf.truncate(n.min(cap));
            return buf
                .into_iter()
                .filter_map(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)
                .collect();
        }
        cap *= 4;
    }
}

// `s` to `p` only while the pid still names the process that was seen
#[cfg(unix)]
fn signal_seen(p: Proc, s: rustix::process::Signal) -> bool {
    start_time(p.pid) == Some(p.start)
        && i32::try_from(p.pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| rustix::process::kill_process(pid, s).is_ok())
}

// what a job started, remembered while each process's parent chain still led back to the job, so one
// that left the job's process group (setsid, a daemon's fork) is ended with the job. a process whose
// parent exited before it was seen is reparented away and cannot be found this way
#[derive(Debug)]
pub struct Tree {
    leader: Proc,
    seen: Mutex<HashSet<Proc>>,
}

const TREE_MAX: usize = 4096;
// rounds of stopping what was found and looking below it again before the kill
#[cfg(unix)]
const FREEZE_ROUNDS: usize = 16;

impl Tree {
    // None where the platform cannot tell processes apart over time
    pub fn new(leader: u32) -> Option<Self> {
        Some(Self {
            leader: Proc {
                pid: leader,
                start: start_time(leader)?,
            },
            seen: Mutex::new(HashSet::new()),
        })
    }

    fn leading(&self) -> bool {
        start_time(self.leader.pid) == Some(self.leader.start)
    }

    fn remember(&self, found: impl IntoIterator<Item = Proc>) {
        let mut seen = super::lock(&self.seen);
        for p in found {
            if seen.len() >= TREE_MAX {
                break;
            }
            seen.insert(p);
        }
    }

    // records the processes now below the leader, while it is still the same process
    pub fn track(&self) {
        self.track_in(&Procs::now());
    }

    pub fn track_in(&self, procs: &Procs) {
        if self.leading() {
            self.remember(procs.below(&[self.leader.pid]));
        }
    }

    pub fn len(&self) -> usize {
        super::lock(&self.seen).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // the leader while it is the same process, and every process seen that is still alive
    #[cfg(unix)]
    fn live(&self) -> Vec<Proc> {
        let mut v: Vec<Proc> = super::lock(&self.seen)
            .iter()
            .copied()
            .filter(|p| start_time(p.pid) == Some(p.start))
            .collect();
        if self.leading() {
            v.push(self.leader);
        }
        v
    }

    // `s` to every process seen and every one below the leader or them now that has left the leader's
    // process group, which the group signal does not reach
    pub fn signal(&self, s: Sig) {
        match s {
            Sig::Kill => self.kill(),
            #[cfg(unix)]
            _ => self.signal_around_the_group(s),
            #[cfg(windows)]
            _ => {}
        }
    }

    #[cfg(unix)]
    fn signal_around_the_group(&self, s: Sig) {
        let live = self.live();
        let roots: Vec<u32> = live.iter().map(|p| p.pid).collect();
        self.remember(Procs::now().below(&roots));
        let sig = unix::signal_of(s);
        let in_group = |p: &Proc| {
            i32::try_from(p.pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .and_then(|pid| rustix::process::getpgid(Some(pid)).ok())
                .is_some_and(|g| u32::try_from(g.as_raw_nonzero().get()) == Ok(self.leader.pid))
        };
        let seen: Vec<Proc> = super::lock(&self.seen).iter().copied().collect();
        for p in seen.into_iter().filter(|p| !in_group(p)) {
            signal_seen(p, sig);
        }
    }

    // stops everything known, looks below it again until nothing new turns up, then sigkills it all: a
    // stopped process cannot fork, so what it started while being found is found in the next round
    pub fn kill(&self) {
        #[cfg(unix)]
        {
            use rustix::process::Signal;
            let mut known: HashSet<Proc> = self.live().into_iter().collect();
            let mut stopped: HashSet<Proc> = HashSet::new();
            for _ in 0..FREEZE_ROUNDS {
                for p in &known {
                    if !stopped.contains(p) && signal_seen(*p, Signal::STOP) {
                        stopped.insert(*p);
                    }
                }
                let roots: Vec<u32> = known.iter().map(|p| p.pid).collect();
                let before = known.len();
                known.extend(Procs::now().below(&roots));
                if known.len() == before || known.len() >= TREE_MAX {
                    break;
                }
            }
            for p in &known {
                signal_seen(*p, Signal::KILL);
            }
            known.remove(&self.leader);
            self.remember(known);
        }
    }
}

// the signal that ended a process, where the platform has one
pub fn exit_signal(st: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(st)
    }
    #[cfg(windows)]
    {
        let _ = st;
        None
    }
}

#[cfg(unix)]
pub use unix::{Confine, Group, confine, readable};
#[cfg(windows)]
pub use win::Group;

#[cfg(unix)]
mod unix {
    use super::{CPU_GRACE_S, Child, Command, Limits, Sig, io};
    use rustix::process::{
        Pid, Resource, Rlimit, Signal, fchdir, getrlimit, ioctl_tiocsctty, kill_process,
        kill_process_group, setrlimit, setsid, test_kill_process,
    };
    use std::os::{
        fd::{BorrowedFd, OwnedFd},
        unix::process::CommandExt,
    };

    // what the child sets up for itself between fork and exec
    #[derive(Debug, Default)]
    pub struct Confine {
        pub cwd: Option<OwnedFd>,
        pub limits: Limits,
        // stdin is a terminal the child takes as its controlling one
        pub ctty: bool,
        // on linux the child gets sigkill when the thread that forked it ends, as when the node dies
        pub die_with_parent: bool,
    }

    fn cap(res: Resource, soft: u64, hard: u64) -> rustix::io::Result<()> {
        let max = getrlimit(res).maximum;
        let clamp = |v: u64| Some(max.map_or(v, |m| v.min(m)));
        setrlimit(
            res,
            Rlimit {
                current: clamp(soft),
                maximum: clamp(hard),
            },
        )
    }

    // a session and process group of its own, the cwd by handle, and the resource limits
    pub fn confine(cmd: &mut Command, c: Confine) {
        let Confine {
            cwd,
            limits,
            ctty,
            die_with_parent,
        } = c;
        let parent = rustix::process::getpid();
        let hook = move || -> io::Result<()> {
            #[cfg(target_os = "linux")]
            if die_with_parent {
                // safety: PR_SET_PDEATHSIG takes a signal number and no pointers.
                if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                // the node ended while the job started; a raw errno allocates nothing after fork
                if rustix::process::getppid() != Some(parent) {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (die_with_parent, parent);
            setsid()?;
            if ctty {
                // safety: fd 0 is the terminal std placed there before this hook runs.
                ioctl_tiocsctty(unsafe { BorrowedFd::borrow_raw(0) })?;
            }
            if let Some(fd) = &cwd {
                fchdir(fd)?;
            }
            if let Some(s) = limits.cpu_s {
                cap(Resource::Cpu, s, s.saturating_add(CPU_GRACE_S))?;
            }
            #[cfg(target_os = "linux")]
            if let Some(b) = limits.mem {
                cap(Resource::As, b, b)?;
            }
            Ok(())
        };
        // safety: the hook runs in the forked child before exec and makes only async-signal-safe system calls without allocating.
        unsafe { cmd.pre_exec(hook) };
    }

    // whether a read on fd would not block (data, end of file or an error); false when `wake` became
    // readable first or the wait was interrupted. waits as long as it takes
    pub fn readable(fd: BorrowedFd<'_>, wake: BorrowedFd<'_>) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        let mut p = [fd, wake].map(|f| libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        // safety: p is two valid pollfds for the duration of the call.
        if unsafe { libc::poll(p.as_mut_ptr(), 2, -1) } < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(e)
            };
        }
        Ok(p[0].revents != 0)
    }

    #[derive(Clone, Debug)]
    pub struct Group {
        pid: Pid,
        group: bool,
    }

    pub(super) fn signal_of(s: Sig) -> Signal {
        match s {
            Sig::Int => Signal::INT,
            Sig::Term => Signal::TERM,
            Sig::Hup => Signal::HUP,
            Sig::Kill => Signal::KILL,
            Sig::Quit => Signal::QUIT,
            Sig::Usr1 => Signal::USR1,
            Sig::Usr2 => Signal::USR2,
        }
    }

    impl Group {
        // run before spawn: the command leads a group of its own
        pub fn isolate(cmd: &mut Command) {
            cmd.process_group(0);
        }

        pub fn adopt(child: &Child, group: bool) -> io::Result<Self> {
            Ok(Self {
                pid: Pid::from_child(child),
                group,
            })
        }

        pub fn from_pid(pid: u32, group: bool) -> Option<Self> {
            let pid = Pid::from_raw(i32::try_from(pid).ok()?)?;
            Some(Self { pid, group })
        }

        pub fn pid(&self) -> u32 {
            self.pid.as_raw_nonzero().get() as u32
        }

        pub fn signal(&self, s: Sig) -> io::Result<()> {
            let r = if self.group {
                kill_process_group(self.pid, signal_of(s))
            } else {
                kill_process(self.pid, signal_of(s))
            };
            Ok(r?)
        }

        // the group if it still exists, else the leader alone
        pub fn kill(&self) -> io::Result<()> {
            Ok(kill_process_group(self.pid, Signal::KILL)
                .or_else(|_| kill_process(self.pid, Signal::KILL))?)
        }

        // the group only: safe after the leader was reaped, when its pid may belong to someone else
        pub fn kill_group(&self) -> io::Result<()> {
            Ok(kill_process_group(self.pid, Signal::KILL)?)
        }

        // only a missing process counts as gone; one owned by someone else is alive
        pub fn alive(&self) -> bool {
            !matches!(test_kill_process(self.pid), Err(rustix::io::Errno::SRCH))
        }
    }
}

#[cfg(windows)]
mod win {
    use super::{Child, Command, Hit, Limits, Sig, io};
    use std::{
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        ptr::null,
        sync::Arc,
    };
    use windows_sys::Win32::{
        Foundation::{FILETIME, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE},
        System::{
            Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent},
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY,
                JOB_OBJECT_LIMIT_JOB_TIME, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOBOBJECTINFOCLASS, JobObjectBasicAccountingInformation,
                JobObjectExtendedLimitInformation, QueryInformationJobObject,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, GetExitCodeProcess, GetProcessTimes,
                OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
                ResumeThread, THREAD_SUSPEND_RESUME, TerminateProcess,
            },
        },
    };

    #[derive(Clone, Debug)]
    pub struct Group {
        pid: u32,
        job: Option<Arc<OwnedHandle>>,
    }

    fn owned(h: HANDLE) -> io::Result<OwnedHandle> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // safety: h is a fresh handle returned to us alone.
        Ok(unsafe { OwnedHandle::from_raw_handle(h as _) })
    }

    // when the process was created, in 100 ns units since 1601
    pub(super) fn created(pid: u32) -> Option<u64> {
        // safety: the process handle is opened for this call and closed by its owner.
        let p = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }).ok()?;
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // safety: p is a live process handle and the four times are valid for writes.
        let ok = unsafe {
            GetProcessTimes(
                p.as_raw_handle() as HANDLE,
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        (ok != 0)
            .then(|| u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    // a process created suspended has exactly one thread, which is resumed once it sits in the job
    fn resume(pid: u32) -> io::Result<()> {
        // safety: a thread snapshot of the system, closed by its owner below.
        let snap = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
        // safety: the entry starts zeroed with its size set, as Thread32First requires.
        let mut te: THREADENTRY32 = unsafe { std::mem::zeroed() };
        te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let s = snap.as_raw_handle() as HANDLE;
        // safety: s is a live snapshot and te is valid for writes.
        let mut more = unsafe { Thread32First(s, &mut te) } != 0;
        while more {
            if te.th32OwnerProcessID == pid {
                // safety: the thread id comes from the snapshot; the handle is closed by its owner.
                let t = owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID) })?;
                // safety: t is a live thread handle with suspend-resume rights.
                if unsafe { ResumeThread(t.as_raw_handle() as HANDLE) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            // safety: as above.
            more = unsafe { Thread32Next(s, &mut te) } != 0;
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "spawned process has no thread",
        ))
    }

    impl Group {
        // run before spawn: a console group of its own, held suspended until adopt has put it in a job
        pub fn isolate(cmd: &mut Command) {
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
        }

        pub fn adopt(child: &Child, group: bool) -> io::Result<Self> {
            if !group {
                return Ok(Self {
                    pid: child.id(),
                    job: None,
                });
            }
            Self::adopt_in_job(child, None)
        }

        // a job that dies with its last handle, so a crashed owner takes the whole tree with it
        pub fn adopt_limited(child: &Child, l: Limits) -> io::Result<Self> {
            Self::adopt_in_job(child, Some(l))
        }

        fn adopt_in_job(child: &Child, limits: Option<Limits>) -> io::Result<Self> {
            let pid = child.id();
            let ph = child.as_raw_handle() as HANDLE;
            let setup = || -> io::Result<OwnedHandle> {
                // safety: an unnamed job with default security.
                let j = owned(unsafe { CreateJobObjectW(null(), null()) })?;
                if let Some(l) = limits {
                    set_limits(&j, l)?;
                }
                // safety: ph is the live child handle and the job handle is open.
                if unsafe { AssignProcessToJobObject(j.as_raw_handle() as HANDLE, ph) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(j)
            };
            let job = match setup() {
                Ok(j) => j,
                Err(e) => {
                    // safety: ph is the live child handle.
                    unsafe { TerminateProcess(ph, 1) };
                    return Err(e);
                }
            };
            if let Err(e) = resume(pid) {
                // safety: the job handle is open.
                unsafe { TerminateJobObject(job.as_raw_handle() as HANDLE, 1) };
                return Err(e);
            }
            Ok(Self {
                pid,
                job: Some(Arc::new(job)),
            })
        }

        // a process known only by id has no job, so it is ended alone
        pub fn from_pid(pid: u32, _group: bool) -> Option<Self> {
            (pid != 0).then_some(Self { pid, job: None })
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        // ctrl-break is the console's only event a group can be sent; it ends a process the way sigterm does
        pub fn signal(&self, s: Sig) -> io::Result<()> {
            match s {
                Sig::Kill => return self.kill(),
                Sig::Quit | Sig::Usr1 | Sig::Usr2 => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "windows has no such signal",
                    ));
                }
                Sig::Int | Sig::Term | Sig::Hup => {}
            }
            // safety: a console event addressed to the child's process group id.
            if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.pid) } == 0 {
                return self.kill();
            }
            Ok(())
        }

        // the job holds the whole tree, so there is no separate group kill
        pub fn kill_group(&self) -> io::Result<()> {
            self.kill()
        }

        pub fn kill(&self) -> io::Result<()> {
            if let Some(job) = &self.job {
                // safety: the job handle is open for the life of self.
                if unsafe { TerminateJobObject(job.as_raw_handle() as HANDLE, 1) } != 0 {
                    return Ok(());
                }
            }
            // safety: the process handle is opened for this call and closed by its owner.
            let p = owned(unsafe { OpenProcess(PROCESS_TERMINATE, 0, self.pid) })?;
            // safety: p is a live process handle with terminate rights.
            if unsafe { TerminateProcess(p.as_raw_handle() as HANDLE, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        // only a missing process counts as gone; one owned by someone else is alive
        pub fn alive(&self) -> bool {
            // safety: the process handle is opened for this call and closed by its owner.
            let p =
                match owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, self.pid) })
                {
                    Ok(p) => p,
                    Err(e) => return e.kind() == io::ErrorKind::PermissionDenied,
                };
            let mut code = 0u32;
            // safety: p is a live process handle and code is valid for writes.
            unsafe {
                GetExitCodeProcess(p.as_raw_handle() as HANDLE, &mut code) != 0
                    && code == STILL_ACTIVE as u32
            }
        }

        // user time is in 100 ns units; a memory limit makes allocations fail just short of it
        pub fn limit_hit(&self, l: Limits) -> Option<Hit> {
            let job = self.job.as_ref()?;
            if let Some(s) = l.cpu_s {
                let acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
                    query(job, JobObjectBasicAccountingInformation)?;
                if acct.TotalUserTime as u64 >= s.saturating_mul(TICKS_PER_S) {
                    return Some(Hit::Cpu);
                }
            }
            if let Some(m) = l.mem {
                let ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                    query(job, JobObjectExtendedLimitInformation)?;
                if (ext.PeakJobMemoryUsed as u64).saturating_add(MEM_SLACK) >= m {
                    return Some(Hit::Mem);
                }
            }
            None
        }
    }

    const TICKS_PER_S: u64 = 10_000_000;
    const MEM_SLACK: u64 = 1 << 20;

    fn set_limits(job: &OwnedHandle, l: Limits) -> io::Result<()> {
        // safety: a plain c struct for which all zeroes means no limits.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(s) = l.cpu_s {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_TIME;
            info.BasicLimitInformation.PerJobUserTimeLimit =
                i64::try_from(s.saturating_mul(TICKS_PER_S)).unwrap_or(i64::MAX);
        }
        if let Some(m) = l.mem {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = usize::try_from(m).unwrap_or(usize::MAX);
        }
        // safety: info is a live extended limit struct of the stated size and the job handle is open.
        let ok = unsafe {
            SetInformationJobObject(
                job.as_raw_handle() as HANDLE,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn query<T>(job: &OwnedHandle, class: JOBOBJECTINFOCLASS) -> Option<T> {
        // safety: T is one of the plain c job information structs, valid when zeroed.
        let mut out: T = unsafe { std::mem::zeroed() };
        // safety: out is writable for its size and the job handle is open.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle() as HANDLE,
                class,
                (&raw mut out).cast(),
                std::mem::size_of::<T>() as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(out)
    }
}

// a pseudo-terminal for a job that asked for one; windows has none in this version
#[cfg(unix)]
pub mod pty {
    use std::{
        io,
        os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    };

    fn winsize(rows: u16, cols: u16) -> libc::winsize {
        libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }

    // (master, slave), both close-on-exec from the moment they are opened, so a job forked meanwhile on
    // another thread never inherits them; sized rows by cols
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn open(rows: u16, cols: u16) -> io::Result<(OwnedFd, OwnedFd)> {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
        let m = rustix::fs::open("/dev/ptmx", flags, Mode::empty())?;
        let raw = m.as_raw_fd();
        // safety: raw is an open ptmx descriptor for both calls.
        if unsafe { libc::grantpt(raw) } != 0 || unsafe { libc::unlockpt(raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = [0 as libc::c_char; 128];
        slave_name(raw, &mut buf)?;
        // safety: slave_name left a nul-terminated name in buf.
        let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
        let s = rustix::fs::open(name, flags, Mode::empty())?;
        resize(std::os::fd::AsFd::as_fd(&m), rows, cols)?;
        Ok((m, s))
    }

    #[cfg(target_os = "linux")]
    fn slave_name(raw: libc::c_int, buf: &mut [libc::c_char; 128]) -> io::Result<()> {
        // safety: buf is writable for its length.
        match unsafe { libc::ptsname_r(raw, buf.as_mut_ptr(), buf.len()) } {
            0 => Ok(()),
            r => Err(io::Error::from_raw_os_error(r)),
        }
    }

    // TIOCPTYGNAME, the ioctl macOS's own ptsname uses: _IOC(IOC_OUT, 't', 83, 128)
    #[cfg(target_os = "macos")]
    const TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;

    #[cfg(target_os = "macos")]
    fn slave_name(raw: libc::c_int, buf: &mut [libc::c_char; 128]) -> io::Result<()> {
        // safety: the ioctl writes at most 128 bytes, the size buf has.
        if unsafe { libc::ioctl(raw, TIOCPTYGNAME, buf.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        buf[127] = 0;
        Ok(())
    }

    // elsewhere openpty has no close-on-exec flag: exec jobs are all forked from one thread, which
    // also opens their terminals, so none of them can inherit another's
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn open(rows: u16, cols: u16) -> io::Result<(OwnedFd, OwnedFd)> {
        use std::os::fd::FromRawFd;
        let (mut m, mut s) = (-1, -1);
        let mut ws = winsize(rows, cols);
        // safety: m, s and ws are valid for the call; the name and termios outputs are not wanted.
        let r = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        // safety: openpty succeeded, so both are fresh descriptors owned by nobody else.
        let (m, s) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        for fd in [&m, &s] {
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
        }
        Ok((m, s))
    }

    pub fn resize(master: BorrowedFd<'_>, rows: u16, cols: u16) -> io::Result<()> {
        let ws = winsize(rows, cols);
        // safety: TIOCSWINSZ reads one winsize through the pointer, which outlives the call.
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
