// what this node says about itself: cpus, load, free cpu, memory and jobs, sampled at most once per REFRESH
use crate::{
    exec::policy::Mode,
    proto::{
        Name,
        peer::{Beacon, CPUS_MAX, Caps, Inv, JOBS_MAX, VERSION_MAX},
    },
    sys::{capacity, lock},
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const REFRESH: Duration = Duration::from_secs(5);
#[cfg(windows)]
const LOAD_WINDOW: Duration = Duration::from_secs(60);

pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(Instant::now)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Reading {
    pub cpus: u32,
    pub load1_milli: u32,
    // idle cpu capacity, 1000 per fully idle cpu
    pub cpu_free_milli: u32,
    pub mem_total: u64,
    pub mem_avail: u64,
}

pub trait LoadSource: Send {
    fn read(&mut self) -> Reading;
}

// the machine itself: idle time between two readings of the cpu counters, the os load average, physical memory
pub struct SysLoad {
    prev: Option<capacity::CpuTimes>,
    // windows has no load average, so one is kept here with the same one-minute decay
    #[cfg(windows)]
    load: Option<(Instant, f64)>,
}

impl Default for SysLoad {
    fn default() -> Self {
        Self::new()
    }
}

impl SysLoad {
    // the first counters are taken now, so the first reading already has an interval to measure
    pub fn new() -> Self {
        Self {
            prev: capacity::cpu_times(),
            #[cfg(windows)]
            load: None,
        }
    }

    // the busy share of all cpus since the previous reading
    fn busy(&mut self) -> Option<f64> {
        let now = capacity::cpu_times()?;
        let prev = self.prev.replace(now)?;
        let total = now.total.checked_sub(prev.total).filter(|t| *t > 0)?;
        let idle = now.idle.saturating_sub(prev.idle).min(total);
        Some(1.0 - idle as f64 / total as f64)
    }

    #[cfg(unix)]
    fn load1(&mut self, _busy: Option<f64>, _cpus: u32) -> Option<f64> {
        capacity::load1()
    }

    #[cfg(windows)]
    fn load1(&mut self, busy: Option<f64>, cpus: u32) -> Option<f64> {
        let now = Instant::now();
        let busy = busy? * f64::from(cpus);
        let l = match self.load {
            Some((at, l)) => {
                let e = (-now.duration_since(at).as_secs_f64() / LOAD_WINDOW.as_secs_f64()).exp();
                l * e + busy * (1.0 - e)
            }
            None => busy,
        };
        self.load = Some((now, l));
        Some(l)
    }
}

fn cpu_count() -> u32 {
    std::thread::available_parallelism()
        .map_or(1, |n| u32::try_from(n.get()).unwrap_or(CPUS_MAX))
        .clamp(1, CPUS_MAX)
}

fn milli(x: f64) -> u32 {
    (x * 1000.0).round().clamp(0.0, f64::from(u32::MAX)) as u32
}

impl LoadSource for SysLoad {
    fn read(&mut self) -> Reading {
        let cpus = cpu_count();
        let busy = self.busy();
        let load1_milli = self.load1(busy, cpus).map_or(0, milli);
        let all = cpus * 1000;
        // without an interval yet, the load average stands in for the busy cpus
        let cpu_free_milli = match busy {
            Some(b) => milli((1.0 - b) * f64::from(cpus)),
            None => all.saturating_sub(load1_milli),
        };
        let (mem_avail, mem_total) = capacity::memory().unwrap_or((0, 0));
        Reading {
            cpus,
            load1_milli,
            cpu_free_milli,
            mem_total,
            mem_avail,
        }
    }
}

// held to the bounds a beacon must meet, whatever the source said
fn bounded(r: Reading) -> Reading {
    let cpus = r.cpus.clamp(1, CPUS_MAX);
    Reading {
        cpus,
        load1_milli: r.load1_milli,
        cpu_free_milli: r.cpu_free_milli.min(cpus * 1000),
        mem_total: r.mem_total,
        mem_avail: r.mem_avail.min(r.mem_total),
    }
}

pub struct Sampler {
    src: Mutex<Box<dyn LoadSource>>,
    cache: Mutex<Option<(Instant, Reading)>>,
    clock: Clock,
}

impl Sampler {
    pub fn new(src: Box<dyn LoadSource>, clock: Clock) -> Self {
        Self {
            src: Mutex::new(src),
            cache: Mutex::new(None),
            clock,
        }
    }

    pub fn system() -> Self {
        Self::new(Box::new(SysLoad::new()), system_clock())
    }

    pub fn reading(&self) -> Reading {
        let now = (self.clock)();
        let mut c = lock(&self.cache);
        if let Some((at, r)) = *c
            && now.saturating_duration_since(at) < REFRESH
        {
            return r;
        }
        let r = bounded(lock(&self.src).read());
        *c = Some((now, r));
        r
    }
}

pub fn os_name() -> Name {
    Name::new(std::env::consts::OS).expect("the os name is a plain word")
}

pub fn arch_name() -> Name {
    Name::new(std::env::consts::ARCH).expect("the arch name is a plain word")
}

pub fn version() -> String {
    let v = env!("CARGO_PKG_VERSION");
    let mut s: String = v
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        .collect();
    s.truncate(VERSION_MAX);
    s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobCount {
    pub running: u32,
    pub max: u32,
}

pub fn beacon(seq: u64, r: Reading, jobs: JobCount, mode: Mode, pty: bool) -> Beacon {
    let r = bounded(r);
    Beacon {
        seq,
        cpus: r.cpus,
        load1_milli: r.load1_milli,
        cpu_free_milli: r.cpu_free_milli,
        mem_total: r.mem_total,
        mem_avail: r.mem_avail,
        jobs_running: jobs.running.min(JOBS_MAX),
        jobs_max: jobs.max.min(JOBS_MAX),
        exec_mode: mode.word().to_owned(),
        pty,
        version: version(),
    }
}

pub fn inv(caps: Caps, beacon: Beacon) -> Inv {
    Inv {
        os: os_name(),
        arch: arch_name(),
        caps,
        beacon,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::peer::ctl;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct Counting(Arc<AtomicUsize>);

    impl LoadSource for Counting {
        fn read(&mut self) -> Reading {
            let n = self.0.fetch_add(1, Ordering::SeqCst) as u32;
            Reading {
                cpus: 0,
                load1_milli: n,
                cpu_free_milli: 99_999,
                mem_total: 10,
                mem_avail: 20,
            }
        }
    }

    #[test]
    fn readings_are_cached_for_the_refresh_interval_and_bounded() {
        let base = Instant::now();
        let secs = Arc::new(AtomicU64::new(0));
        let s2 = secs.clone();
        let clock: Clock = Arc::new(move || base + Duration::from_secs(s2.load(Ordering::SeqCst)));
        let reads = Arc::new(AtomicUsize::new(0));
        let s = Sampler::new(Box::new(Counting(reads.clone())), clock);
        let a = s.reading();
        assert_eq!((a.cpus, a.cpu_free_milli, a.mem_avail), (1, 1000, 10));
        secs.store(4, Ordering::SeqCst);
        assert_eq!(s.reading(), a);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        secs.store(5, Ordering::SeqCst);
        assert_eq!(s.reading().load1_milli, 1);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_machine_gives_a_sane_beacon_the_server_accepts() {
        let mut src = SysLoad::new();
        std::thread::sleep(Duration::from_millis(50));
        let r = bounded(src.read());
        assert!(r.cpus >= 1);
        assert!(r.mem_total > 0 && r.mem_avail <= r.mem_total);
        assert!(r.cpu_free_milli <= r.cpus * 1000);
        let jobs = JobCount { running: 1, max: 4 };
        for mode in [Mode::Off, Mode::Ask, Mode::AllowList, Mode::AllowAll] {
            let b = beacon(3, r, jobs, mode, true);
            b.validate().unwrap();
            ctl::Out::Beacon(b.clone()).text().unwrap();
            assert_eq!(b.exec_mode, mode.word());
        }
        let i = inv(Caps::default(), beacon(1, r, jobs, Mode::Off, false));
        assert_eq!(i.os.as_str(), std::env::consts::OS);
        assert_eq!(i.arch.as_str(), std::env::consts::ARCH);
        assert_eq!(i.beacon.version, env!("CARGO_PKG_VERSION"));
    }
}
