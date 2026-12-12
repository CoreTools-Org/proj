use super::cache::{io_errno, lock, pread_full};
use crate::proto::Hash32;
use crate::sys::fd::BorrowedFd;
use rustc_hash::{FxHashMap, FxHashSet};
use std::io;
use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{self, Relaxed, SeqCst},
};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SHARDS: usize = 16;
// the map, list node and allocation each entry costs beyond its bytes
const ENTRY_OVERHEAD: u64 = 64;
// a blob over this fraction of the cap is never admitted, so one huge file cannot flush the working set
const ADMIT_DIV: u64 = 8;
const FLOOR_DIV: u64 = 32;
const PRESSURE_PCT: u64 = 10;
const RECOVER_PCT: u64 = 20;
pub const SAMPLE_EVERY: Duration = Duration::from_secs(5);
const NIL: u32 = u32::MAX;

fn charge(len: usize) -> u64 {
    len as u64 + ENTRY_OVERHEAD
}

struct Node {
    h: Hash32,
    data: Arc<[u8]>,
    prev: u32,
    next: u32,
}

#[derive(Default)]
struct Delta {
    added: u64,
    freed: u64,
    evicted: u64,
}

// a slab-backed doubly linked list: touching or dropping an entry is O(1)
struct Shard {
    map: FxHashMap<Hash32, u32>,
    nodes: Vec<Option<Node>>,
    free: Vec<u32>,
    head: u32,
    tail: u32,
    bytes: u64,
}

