// process plumbing for a session that outlives the command that started it
use std::{io, process::Command};

// descriptors or handles this process was handed are not passed on, so a caller waiting for its pipes
// to close is not held up by the session
pub fn keep_own_handles() {
    #[cfg(unix)]
    {
        const MOST: libc::c_int = 1 << 16;
        // safety: sysconf only reads the named setting.
        let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        let max = libc::c_int::try_from(max)
            .ok()
            .filter(|m| *m > 0)
            .map_or(MOST, |m| m.min(MOST));
        for fd in 3..max {
            // safety: fcntl takes plain ints and fails without effect on a closed descriptor.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
            System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            },
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // safety: both calls only read or flag a handle and fail on a missing or invalid one.
            unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

// a session of its own, so nothing sent to the caller's process group or terminal reaches what starts here
pub fn new_session() -> io::Result<()> {
    #[cfg(unix)]
    rustix::process::setsid()?;
    Ok(())
}

// starts `cmd` so that it can outlive this process; false when windows kept it in the caller's job
#[allow(clippy::zombie_processes)] // this process exits right after and the system reaps the child
pub fn spawn_outliving(cmd: &mut Command) -> io::Result<(u32, bool)> {
    #[cfg(unix)]
    {
        Ok((cmd.spawn()?.id(), true))
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        };
        // a console of its own with no window: without any, each program the host starts opens one and
        // the console events that stop jobs cannot be sent
        let apart = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        match cmd
            .creation_flags(apart | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Ok(c) => Ok((c.id(), true)),
            // a job that does not allow breakaway refuses the whole spawn
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                Ok((cmd.creation_flags(apart).spawn()?.id(), false))
            }
            Err(e) => Err(e),
        }
    }
}

// whether `pid` is still running; an unreaped process is not
pub fn alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with(['Z', 'X']))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        crate::sys::proc::Group::from_pid(pid, false).is_some_and(|g| g.alive())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{
        fs,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn what_starts_apart_still_has_a_console() {
        let said = std::env::temp_dir().join(format!("proj-console-{}", std::process::id()));
        let _ = fs::remove_file(&said);
        let mut cmd = Command::new("cmd");
        cmd.args(["/c", "mode con >nul 2>&1 && echo console|| echo none"])
            .stdin(Stdio::null())
            .stdout(fs::File::create(&said).unwrap())
            .stderr(Stdio::null());
        let (pid, _) = spawn_outliving(&mut cmd).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while alive(pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read_to_string(&said).unwrap().trim(), "console");
        let _ = fs::remove_file(&said);
    }
}
