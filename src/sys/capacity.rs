// free disk space and the current user's identity tag, as the platform reports them
use std::{io, path::Path};

// bytes an unprivileged writer can still use on the filesystem holding path
pub fn avail_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        let st = rustix::fs::statvfs(path)?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut avail = 0u64;
        // safety: w is nul-terminated and avail is valid for writes.
        if unsafe {
            GetDiskFreeSpaceExW(
                w.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(avail)
    }
}

// as avail_bytes, for the filesystem an open directory sits on
pub fn avail_bytes_fd(fd: crate::sys::fd::BorrowedFd<'_>) -> io::Result<u64> {
    #[cfg(unix)]
    {
        let st = rustix::fs::fstatvfs(fd)?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }
    #[cfg(windows)]
    {
        avail_bytes(&crate::sys::windows::fs::final_path(fd)?)
    }
}

// physical memory available to new allocations without paging, and the total installed
#[cfg(windows)]
pub fn memory() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // safety: the struct starts zeroed with its length set, as the call requires.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // safety: m is valid for writes.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some((m.ullAvailPhys, m.ullTotalPhys))
}

#[cfg(target_os = "linux")]
pub fn memory() -> Option<(u64, u64)> {
    let m = parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
    Some((m.0.min(m.1), m.1))
}

// (MemAvailable, MemTotal) in bytes
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| {
        let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
        let n: u64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
        Some(n.saturating_mul(1024))
    };
    Some((kb("MemAvailable:")?, kb("MemTotal:")?))
}

// free, inactive and speculative pages count as available, as vm_stat and activity monitor read them
#[cfg(target_os = "macos")]
pub fn memory() -> Option<(u64, u64)> {
    let total = mac::sysctl_u64(c"hw.memsize")?;
    let vm = mac::vm_stats()?;
    let page = mac::page_size()?;
    let pages =
        u64::from(vm.free_count) + u64::from(vm.inactive_count) + u64::from(vm.speculative_count);
    Some((pages.saturating_mul(page).min(total), total))
}

// the one-minute load average
#[cfg(unix)]
pub fn load1() -> Option<f64> {
    let mut l = [0f64; 3];
    // safety: l has room for the one sample asked for.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 1) };
    (n >= 1 && l[0].is_finite() && l[0] >= 0.0).then_some(l[0])
}

// windows keeps no load average; the inventory sampler derives one from cpu times
#[cfg(windows)]
pub fn load1() -> Option<f64> {
    None
}

// cumulative cpu time of the whole machine since boot, in the platform's own ticks
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CpuTimes {
    pub idle: u64,
    pub total: u64,
}

#[cfg(target_os = "linux")]
pub fn cpu_times() -> Option<CpuTimes> {
    parse_proc_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

// the aggregate line: user nice system idle iowait irq softirq steal; guest time is already inside user
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(text: &str) -> Option<CpuTimes> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let f: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|v| v.parse().ok())
        .collect::<Option<_>>()?;
    if f.len() < 4 {
        return None;
    }
    Some(CpuTimes {
        idle: f[3] + f.get(4).copied().unwrap_or(0),
        total: f.iter().sum(),
    })
}

#[cfg(target_os = "macos")]
pub fn cpu_times() -> Option<CpuTimes> {
    mac::cpu_times()
}

// kernel time includes idle time
#[cfg(windows)]
pub fn cpu_times() -> Option<CpuTimes> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetSystemTimes};
    let z = || FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (z(), z(), z());
    // safety: the three outputs are valid for writes.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let v = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Some(CpuTimes {
        idle: v(idle),
        total: v(kernel).saturating_add(v(user)),
    })
}

#[cfg(target_os = "macos")]
mod mac {
    use super::CpuTimes;
    use libc::{
        CPU_STATE_IDLE, CPU_STATE_MAX, HOST_VM_INFO64, HOST_VM_INFO64_COUNT, KERN_SUCCESS,
        PROCESSOR_CPU_LOAD_INFO, c_void, integer_t, mach_msg_type_number_t, mach_port_t, natural_t,
        processor_info_array_t, vm_address_t, vm_size_t, vm_statistics64,
    };
    use std::ffi::CStr;

    unsafe extern "C" {
        #[link_name = "mach_task_self_"]
        static TASK_SELF: mach_port_t;
        fn mach_host_self() -> mach_port_t;
        fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> libc::kern_return_t;
    }

    fn task() -> mach_port_t {
        // safety: the kernel sets this port before main runs and never changes it.
        unsafe { TASK_SELF }
    }

    // a send right to the host port, released when dropped
    struct Host(mach_port_t);

    impl Host {
        fn get() -> Self {
            // safety: no arguments; the call returns a port name the caller owns.
            Self(unsafe { mach_host_self() })
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // safety: the name came from mach_host_self and is released once.
            unsafe { mach_port_deallocate(task(), self.0) };
        }
    }