impl Shard {
    fn new() -> Self {
        Self {
            map: FxHashMap::default(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: NIL,
            tail: NIL,
            bytes: 0,
        }
    }

    fn node(&self, i: u32) -> Option<&Node> {
        self.nodes.get(i as usize)?.as_ref()
    }

    fn node_mut(&mut self, i: u32) -> Option<&mut Node> {
        self.nodes.get_mut(i as usize)?.as_mut()
    }

    fn unlink(&mut self, i: u32) {
        let Some((p, n)) = self.node(i).map(|x| (x.prev, x.next)) else {
            return;
        };
        match self.node_mut(p) {
            Some(x) => x.next = n,
            None => self.head = n,
        }
        match self.node_mut(n) {
            Some(x) => x.prev = p,
            None => self.tail = p,
        }
    }

    fn push_front(&mut self, i: u32) {
        let old = self.head;
        if let Some(x) = self.node_mut(i) {
            x.prev = NIL;
            x.next = old;
        }
        match self.node_mut(old) {
            Some(x) => x.prev = i,
            None => self.tail = i,
        }
        self.head = i;
    }

    fn touch(&mut self, i: u32) {
        if self.head != i {
            self.unlink(i);
            self.push_front(i);
        }
    }

    fn get(&mut self, h: &Hash32) -> Option<Arc<[u8]>> {
        let i = *self.map.get(h)?;
        self.touch(i);
        Some(self.node(i)?.data.clone())
    }

    fn drop_node(&mut self, i: u32) -> u64 {
        self.unlink(i);
        let Some(n) = self.nodes.get_mut(i as usize).and_then(Option::take) else {
            return 0;
        };
        self.free.push(i);
        self.map.remove(&n.h);
        let c = charge(n.data.len());
        self.bytes = self.bytes.saturating_sub(c);
        c
    }

    fn put(&mut self, h: Hash32, data: Arc<[u8]>, limit: u64) -> Delta {
        if let Some(&i) = self.map.get(&h) {
            self.touch(i);
            return Delta::default();
        }
        let added = charge(data.len());
        let node = Node {
            h,
            data,
            prev: NIL,
            next: NIL,
        };
        let i = match self.free.pop() {
            Some(i) => {
                if let Some(slot) = self.nodes.get_mut(i as usize) {
                    *slot = Some(node);
                }
                i
            }
            None => {
                self.nodes.push(Some(node));
                (self.nodes.len() - 1) as u32
            }
        };
        self.map.insert(h, i);
        self.push_front(i);
        self.bytes += added;
        let mut d = Delta {
            added,
            ..Delta::default()
        };
        // the entry just added stays: admission keeps it far below the limit
        while self.bytes > limit && self.tail != self.head && self.tail != NIL {
            d.freed += self.drop_node(self.tail);
            d.evicted += 1;
        }
        d
    }

    fn remove(&mut self, h: &Hash32) -> u64 {
        match self.map.get(h).copied() {
            Some(i) => self.drop_node(i),
            None => 0,
        }
    }

    fn trim(&mut self, limit: u64) -> (u64, u64) {
        let (mut freed, mut n) = (0, 0);
        while self.bytes > limit && self.tail != NIL {
            freed += self.drop_node(self.tail);
            n += 1;
        }
        (freed, n)
    }

    fn clear(&mut self) -> u64 {
        let freed = self.bytes;
        *self = Self::new();
        freed
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RamStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub bytes: u64,
    pub cap: u64,
    // the cap in force now: lower than cap while memory pressure holds it down
    pub limit: u64,
}

// available and total physical memory in bytes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemSample {
    pub avail: u64,
    pub total: u64,
}

pub trait MemSampler: Send {
    fn sample(&mut self) -> Option<MemSample>;
}

impl<F: FnMut() -> Option<MemSample> + Send> MemSampler for F {
    fn sample(&mut self) -> Option<MemSample> {
        self()
    }
}

// wakes the pressure watcher; it parks without a timer while nothing is cached or read
struct Wake {
    stop: Mutex<bool>,
    cv: Condvar,
    sleeping: AtomicBool,
}

// keep shards on separate cache lines, including on apple silicon
#[repr(align(128))]
struct CacheShard {
    entries: Mutex<Shard>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl CacheShard {
    fn new() -> Self {
        Self {
            entries: Mutex::new(Shard::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }
}

pub struct RamCache {
    shards: Box<[CacheShard]>,
    cap: u64,
    limit: AtomicU64,
    held: AtomicU64,
    evictions: AtomicU64,
    // bumped whenever disk entries go: a load that began before cannot insert after
    epoch: AtomicU64,
    loading: Mutex<FxHashSet<Hash32>>,
    wake: Wake,
}

// held while one reader loads a blob from disk, so concurrent misses on it read the disk tier
pub struct Loading<'a> {
    ram: &'a RamCache,
    h: Hash32,
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        lock(&self.ram.loading).remove(&self.h);
    }
}

impl RamCache {
    pub fn new(cap: u64) -> Arc<Self> {
        Arc::new(Self::with_shards(cap, SHARDS))
    }

    fn with_shards(cap: u64, n: usize) -> Self {
        let n = n.max(1);
        Self {
            shards: (0..n).map(|_| CacheShard::new()).collect(),
            cap,
            limit: AtomicU64::new(cap),
            held: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            loading: Mutex::new(FxHashSet::default()),
            wake: Wake {
                stop: Mutex::new(false),
                cv: Condvar::new(),
                sleeping: AtomicBool::new(false),
            },
        }
    }

    fn shard(&self, h: &Hash32) -> &CacheShard {
        let i = usize::from(h[0]) % self.shards.len();
        &self.shards[i]
    }

    fn shard_limit(&self) -> u64 {
        self.limit.load(Relaxed) / self.shards.len() as u64
    }

