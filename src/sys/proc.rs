// a spawned command and everything it starts, signalled as one: a process group on unix, a job object on windows
use std::{
    io,
    process::{Child, Command, ExitStatus},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sig {
    Int,
    Term,
    Hup,
    Kill,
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
pub use unix::Group;
#[cfg(windows)]
pub use win::Group;

#[cfg(unix)]
mod unix {
    use super::{Child, Command, Sig, io};
    use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process};
    use std::os::unix::process::CommandExt;

    #[derive(Clone, Debug)]
    pub struct Group {
        pid: Pid,
        group: bool,
    }

    fn signal_of(s: Sig) -> Signal {
        match s {
            Sig::Int => Signal::INT,
            Sig::Term => Signal::TERM,
            Sig::Hup => Signal::HUP,
            Sig::Kill => Signal::KILL,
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
    use super::{Child, Command, Sig, io};
    use std::{
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        ptr::null,
        sync::Arc,
    };
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE},
        System::{
            Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent},
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject},
            Threading::{
                CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, GetExitCodeProcess, OpenProcess,
                OpenThread, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, ResumeThread,
                THREAD_SUSPEND_RESUME, TerminateProcess,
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
            let pid = child.id();
            let ph = child.as_raw_handle() as HANDLE;
            if !group {
                return Ok(Self { pid, job: None });
            }
            // safety: an unnamed job with default security.
            let job = owned(unsafe { CreateJobObjectW(null(), null()) });
            let job = match job {
                // safety: ph is the live child handle and the job handle is open.
                Ok(j)
                    if unsafe { AssignProcessToJobObject(j.as_raw_handle() as HANDLE, ph) }
                        != 0 =>
                {
                    j
                }
                Ok(_) | Err(_) => {
                    let e = io::Error::last_os_error();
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
            if s == Sig::Kill {
                return self.kill();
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
    }
}