    pub(super) fn sysctl_u64(name: &CStr) -> Option<u64> {
        let mut v = 0u64;
        let mut len = std::mem::size_of::<u64>();
        // safety: name is nul-terminated, v is valid for len bytes, and nothing is written to the system.
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut v).cast::<c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (r == 0 && len == std::mem::size_of::<u64>()).then_some(v)
    }

    pub(super) fn page_size() -> Option<u64> {
        // safety: sysconf only reads a system constant.
        let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(n).ok().filter(|n| *n > 0)
    }

    pub(super) fn vm_stats() -> Option<vm_statistics64> {
        let host = Host::get();
        // safety: an all-zero vm_statistics64 is a valid value of plain integers.
        let mut vm: vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count: mach_msg_type_number_t = HOST_VM_INFO64_COUNT;
        // safety: vm has room for `count` integers, which the kernel never exceeds.
        let r = unsafe {
            libc::host_statistics64(
                host.0,
                HOST_VM_INFO64,
                (&raw mut vm).cast::<integer_t>(),
                &mut count,
            )
        };
        (r == KERN_SUCCESS).then_some(vm)
    }

    pub(super) fn cpu_times() -> Option<CpuTimes> {
        let host = Host::get();
        let mut cpus: natural_t = 0;
        let mut info: processor_info_array_t = std::ptr::null_mut();
        let mut count: mach_msg_type_number_t = 0;
        // safety: the outputs are valid for writes; on success the kernel maps an array we free below.
        let r = unsafe {
            libc::host_processor_info(
                host.0,
                PROCESSOR_CPU_LOAD_INFO,
                &mut cpus,
                &mut info,
                &mut count,
            )
        };
        if r != KERN_SUCCESS || info.is_null() {
            return None;
        }
        let states = CPU_STATE_MAX as usize;
        let n = (cpus as usize * states).min(count as usize);
        // safety: the kernel returned `count` integers at info, and n never exceeds it.
        let ticks = unsafe { std::slice::from_raw_parts(info, n) };
        let mut t = CpuTimes::default();
        for cpu in ticks.chunks_exact(states) {
            for (i, v) in cpu.iter().enumerate() {
                let v = u64::from(*v as u32);
                t.total += v;
                if i == CPU_STATE_IDLE as usize {
                    t.idle += v;
                }
            }
        }
        let bytes = count as usize * std::mem::size_of::<integer_t>();
        // safety: the array was mapped into this task by host_processor_info and is unmapped once.
        unsafe { libc::vm_deallocate(task(), info as vm_address_t, bytes as vm_size_t) };
        Some(t)
    }
}

// stable per-user text for names shared across users, such as a directory in the system temp dir
pub fn user_tag() -> String {
    #[cfg(unix)]
    {
        rustix::process::getuid().as_raw().to_string()
    }
    // the sid is long and the temp dir is already per user, so a short digest of it is enough
    #[cfg(windows)]
    {
        let sid = crate::sys::private::user_sid_string().unwrap_or_default();
        crate::crypto::trust::hex(&blake3::hash(sid.as_bytes()).as_bytes()[..6])
    }
}

// (total, free, available to this user) bytes of the volume an open handle sits on
#[cfg(windows)]
pub fn space_fd(fd: crate::sys::fd::BorrowedFd<'_>) -> io::Result<(u64, u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path = crate::sys::windows::fs::final_path(fd)?;
    let w: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // safety: w is nul-terminated and the three outputs are valid for writes.
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((total, free, avail))
}

// the posix user and group of this process; windows has neither, so files show as owned by id 0
pub fn user_ids() -> (u32, u32) {
    #[cfg(unix)]
    {
        (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        )
    }
    #[cfg(windows)]
    {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_and_proc_stat_parse() {
        let m = "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:    4000000 kB\n";
        assert_eq!(
            parse_meminfo(m),
            Some((4_000_000 * 1024, 16_000_000 * 1024))
        );
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
        let s = "cpu  10 2 3 100 5 1 1 0 0 0\ncpu0 1 1 1 1 1 1 1 1 0 0\n";
        assert_eq!(
            parse_proc_stat(s),
            Some(CpuTimes {
                idle: 105,
                total: 122
            })
        );
        assert_eq!(parse_proc_stat("intr 1 2 3\n"), None);
    }

    #[test]
    fn the_machine_reports_memory_and_cpu_time() {
        let (avail, total) = memory().expect("memory is measurable");
        assert!(total > 0 && avail <= total);
        let a = cpu_times().expect("cpu time is measurable");
        assert!(a.total > 0 && a.idle <= a.total);
        #[cfg(unix)]
        assert!(load1().is_some_and(|l| l >= 0.0));
    }
}