    fn floor(&self) -> u64 {
        self.cap / FLOOR_DIV
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    pub fn limit(&self) -> u64 {
        self.limit.load(Relaxed)
    }

    pub fn held(&self) -> u64 {
        self.held.load(SeqCst)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(SeqCst)
    }

    fn read_counts(&self, order: Ordering) -> (u64, u64) {
        self.shards
            .iter()
            .fold((0u64, 0u64), |(hits, misses), shard| {
                (
                    hits.wrapping_add(shard.hits.load(order)),
                    misses.wrapping_add(shard.misses.load(order)),
                )
            })
    }

    fn activity(&self) -> u64 {
        let (hits, misses) = self.read_counts(SeqCst);
        hits.wrapping_add(misses)
    }

    pub fn stats(&self) -> RamStats {
        let (hits, misses) = self.read_counts(Relaxed);
        RamStats {
            hits,
            misses,
            evictions: self.evictions.load(Relaxed),
            bytes: self.held(),
            cap: self.cap,
            limit: self.limit(),
        }
    }

    // true when a blob of this size may be held at all
    pub fn admits(&self, size: u64) -> bool {
        let max = (self.cap / ADMIT_DIV).min(self.shard_limit() / 2);
        size > 0 && size.saturating_add(ENTRY_OVERHEAD) <= max
    }

    pub fn contains(&self, h: &Hash32) -> bool {
        lock(&self.shard(h).entries).map.contains_key(h)
    }

    // counts a hit or a miss and makes the entry the most recently used
    pub fn get(&self, h: &Hash32) -> Option<Arc<[u8]>> {
        let shard = self.shard(h);
        let mut entries = lock(&shard.entries);
        let r = entries.get(h);
        let count = if r.is_some() {
            &shard.hits
        } else {
            &shard.misses
        };
        // writers already hold the shard lock; the watcher reads without it
        count.store(count.load(Relaxed).wrapping_add(1), SeqCst);
        drop(entries);
        self.poke();
        r
    }

    // false when refused: too large, or the disk tier dropped entries since the epoch was read
    pub fn insert(&self, h: Hash32, data: Arc<[u8]>, epoch: u64) -> bool {
        if !self.admits(data.len() as u64) {
            return false;
        }
        let limit = self.shard_limit();
        {
            let mut s = lock(&self.shard(&h).entries);
            if self.epoch.load(SeqCst) != epoch {
                return false;
            }
            let d = s.put(h, data, limit);
            self.held.fetch_add(d.added, SeqCst);
            self.held.fetch_sub(d.freed, SeqCst);
            self.evictions.fetch_add(d.evicted, Relaxed);
        }
        self.poke();
        true
    }

    pub fn remove(&self, h: &Hash32) -> bool {
        let mut s = lock(&self.shard(h).entries);
        let freed = s.remove(h);
        self.held.fetch_sub(freed, SeqCst);
        freed > 0
    }

    // the disk entries for these hashes are gone, so the memory ones go with them
    pub fn invalidate(&self, hs: &[Hash32]) {
        self.epoch.fetch_add(1, SeqCst);
        for h in hs {
            self.remove(h);
        }
    }

    pub fn clear(&self) {
        self.epoch.fetch_add(1, SeqCst);
        for s in self.shards.iter() {
            let mut s = lock(&s.entries);
            let freed = s.clear();
            self.held.fetch_sub(freed, SeqCst);
        }
    }

    fn trim(&self, limit: u64) {
        let per = limit / self.shards.len() as u64;
        for s in self.shards.iter() {
            let mut s = lock(&s.entries);
            let (freed, n) = s.trim(per);
            self.held.fetch_sub(freed, SeqCst);
            self.evictions.fetch_add(n, Relaxed);
        }
    }

    // the shared bytes of a blob: held ones are returned at once, the rest are read by `load` once per hash
    pub fn fetch(
        &self,
        h: &Hash32,
        size: u64,
        epoch: u64,
        load: impl FnOnce() -> Option<Arc<[u8]>>,
    ) -> Option<Arc<[u8]>> {
        if let Some(d) = self.get(h) {
            return Some(d);
        }
        if !self.admits(size) {
            return None;
        }
        let _guard = self.begin_load(h)?;
        let data = load().filter(|d| d.len() as u64 == size)?;
        self.insert(*h, data.clone(), epoch);
        Some(data)
    }

    fn begin_load(&self, h: &Hash32) -> Option<Loading<'_>> {
        // lazily built: a guard made and dropped for a hash someone else loads would clear their claim
        lock(&self.loading)
            .insert(*h)
            .then(|| Loading { ram: self, h: *h })
    }

    // lowers the cap in force while memory is short and raises it back once it is not; true under pressure
    pub fn apply_pressure(&self, s: MemSample) -> bool {
        if s.total == 0 {
            return false;
        }
        let cur = self.limit();
        if s.avail.saturating_mul(100) < s.total.saturating_mul(PRESSURE_PCT) {
            let next = (cur / 2).max(self.floor()).min(cur);
            self.limit.store(next, Relaxed);
            self.trim(next);
            return true;
        }
        if s.avail.saturating_mul(100) >= s.total.saturating_mul(RECOVER_PCT) && cur < self.cap {
            self.limit
                .store((cur + self.cap / 4).min(self.cap), Relaxed);
        }
        false
    }

    fn poke(&self) {
        if self.wake.sleeping.load(SeqCst) {
            let _g = lock(&self.wake.stop);
            self.wake.cv.notify_all();
        }
    }
}

// a window onto shared bytes: serving a read copies nothing out of the cache
pub struct RamSlice {
    data: Arc<[u8]>,
    start: usize,
    end: usize,
}

impl RamSlice {
    pub fn new(data: Arc<[u8]>, off: u64, len: usize) -> Self {
        let size = data.len();
        let start = usize::try_from(off).map_or(size, |o| o.min(size));
        let end = start.saturating_add(len).min(size);
        Self { data, start, end }
    }

    pub fn bytes(&self) -> &[u8] {
        self.data.get(self.start..self.end).unwrap_or_default()
    }
}

// reads a whole blob straight into its shared allocation
pub fn read_shared(fd: BorrowedFd<'_>, len: u64) -> Result<Arc<[u8]>, i32> {
    let n = usize::try_from(len).map_err(|_| libc::EFBIG)?;
    let mut a: Arc<[u8]> = std::iter::repeat_n(0u8, n).collect();
    let buf = Arc::get_mut(&mut a).ok_or(libc::EIO)?;
    if pread_full(fd, buf, 0).map_err(|e| io_errno(&e))? != n {
        return Err(libc::EIO);
    }
    Ok(a)
}

// samples only while the cache holds bytes that were read since the last sample, or while pressure lasts
pub struct Watch {
    ram: Arc<RamCache>,
    join: Option<JoinHandle<()>>,
}

impl Watch {
    pub fn system(ram: Arc<RamCache>) -> io::Result<Self> {
        Self::start(ram, SysSampler::default(), SAMPLE_EVERY)
    }

    pub fn start(
        ram: Arc<RamCache>,
        mut sampler: impl MemSampler + 'static,
        every: Duration,
    ) -> io::Result<Self> {
        let r = ram.clone();
        let join = thread::Builder::new()
            .name("proj-ram".into())
            .spawn(move || watch_loop(&r, &mut sampler, every))?;
        Ok(Self {
            ram,
            join: Some(join),
        })
    }

    pub fn stop(&mut self) {
        *lock(&self.ram.wake.stop) = true;
        self.ram.wake.cv.notify_all();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop();
    }
}

fn watch_loop(ram: &RamCache, sampler: &mut dyn MemSampler, every: Duration) {
    let w = &ram.wake;
    let mut seen = ram.activity();
    let mut pressured = false;
    loop {
        let mut stop = lock(&w.stop);
        w.sleeping.store(true, SeqCst);
        while !*stop && (ram.held() == 0 || (!pressured && ram.activity() == seen)) {
            stop = w.cv.wait(stop).unwrap_or_else(|e| e.into_inner());
        }
        w.sleeping.store(false, SeqCst);
        if *stop {
            return;
        }
        let (stop, _) =
            w.cv.wait_timeout(stop, every)
                .unwrap_or_else(|e| e.into_inner());
        if *stop {
            return;
        }
        drop(stop);
        seen = ram.activity();
        if let Some(s) = sampler.sample() {
            pressured = ram.apply_pressure(s);
        }
    }
}

#[derive(Default)]
pub struct SysSampler {
    #[cfg(target_os = "macos")]
    total: Option<u64>,
}

#[cfg(target_os = "linux")]
impl MemSampler for SysSampler {
    fn sample(&mut self) -> Option<MemSample> {
        parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }
}

#[cfg(target_os = "macos")]
impl MemSampler for SysSampler {
    fn sample(&mut self) -> Option<MemSample> {
        let total = match self.total {
            Some(t) => t,
            None => {
                let t = run("/usr/sbin/sysctl", &["-n", "hw.memsize"])?
                    .trim()
                    .parse()
                    .ok()?;
                self.total = Some(t);
                t
            }
        };
        parse_vm_stat(&run("/usr/bin/vm_stat", &[])?, total)
    }
}

#[cfg(windows)]
impl MemSampler for SysSampler {
    fn sample(&mut self) -> Option<MemSample> {
        crate::sys::capacity::memory().map(|(avail, total)| MemSample { avail, total })
    }
}

#[cfg(target_os = "macos")]
fn run(prog: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8(out.stdout).ok()
}

// memory available right now, for sizing the default cap
pub fn available_memory() -> Option<MemSample> {
    SysSampler::default().sample()
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Option<MemSample> {
    let kb = |key: &str| {
        let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
        let n: u64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
        Some(n.saturating_mul(1024))
    };
    Some(MemSample {
        avail: kb("MemAvailable:")?,
        total: kb("MemTotal:")?,
    })
}

#[cfg(any(target_os = "macos", test))]
fn parse_vm_stat(text: &str, total: u64) -> Option<MemSample> {
    let page = text
        .lines()
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let pages = |key: &str| -> Option<u64> {
        let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
        rest.trim().trim_end_matches('.').parse().ok()
    };
    let free = pages("Pages free:")?
        .saturating_add(pages("Pages inactive:")?)
        .saturating_add(pages("Pages speculative:").unwrap_or(0));
    Some(MemSample {
        avail: free.saturating_mul(page),
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    fn h(i: u8) -> Hash32 {
        *blake3::hash(&[i]).as_bytes()
    }

    fn blob(n: usize, fill: u8) -> Arc<[u8]> {
        vec![fill; n].into()
    }

    fn wait_for(f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < end, "condition not reached");
            thread::sleep(Duration::from_millis(2));
        }
    }

    // one shard so the order of eviction is exact; each 100 byte blob costs 164, so 48 fit in 8000
    fn small() -> RamCache {
        RamCache::with_shards(8000, 1)
    }

    #[test]
    fn evicts_the_least_recently_used_and_stays_under_the_cap() {
        let c = small();
        for i in 0..48u8 {
            assert!(c.insert(h(i), blob(100, i), 0));
        }
        assert_eq!(c.held(), 48 * 164);
        assert!(c.get(&h(0)).is_some());
        assert!(c.insert(h(48), blob(100, 48), 0));
        assert!(c.contains(&h(0)), "a touched entry outlives older ones");
        assert!(!c.contains(&h(1)), "the least recent entry goes first");
        assert!(c.contains(&h(2)) && c.contains(&h(48)));
        assert!(c.held() <= 8000);
        for i in 49..200u8 {
            c.insert(h(i), blob(100, i), 0);
            assert!(c.held() <= c.cap());
        }
        assert_eq!(c.stats().evictions, 200 - 48);
    }

    #[test]
    fn a_blob_over_the_admission_fraction_is_refused_and_flushes_nothing() {
        let c = small();
        for i in 0..48u8 {
            assert!(c.insert(h(i), blob(100, i), 0));
        }
        let before = c.held();
        assert!(!c.admits(1000));
        assert!(!c.insert(h(99), blob(8000, 9), 0));
        assert!(
            !c.insert(h(98), blob(940, 9), 0),
            "over a fraction of the cap"
        );
        assert!(!c.insert(h(96), blob(0, 0), 0), "empty blobs are not held");
        assert_eq!(c.held(), before);
        assert!((0..48u8).all(|i| c.contains(&h(i))));
        assert_eq!(c.stats().evictions, 0);
        assert!(c.admits(900));
    }

    #[test]
    fn identical_content_is_held_once_and_shared() {
        let c = RamCache::new(64 << 20);
        let data = blob(4096, 7);
        assert!(c.insert(h(1), data.clone(), 0));
        let held = c.held();
        assert!(c.insert(h(1), blob(4096, 7), 0));
        assert_eq!(c.held(), held);
        let (a, b) = (c.get(&h(1)).unwrap(), c.get(&h(1)).unwrap());
        assert!(Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a, &data));
    }

    #[test]
    fn invalidation_drops_entries_and_blocks_loads_that_began_earlier() {
        let c = RamCache::new(64 << 20);
        let e = c.epoch();
        assert!(c.insert(h(1), blob(100, 1), e));
        assert!(c.insert(h(2), blob(100, 2), e));
        c.invalidate(&[h(1)]);
        assert!(c.get(&h(1)).is_none());
        assert!(c.get(&h(2)).is_some());
        assert!(
            !c.insert(h(1), blob(100, 1), e),
            "a stale load cannot re-insert"
        );
        assert!(c.insert(h(1), blob(100, 1), c.epoch()));
        c.clear();
        assert_eq!(c.held(), 0);
        assert!(c.get(&h(1)).is_none() && c.get(&h(2)).is_none());
        assert!(!c.insert(h(2), blob(100, 2), e));
        assert!(!c.remove(&h(3)));
    }

    #[test]
    fn fetch_loads_once_then_hits_and_never_loads_what_is_refused() {
        let c = RamCache::new(64 << 20);
        let calls = AtomicUsize::new(0);
        let load = || {
            calls.fetch_add(1, Relaxed);
            Some(blob(512, 3))
        };
        let a = c.fetch(&h(1), 512, c.epoch(), load).unwrap();
        let b = c.fetch(&h(1), 512, c.epoch(), load).unwrap();
        assert_eq!(calls.load(Relaxed), 1);
        assert!(Arc::ptr_eq(&a, &b));
        assert!(c.fetch(&h(2), 1 << 30, c.epoch(), load).is_none());
        assert_eq!(calls.load(Relaxed), 1);
        // wrong length from the loader is never served or kept
        assert!(c.fetch(&h(3), 100, c.epoch(), load).is_none());
        assert!(!c.contains(&h(3)));
        // a load racing an invalidation is served but not kept
        let stale = c.epoch();
        c.invalidate(&[]);
        assert!(c.fetch(&h(4), 512, stale, load).is_some());
        assert!(!c.contains(&h(4)));
    }

    #[test]
    fn a_second_reader_of_a_blob_being_loaded_reads_the_disk_tier() {
        let c = RamCache::new(64 << 20);
        let inner = c
            .fetch(&h(1), 512, c.epoch(), || {
                assert!(
                    c.fetch(&h(1), 512, c.epoch(), || Some(blob(512, 1)))
                        .is_none()
                );
                Some(blob(512, 1))
            })
            .unwrap();
        assert_eq!(inner.len(), 512);
        assert!(c.contains(&h(1)));
    }

    #[test]
    fn concurrent_readers_get_their_own_bytes_without_a_global_lock() {
        let c = RamCache::new(256 << 20);
        for i in 0..=255u8 {
            assert!(c.insert(h(i), blob(1024, i), 0));
        }
        thread::scope(|s| {
            for t in 0..8u8 {
                let c = &c;
                s.spawn(move || {
                    for round in 0..200u32 {
                        let i = (round as u8).wrapping_mul(7).wrapping_add(t);
                        let d = c.get(&h(i)).unwrap();
                        assert!(d.len() == 1024 && d.iter().all(|b| *b == i));
                    }
                });
            }
        });
        let st = c.stats();
        assert_eq!(st.hits, 8 * 200);
        assert_eq!(st.misses, 0);
    }

    #[test]
    fn concurrent_inserts_and_invalidations_keep_the_accounting_exact() {
        let c = RamCache::new(1 << 20);
        thread::scope(|s| {
            for t in 0..4u8 {
                let c = &c;
                s.spawn(move || {
                    for i in 0..=255u8 {
                        c.insert(h(i), blob(200, i), c.epoch());
                        if i % 16 == t {
                            c.invalidate(&[h(i)]);
                        }
                        let _ = c.get(&h(i.wrapping_add(t)));
                    }
                });
            }
        });
        let sum: u64 = c.shards.iter().map(|s| lock(&s.entries).bytes).sum();
        assert_eq!(sum, c.held());
        assert!(c.held() <= c.cap());
        c.clear();
        assert_eq!(c.held(), 0);
    }

    #[test]
    fn pressure_lowers_the_cap_in_force_and_recovery_raises_it() {
        let c = RamCache::with_shards(32_000, 1);
        for i in 0..190u8 {
            c.insert(h(i), blob(100, i), 0);
        }
        assert_eq!(c.held(), 190 * 164);
        let low = MemSample {
            avail: 5,
            total: 100,
        };
        assert!(c.apply_pressure(low));
        assert_eq!(c.limit(), 16_000);
        assert!(c.held() <= 16_000);
        let evicted = c.stats().evictions;
        assert!(evicted > 0);
        for _ in 0..20 {
            c.apply_pressure(low);
        }
        assert_eq!(c.limit(), 32_000 / FLOOR_DIV, "never below the floor");
        assert!(c.held() <= c.limit());
        // a refilled shard cannot grow past the lowered cap
        for i in 0..40u8 {
            c.insert(h(i), blob(20, i), 0);
            assert!(c.held() <= c.limit());
        }
        let ok = MemSample {
            avail: 50,
            total: 100,
        };
        assert!(!c.apply_pressure(ok));
        for _ in 0..8 {
            c.apply_pressure(ok);
        }
        assert_eq!(c.limit(), c.cap());
        assert!(c.apply_pressure(low));
        let held_down = c.limit();
        let mid = MemSample {
            avail: 15,
            total: 100,
        };
        assert!(!c.apply_pressure(mid));
        assert_eq!(c.limit(), held_down, "between the thresholds nothing moves");
    }

    #[test]
    fn the_watcher_shrinks_on_an_injected_sample_and_parks_when_idle() {
        let c = Arc::new(RamCache::with_shards(32_000, 1));
        let calls = Arc::new(AtomicUsize::new(0));
        let pressure = Arc::new(AtomicBool::new(false));
        let (n, p) = (calls.clone(), pressure.clone());
        let sampler = move || {
            n.fetch_add(1, Relaxed);
            let avail = if p.load(Relaxed) { 2 } else { 60 };
            Some(MemSample { avail, total: 100 })
        };
        let mut w = Watch::start(c.clone(), sampler, Duration::from_millis(5)).unwrap();
        thread::sleep(Duration::from_millis(80));
        assert_eq!(calls.load(Relaxed), 0, "nothing cached, so no sampling");
        for i in 0..190u8 {
            c.insert(h(i), blob(100, i), 0);
        }
        let _ = c.get(&h(39));
        wait_for(|| calls.load(Relaxed) > 0);
        wait_for(|| {
            let seen = calls.load(Relaxed);
            thread::sleep(Duration::from_millis(60));
            calls.load(Relaxed) == seen
        });
        assert_eq!(c.limit(), c.cap(), "no pressure, no shrink");
        let held = c.held();
        pressure.store(true, Relaxed);
        let _ = c.get(&h(39));
        wait_for(|| c.limit() < c.cap() && c.held() < held);
        wait_for(|| c.held() <= c.limit());
        w.stop();
        let seen = calls.load(Relaxed);
        let _ = c.get(&h(39));
        thread::sleep(Duration::from_millis(40));
        assert_eq!(calls.load(Relaxed), seen, "a stopped watcher stays stopped");
    }

    #[test]
    fn read_counts_cover_all_shards_and_survive_clearing() {
        let c = RamCache::new(64 << 20);
        thread::scope(|scope| {
            for i in 0..SHARDS as u8 {
                let c = &c;
                scope.spawn(move || {
                    let mut key = [0; 32];
                    key[0] = i;
                    assert!(c.get(&key).is_none());
                    assert!(c.insert(key, blob(100, i), c.epoch()));
                    for _ in 0..=i {
                        assert!(c.get(&key).is_some());
                    }
                });
            }
        });
        c.clear();
        let hits = (1..=SHARDS as u64).sum::<u64>();
        assert_eq!(c.stats().hits, hits);
        assert_eq!(c.stats().misses, SHARDS as u64);
        assert_eq!(c.activity(), hits + SHARDS as u64);
        assert_eq!(c.held(), 0);
    }

    #[test]
    fn stats_count_hits_misses_evictions_and_bytes() {
        let c = small();
        let empty = RamStats {
            cap: 8000,
            limit: 8000,
            ..RamStats::default()
        };
        assert_eq!(c.stats(), empty);
        assert!(c.get(&h(1)).is_none());
        c.insert(h(1), blob(100, 1), 0);
        assert!(c.get(&h(1)).is_some());
        assert!(c.get(&h(1)).is_some());
        let st = c.stats();
        assert_eq!((st.hits, st.misses, st.bytes), (2, 1, 164));
        for i in 2..49u8 {
            c.insert(h(i), blob(100, i), 0);
        }
        assert_eq!(c.stats().evictions, 0);
        c.insert(h(49), blob(100, 49), 0);
        assert_eq!(c.stats().evictions, 1);
        assert_eq!(c.stats().bytes, 48 * 164);
    }

    #[test]
    fn slices_clip_to_the_blob() {
        let d: Arc<[u8]> = (0..10u8).collect::<Vec<_>>().into();
        assert_eq!(RamSlice::new(d.clone(), 2, 3).bytes(), [2, 3, 4]);
        assert_eq!(RamSlice::new(d.clone(), 8, 5).bytes(), [8, 9]);
        assert!(RamSlice::new(d.clone(), 10, 5).bytes().is_empty());
        assert!(RamSlice::new(d, u64::MAX, 5).bytes().is_empty());
    }

    #[test]
    fn meminfo_and_vm_stat_parse() {
        let m = "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:    4000000 kB\n";
        assert_eq!(
            parse_meminfo(m),
            Some(MemSample {
                avail: 4_000_000 * 1024,
                total: 16_000_000 * 1024
            })
        );
        assert_eq!(parse_meminfo("MemTotal: 5 kB\n"), None);
        let v = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                 Pages free:                               100.\n\
                 Pages active:                             999.\n\
                 Pages inactive:                           50.\n\
                 Pages speculative:                        10.\n";
        assert_eq!(
            parse_vm_stat(v, 1 << 30),
            Some(MemSample {
                avail: 160 * 16384,
                total: 1 << 30
            })
        );
        assert_eq!(parse_vm_stat("garbage", 1), None);
    }

    #[test]
    fn the_system_sampler_reports_sane_memory() {
        let s = available_memory().expect("memory is measurable");
        assert!(s.total > 0 && s.avail > 0 && s.avail <= s.total);
    }
}
